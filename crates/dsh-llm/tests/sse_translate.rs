//! Network-free tests of the SSE frame parser, frame decoding, and the
//! Messages event translator (`sse.ts`, `translate.ts`).

use dsh_llm::deepseek::{SseFrame, SseParser, StreamTranslator, decode_frame};
use dsh_llm::error::codes;
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{FinishReason, StreamChunk};
use dsh_protocol::message::ContentBlock;
use serde_json::{Value, json};

fn feed(
    translator: &mut StreamTranslator,
    events: &[Value],
) -> Vec<Result<StreamChunk, dsh_llm::LlmError>> {
    let mut items = Vec::new();
    for event in events {
        items.extend(translator.push(event));
    }
    items
}

fn assert_all_ok(items: &[Result<StreamChunk, dsh_llm::LlmError>]) {
    for item in items {
        assert!(item.is_ok(), "expected no terminal failure, got {item:?}");
    }
}

// ---------------------------------------------------------------------------
// SseParser framing
// ---------------------------------------------------------------------------

#[test]
fn parser_crlf_and_lf_frames() {
    let mut parser = SseParser::new();
    let frames =
        parser.push(b"event: message_stop\r\ndata: {\"type\":\"message_stop\"}\r\n\r\ndata: x\n\n");
    assert_eq!(
        frames,
        vec![
            SseFrame {
                event: Some("message_stop".to_string()),
                data: "{\"type\":\"message_stop\"}".to_string(),
            },
            SseFrame {
                event: None,
                data: "x".to_string(),
            },
        ]
    );
}

#[test]
fn parser_lone_cr_lines() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data: x\r\r\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "x".to_string(),
        }]
    );
}

#[test]
fn parser_trailing_cr_waits_for_lf() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"data: x\r").is_empty());
    let frames = parser.push(b"\n\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "x".to_string(),
        }]
    );
}

#[test]
fn parser_comment_lines_never_dispatch() {
    let mut parser = SseParser::new();
    let frames = parser.push(b": heartbeat\n\ndata: y\n\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "y".to_string(),
        }]
    );
}

#[test]
fn parser_multiline_data_joins_with_newline() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data: a\ndata: b\n\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "a\nb".to_string(),
        }]
    );
}

#[test]
fn parser_blank_line_without_data_clears_event() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"event: ignored\n\ndata: z\n\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "z".to_string(),
        }]
    );
}

#[test]
fn parser_strips_split_bom() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"\xEF").is_empty());
    let frames = parser.push(b"\xBB\xBFdata: q\n\n");
    assert_eq!(
        frames,
        vec![SseFrame {
            event: None,
            data: "q".to_string(),
        }]
    );
}

#[test]
fn parser_byte_by_byte_split() {
    let text = b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    for byte in text {
        frames.extend(parser.push(&[*byte]));
    }
    assert_eq!(
        frames,
        vec![SseFrame {
            event: Some("message_stop".to_string()),
            data: "{\"type\":\"message_stop\"}".to_string(),
        }]
    );
}

#[test]
fn parser_finish_discards_unterminated_tail() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"data: pending\n").is_empty());
    assert!(parser.finish().is_empty());
}

// ---------------------------------------------------------------------------
// decode_frame
// ---------------------------------------------------------------------------

#[test]
fn decode_frame_accepts_matching_event_and_type() {
    let frame = SseFrame {
        event: Some("message_stop".to_string()),
        data: "{\"type\":\"message_stop\"}".to_string(),
    };
    let value = decode_frame(&frame).expect("frame must decode");
    assert_eq!(value, json!({"type": "message_stop"}));
}

#[test]
fn decode_frame_rejects_event_type_mismatch() {
    let frame = SseFrame {
        event: Some("message_start".to_string()),
        data: "{\"type\":\"message_stop\"}".to_string(),
    };
    let error = decode_frame(&frame).expect_err("mismatch must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
    assert_eq!(error.message(), "DeepSeek Messages SSE event type mismatch");
}

#[test]
fn decode_frame_rejects_invalid_json() {
    let frame = SseFrame {
        event: None,
        data: "{".to_string(),
    };
    let error = decode_frame(&frame).expect_err("invalid JSON must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
    assert_eq!(
        error.message(),
        "DeepSeek Messages SSE contains invalid JSON"
    );
}

#[test]
fn decode_frame_rejects_non_object_payload() {
    let frame = SseFrame {
        event: None,
        data: "[1]".to_string(),
    };
    let error = decode_frame(&frame).expect_err("non-object payload must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
}

#[test]
fn decode_frame_classifies_in_band_error_event() {
    let frame = SseFrame {
        event: Some("error".to_string()),
        data: "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}"
            .to_string(),
    };
    let error = decode_frame(&frame).expect_err("in-band error must surface");
    assert_eq!(error.code(), codes::RATE_LIMIT);
    assert_eq!(error.message(), "slow down");
}

// ---------------------------------------------------------------------------
// StreamTranslator
// ---------------------------------------------------------------------------

fn text_turn_events() -> Vec<Value> {
    vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": " world"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]
}

#[test]
fn translator_text_turn() {
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &text_turn_events());
    assert_all_ok(&items);
    assert!(translator.finish().is_empty());
    let chunks: Vec<StreamChunk> = items
        .into_iter()
        .map(|item| item.expect("all items are ok"))
        .collect();
    assert_eq!(
        chunks,
        vec![
            StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
            StreamChunk::TextDelta {
                index: 0,
                text: "Hello".to_string(),
            },
            StreamChunk::TextDelta {
                index: 0,
                text: " world".to_string(),
            },
            StreamChunk::BlockEnd {
                index: 0,
                block: Box::new(ContentBlock::Text {
                    text: "Hello world".to_string(),
                }),
            },
            StreamChunk::Usage {
                usage: dsh_protocol::message::TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: Some(15),
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                },
            },
            StreamChunk::Finish {
                reason: FinishReason::Stop,
                replay_state: Some(dsh_protocol::llm::ReplayEnvelope {
                    response: json!({"kind": "deepseek-messages", "version": 1, "model": "deepseek-v4-pro"}),
                    blocks: Some(vec![json!({"type": "text"})]),
                }),
            },
        ]
    );
}

#[test]
fn translator_reasoning_and_tool_call_with_signatures() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 3, "output_tokens": 0}}}),
        // Wire indexes are arbitrary; local indexes are dense in first-seen
        // order, and the float form `7.0` is a valid wire index.
        json!({"type": "content_block_start", "index": 7.0, "content_block": {"type": "thinking", "thinking": "", "signature": "sig1"}}),
        json!({"type": "content_block_delta", "index": 7, "delta": {"type": "thinking_delta", "thinking": "analyse"}}),
        json!({"type": "content_block_delta", "index": 7, "delta": {"type": "signature_delta", "signature": "sig2"}}),
        json!({"type": "content_block_stop", "index": 7}),
        json!({"type": "content_block_start", "index": 3, "content_block": {"type": "tool_use", "id": "call_00_Rn2Mz1y8uZN62ukEXiNO2077", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": "{\"command\": \"echo SNAPSHOT_OK\""}}),
        json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": ", \"description\": \"Run echo SNAPSHOT_OK\"}"}}),
        json!({"type": "content_block_stop", "index": 3}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 4}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    assert_all_ok(&items);
    let chunks: Vec<StreamChunk> = items
        .into_iter()
        .map(|item| item.expect("all items are ok"))
        .collect();
    let arguments =
        "{\"command\": \"echo SNAPSHOT_OK\", \"description\": \"Run echo SNAPSHOT_OK\"}";
    let expected = vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "reasoning".to_string(),
        },
        StreamChunk::ReasoningDelta {
            index: 0,
            text: "analyse".to_string(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::Reasoning {
                text: "analyse".to_string(),
            }),
        },
        StreamChunk::BlockStart {
            index: 1,
            block_type: "tool-call".to_string(),
        },
        StreamChunk::ToolCallDelta {
            index: 1,
            id: ToolCallId::new("call_00_Rn2Mz1y8uZN62ukEXiNO2077"),
            name: Some("bash".to_string()),
            arguments_delta: String::new(),
        },
        StreamChunk::ToolCallDelta {
            index: 1,
            id: ToolCallId::new("call_00_Rn2Mz1y8uZN62ukEXiNO2077"),
            name: None,
            arguments_delta: "{\"command\": \"echo SNAPSHOT_OK\"".to_string(),
        },
        StreamChunk::ToolCallDelta {
            index: 1,
            id: ToolCallId::new("call_00_Rn2Mz1y8uZN62ukEXiNO2077"),
            name: None,
            arguments_delta: ", \"description\": \"Run echo SNAPSHOT_OK\"}".to_string(),
        },
        StreamChunk::BlockEnd {
            index: 1,
            block: Box::new(ContentBlock::ToolCall {
                id: ToolCallId::new("call_00_Rn2Mz1y8uZN62ukEXiNO2077"),
                name: "bash".to_string(),
                arguments: arguments.to_string(),
            }),
        },
        StreamChunk::Usage {
            usage: dsh_protocol::message::TokenUsage {
                input_tokens: 3,
                output_tokens: 4,
                total_tokens: Some(7),
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
            replay_state: Some(dsh_protocol::llm::ReplayEnvelope {
                response: json!({"kind": "deepseek-messages", "version": 1, "model": "deepseek-v4-pro"}),
                blocks: Some(vec![
                    json!({"type": "reasoning", "signature": "sig1sig2"}),
                    json!({"type": "tool-call"}),
                ]),
            }),
        },
    ];
    assert_eq!(chunks, expected);
}

#[test]
fn translator_empty_response_fails() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 2, "output_tokens": 0}}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("empty response must fail");
    assert_eq!(error.code(), codes::EMPTY_RESPONSE);
    assert_eq!(error.message(), "DeepSeek Messages returned no content");
}

#[test]
fn translator_refusal_reports_usage_before_failure() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 8, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal", "stop_details": {"explanation": "blocked image"}}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    let [head @ .., tail] = &items[..] else {
        panic!("expected items ending with the refusal failure");
    };
    let error = tail.as_ref().expect_err("last item must be the refusal");
    assert_eq!(error.code(), codes::CONTENT_REFUSED);
    assert_eq!(
        error.message(),
        "DeepSeek refused to answer under its content safety review: blocked image"
    );
    let usage = head
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .find_map(|chunk| match chunk {
            StreamChunk::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("usage must be reported before the refusal");
    assert_eq!(usage.input_tokens, 8);
    assert_eq!(usage.output_tokens, 2);
    assert_eq!(usage.total_tokens, Some(10));
}

#[test]
fn translator_stream_closed_before_message_stop() {
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(
        &mut translator,
        &[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        ],
    );
    assert_all_ok(&items);
    let tail = translator.finish();
    assert_eq!(tail.len(), 1);
    let error = tail[0].as_ref().expect_err("unfinished stream must fail");
    assert_eq!(error.code(), codes::STREAM_CLOSED);
    assert_eq!(
        error.message(),
        "DeepSeek Messages stream ended before message_stop"
    );
}

#[test]
fn translator_rejects_invalid_tool_arguments() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call_1", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "NOTJSON"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    let error = items
        .last()
        .expect("one terminal item")
        .as_ref()
        .expect_err("invalid arguments must fail");
    assert_eq!(error.code(), codes::INVALID_TOOL_ARGUMENTS);
    assert!(error.message().starts_with("Tool call \"bash\": "));
    assert!(
        error
            .message()
            .ends_with("\n\nReceived arguments:\nNOTJSON")
    );
}

#[test]
fn translator_rejects_non_object_tool_arguments() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call_1", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "[1]"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    let error = items
        .last()
        .expect("one terminal item")
        .as_ref()
        .expect_err("non-object arguments must fail");
    assert_eq!(error.code(), codes::INVALID_TOOL_ARGUMENTS);
    assert!(
        error
            .message()
            .contains("Tool arguments must be a JSON object")
    );
}

#[test]
fn translator_max_tokens_keeps_truncated_tool_arguments() {
    let events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call_1", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}),
        json!({"type": "message_stop"}),
    ];
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = feed(&mut translator, &events);
    assert_all_ok(&items);
    let reason = items
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .find_map(|chunk| match chunk {
            StreamChunk::Finish { reason, .. } => Some(reason.clone()),
            _ => None,
        });
    assert_eq!(reason, Some(FinishReason::MaxTokens));
}

#[test]
fn translator_content_event_before_message_start_is_malformed() {
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = translator.push(
        &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "x"}}),
    );
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("early delta must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
    assert_eq!(
        error.message(),
        "DeepSeek Messages stream: event precedes message_start"
    );
}

#[test]
fn translator_unknown_event_types_are_skipped() {
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    // Anthropic permits additional event types, even before message_start.
    assert!(translator.push(&json!({"type": "ping"})).is_empty());
    let mut items = feed(
        &mut translator,
        &[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
            json!({"type": "ping"}),
        ],
    );
    items.extend(translator.finish());
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("stream must close early");
    assert_eq!(error.code(), codes::STREAM_CLOSED);
}

#[test]
fn translator_duplicate_message_start_is_malformed() {
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}});
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    assert!(translator.push(&start).is_empty());
    let items = translator.push(&start);
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("duplicate start must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
    assert_eq!(
        error.message(),
        "DeepSeek Messages stream: duplicate message_start"
    );
}

#[test]
fn translator_message_start_requires_usage_object() {
    let mut translator = StreamTranslator::new("deepseek-v4-pro");
    let items = translator.push(&json!({"type": "message_start", "message": {}}));
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("missing usage must fail");
    assert_eq!(error.code(), codes::MALFORMED_RESPONSE);
}
