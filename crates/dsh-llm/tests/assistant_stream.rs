//! Tests of the compact assistant-stream accumulator and readers
//! (`assistant-stream.ts`).

use dsh_llm::{
    AssistantStreamAccumulator, BlockAssembler, TimedStreamChunk, assemble_assistant_stream,
    expand_assistant_stream, last_assistant_stream_chunk, stream_usage,
};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{AssistantStreamRecord, FinishReason, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};

fn text_delta(time: i64, index: i64, text: &str) -> TimedStreamChunk {
    TimedStreamChunk {
        time,
        chunk: StreamChunk::TextDelta {
            index,
            text: text.to_string(),
        },
    }
}

fn tool_call_delta(
    time: i64,
    index: i64,
    name: Option<&str>,
    arguments_delta: &str,
) -> TimedStreamChunk {
    TimedStreamChunk {
        time,
        chunk: StreamChunk::ToolCallDelta {
            index,
            id: ToolCallId::new("c"),
            name: name.map(ToString::to_string),
            arguments_delta: arguments_delta.to_string(),
        },
    }
}

fn usage() -> TokenUsage {
    TokenUsage {
        input_tokens: 1,
        output_tokens: 2,
        total_tokens: Some(3),
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
    }
}

#[test]
fn accumulator_packs_consecutive_same_index_deltas() {
    let mut accumulator = AssistantStreamAccumulator::new();
    accumulator.push(text_delta(100, 0, "a")).expect("push");
    accumulator.push(text_delta(105, 0, "b")).expect("push");
    accumulator
        .push(TimedStreamChunk {
            time: 110,
            chunk: StreamChunk::ReasoningDelta {
                index: 1,
                text: "r".to_string(),
            },
        })
        .expect("push");
    assert_eq!(
        accumulator.snapshot(),
        vec![
            AssistantStreamRecord::TextChunks {
                time0: 100,
                index: 0,
                dt: vec![5],
                texts: vec!["a".to_string(), "b".to_string()],
            },
            AssistantStreamRecord::ReasoningChunks {
                time0: 110,
                index: 1,
                dt: vec![],
                texts: vec!["r".to_string()],
            },
        ]
    );
}

#[test]
fn accumulator_breaks_runs_on_index_change() {
    let mut accumulator = AssistantStreamAccumulator::new();
    accumulator.push(text_delta(100, 0, "a")).expect("push");
    accumulator.push(text_delta(101, 1, "b")).expect("push");
    let snapshot = accumulator.snapshot();
    assert_eq!(
        snapshot,
        vec![
            AssistantStreamRecord::TextChunks {
                time0: 100,
                index: 0,
                dt: vec![],
                texts: vec!["a".to_string()],
            },
            AssistantStreamRecord::TextChunks {
                time0: 101,
                index: 1,
                dt: vec![],
                texts: vec!["b".to_string()],
            },
        ]
    );
}

#[test]
fn accumulator_packs_tool_call_deltas_by_identity_and_name_presence() {
    let mut accumulator = AssistantStreamAccumulator::new();
    // The name rides only on the first delta of a call; a following nameless
    // delta starts a new run (name presence is part of run identity).
    accumulator
        .push(tool_call_delta(200, 2, Some("bash"), "{\"a\":"))
        .expect("push");
    accumulator
        .push(tool_call_delta(210, 2, None, "1"))
        .expect("push");
    accumulator
        .push(tool_call_delta(220, 2, None, "}"))
        .expect("push");
    assert_eq!(
        accumulator.snapshot(),
        vec![
            AssistantStreamRecord::ToolCallChunks {
                time0: 200,
                index: 2,
                dt: vec![],
                id: ToolCallId::new("c"),
                name: Some("bash".to_string()),
                args: vec!["{\"a\":".to_string()],
            },
            AssistantStreamRecord::ToolCallChunks {
                time0: 210,
                index: 2,
                dt: vec![10],
                id: ToolCallId::new("c"),
                name: None,
                args: vec!["1".to_string(), "}".to_string()],
            },
        ]
    );
}

#[test]
fn accumulator_keeps_identityless_tool_call_deltas_unpacked() {
    let mut accumulator = AssistantStreamAccumulator::new();
    accumulator
        .push(TimedStreamChunk {
            time: 300,
            chunk: StreamChunk::ToolCallDelta {
                index: 0,
                id: ToolCallId::new(""),
                name: Some("bash".to_string()),
                arguments_delta: "{}".to_string(),
            },
        })
        .expect("push");
    assert_eq!(
        accumulator.snapshot(),
        vec![AssistantStreamRecord::Chunk {
            time: 300,
            chunk: StreamChunk::ToolCallDelta {
                index: 0,
                id: ToolCallId::new(""),
                name: Some("bash".to_string()),
                arguments_delta: "{}".to_string(),
            },
        }]
    );
}

#[test]
fn accumulator_expand_round_trip() {
    let chunks = vec![
        TimedStreamChunk {
            time: 100,
            chunk: StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
        },
        text_delta(101, 0, "a"),
        text_delta(105, 0, "b"),
        tool_call_delta(200, 1, Some("bash"), "{\"a\":"),
        tool_call_delta(210, 1, None, "1}"),
        TimedStreamChunk {
            time: 300,
            chunk: StreamChunk::Usage { usage: usage() },
        },
        TimedStreamChunk {
            time: 301,
            chunk: StreamChunk::Finish {
                reason: FinishReason::Stop,
                replay_state: None,
            },
        },
    ];
    let mut accumulator = AssistantStreamAccumulator::new();
    for chunk in &chunks {
        accumulator.push(chunk.clone()).expect("push");
    }
    let expanded = expand_assistant_stream(&accumulator.snapshot()).expect("expand");
    assert_eq!(expanded, chunks);
}

#[test]
fn expand_validates_run_members() {
    let empty_texts = AssistantStreamRecord::TextChunks {
        time0: 0,
        index: 0,
        dt: vec![],
        texts: vec![],
    };
    let error = expand_assistant_stream(&[empty_texts]).expect_err("empty texts must fail");
    assert_eq!(error.to_string(), "text-chunks texts must be non-empty");

    let bad_dt_len = AssistantStreamRecord::TextChunks {
        time0: 0,
        index: 0,
        dt: vec![1, 2],
        texts: vec!["a".to_string()],
    };
    let error = expand_assistant_stream(&[bad_dt_len]).expect_err("bad dt must fail");
    assert_eq!(
        error.to_string(),
        "text-chunks dt length must be one less than its members"
    );

    let unsafe_time = AssistantStreamRecord::Chunk {
        time: 9_007_199_254_740_992,
        chunk: StreamChunk::Usage { usage: usage() },
    };
    let error = expand_assistant_stream(&[unsafe_time]).expect_err("unsafe time must fail");
    assert_eq!(
        error.to_string(),
        "Assistant stream time must be a safe integer, got 9007199254740992"
    );

    let empty_args = AssistantStreamRecord::ToolCallChunks {
        time0: 0,
        index: 0,
        dt: vec![],
        id: ToolCallId::new("c"),
        name: None,
        args: vec![],
    };
    let error = expand_assistant_stream(&[empty_args]).expect_err("empty args must fail");
    assert_eq!(error.to_string(), "tool-call-chunks args must be non-empty");

    let empty_id = AssistantStreamRecord::ToolCallChunks {
        time0: 0,
        index: 0,
        dt: vec![],
        id: ToolCallId::new(""),
        name: None,
        args: vec!["{}".to_string()],
    };
    let error = expand_assistant_stream(&[empty_id]).expect_err("empty id must fail");
    assert_eq!(
        error.to_string(),
        "tool-call-chunks id must be a non-empty string"
    );
}

#[test]
fn assemble_assistant_stream_matches_raw_push() {
    let chunks = vec![
        TimedStreamChunk {
            time: 100,
            chunk: StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
        },
        text_delta(101, 0, "Hello"),
        text_delta(105, 0, " world"),
        TimedStreamChunk {
            time: 110,
            chunk: StreamChunk::BlockStart {
                index: 1,
                block_type: "tool-call".to_string(),
            },
        },
        tool_call_delta(111, 1, Some("bash"), "{\"a\":"),
        tool_call_delta(112, 1, None, "1}"),
    ];
    let mut accumulator = AssistantStreamAccumulator::new();
    let mut raw = BlockAssembler::new();
    for chunk in &chunks {
        accumulator.push(chunk.clone()).expect("push");
        raw.push(&chunk.chunk);
    }
    let snapshot = accumulator.snapshot();
    let mut compact = BlockAssembler::new();
    assemble_assistant_stream(&snapshot, &mut compact);
    assert_eq!(
        compact.blocks().expect("compact assembly"),
        raw.blocks().expect("raw assembly")
    );
    assert_eq!(
        compact.blocks().expect("compact assembly"),
        vec![
            ContentBlock::Text {
                text: "Hello world".to_string(),
            },
            ContentBlock::ToolCall {
                id: ToolCallId::new("c"),
                name: "bash".to_string(),
                arguments: "{\"a\":1}".to_string(),
            },
        ]
    );
}

#[test]
fn stream_readers_find_last_usage_and_finish() {
    let stream = vec![
        AssistantStreamRecord::Chunk {
            time: 1,
            chunk: StreamChunk::Usage { usage: usage() },
        },
        AssistantStreamRecord::TextChunks {
            time0: 2,
            index: 0,
            dt: vec![],
            texts: vec!["a".to_string()],
        },
        AssistantStreamRecord::Chunk {
            time: 3,
            chunk: StreamChunk::Finish {
                reason: FinishReason::ToolCalls,
                replay_state: None,
            },
        },
    ];
    assert_eq!(stream_usage(&stream), Some(usage()));
    let finish =
        last_assistant_stream_chunk(&stream, |chunk| matches!(chunk, StreamChunk::Finish { .. }));
    assert_eq!(
        finish,
        Some(&StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
            replay_state: None,
        })
    );
    // Delta types live in packed runs and are not matched by the raw scan.
    assert_eq!(
        last_assistant_stream_chunk(&stream, |chunk| matches!(
            chunk,
            StreamChunk::TextDelta { .. }
        )),
        None
    );
    let empty: Vec<AssistantStreamRecord> = Vec::new();
    assert_eq!(stream_usage(&empty), None);
}
