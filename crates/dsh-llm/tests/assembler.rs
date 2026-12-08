//! Tests of the chunk-to-message assembler (`assembler.ts`).

use dsh_llm::BlockAssembler;
use dsh_llm::deepseek::{ReplayBlock, replay_state};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{FinishReason, ReplayEnvelope, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};
use serde_json::json;

fn text_delta(index: i64, text: &str) -> StreamChunk {
    StreamChunk::TextDelta {
        index,
        text: text.to_string(),
    }
}

fn usage(input: i64, output: i64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: Some(input + output),
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
    }
}

fn feed(assembler: &mut BlockAssembler, chunks: &[StreamChunk]) {
    for chunk in chunks {
        assembler.push(chunk);
    }
}

#[test]
fn assembler_collects_text_turn() {
    let mut assembler = BlockAssembler::new();
    feed(
        &mut assembler,
        &[
            StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
            text_delta(0, "Hello"),
            text_delta(0, " world"),
            StreamChunk::BlockEnd {
                index: 0,
                block: Box::new(ContentBlock::Text {
                    text: "Hello world".to_string(),
                }),
            },
            StreamChunk::Usage {
                usage: usage(10, 5),
            },
            StreamChunk::Finish {
                reason: FinishReason::Stop,
                replay_state: None,
            },
        ],
    );
    assert_eq!(
        assembler.blocks().expect("assembly succeeds"),
        vec![ContentBlock::Text {
            text: "Hello world".to_string(),
        }]
    );
    assert_eq!(assembler.usage(), Some(&usage(10, 5)));
    assert_eq!(assembler.finish(), FinishReason::Stop);

    let message = assembler
        .message("deepseek-official", "deepseek-v4-pro", None)
        .expect("message assembles");
    assert_eq!(
        message.content,
        vec![ContentBlock::Text {
            text: "Hello world".to_string(),
        }]
    );
    assert_eq!(message.source.provider, "deepseek-official");
    assert_eq!(message.source.model, "deepseek-v4-pro");
    assert_eq!(message.source.replay_state, None);
}

#[test]
fn assembler_defaults_to_stop_finish_without_finish_chunk() {
    let mut assembler = BlockAssembler::new();
    assembler.push(&text_delta(0, "x"));
    assert_eq!(assembler.finish(), FinishReason::Stop);
    assert_eq!(assembler.usage(), None);
    assert_eq!(assembler.replay_state(), None);
}

#[test]
fn assembler_max_tokens_drops_tool_calls_and_prunes_replay() {
    let mut assembler = BlockAssembler::new();
    let replay = replay_state(
        "deepseek-v4-pro",
        vec![ReplayBlock::text(), ReplayBlock::tool_call()],
    );
    feed(
        &mut assembler,
        &[
            StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
            text_delta(0, "kept"),
            StreamChunk::BlockStart {
                index: 1,
                block_type: "tool-call".to_string(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: ToolCallId::new("call-1"),
                name: Some("bash".to_string()),
                arguments_delta: "{\"a\":".to_string(),
            },
            StreamChunk::Finish {
                reason: FinishReason::MaxTokens,
                replay_state: Some(replay),
            },
        ],
    );
    assert_eq!(
        assembler.blocks().expect("assembly succeeds"),
        vec![ContentBlock::Text {
            text: "kept".to_string(),
        }]
    );
    let envelope = assembler.replay_state().expect("pruned replay survives");
    assert_eq!(envelope.blocks, Some(vec![json!({"type": "text"})]));
    assert_eq!(
        envelope.response,
        json!({"kind": "deepseek-messages", "version": 1, "model": "deepseek-v4-pro"})
    );
}

#[test]
fn assembler_misaligned_replay_entries_drop_the_envelope() {
    let mut assembler = BlockAssembler::new();
    let replay = ReplayEnvelope {
        response: json!({"kind": "deepseek-messages", "version": 1, "model": "deepseek-v4-pro"}),
        // One entry for two assembled blocks: counts disagree.
        blocks: Some(vec![json!({"type": "text"})]),
    };
    feed(
        &mut assembler,
        &[
            text_delta(0, "a"),
            text_delta(1, "b"),
            StreamChunk::Finish {
                reason: FinishReason::Stop,
                replay_state: Some(replay),
            },
        ],
    );
    assert_eq!(assembler.blocks().expect("assembly succeeds").len(), 2);
    assert_eq!(assembler.replay_state(), None);
}

#[test]
fn assembler_interrupted_blocks_keep_only_nonempty_text_and_reasoning() {
    let mut assembler = BlockAssembler::new();
    feed(
        &mut assembler,
        &[
            text_delta(0, "abc"),
            StreamChunk::ReasoningDelta {
                index: 1,
                text: "why".to_string(),
            },
            StreamChunk::ToolCallDelta {
                index: 2,
                id: ToolCallId::new("call-2"),
                name: Some("bash".to_string()),
                arguments_delta: "{}".to_string(),
            },
            text_delta(3, "   "),
        ],
    );
    assert_eq!(
        assembler.interrupted_blocks(),
        vec![
            ContentBlock::Text {
                text: "abc".to_string(),
            },
            ContentBlock::Reasoning {
                text: "why".to_string(),
            },
        ]
    );
}

#[test]
fn assembler_ignores_deltas_after_block_end_and_first_close_wins() {
    let mut assembler = BlockAssembler::new();
    feed(
        &mut assembler,
        &[
            StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_string(),
            },
            StreamChunk::BlockEnd {
                index: 0,
                block: Box::new(ContentBlock::Text {
                    text: "final".to_string(),
                }),
            },
            StreamChunk::BlockEnd {
                index: 0,
                block: Box::new(ContentBlock::Text {
                    text: "overwrite".to_string(),
                }),
            },
            text_delta(0, "late"),
        ],
    );
    assert_eq!(
        assembler.blocks().expect("assembly succeeds"),
        vec![ContentBlock::Text {
            text: "final".to_string(),
        }]
    );
}

#[test]
fn assembler_unknown_open_block_type_is_an_error() {
    let mut assembler = BlockAssembler::new();
    assembler.push(&StreamChunk::BlockStart {
        index: 0,
        block_type: "blob".to_string(),
    });
    let error = assembler.blocks().expect_err("unknown block must fail");
    assert_eq!(
        error.to_string(),
        "cannot assemble incomplete block of type \"blob\""
    );
}

#[test]
fn assembler_open_tool_call_assembles_from_deltas() {
    let mut assembler = BlockAssembler::new();
    feed(
        &mut assembler,
        &[
            StreamChunk::BlockStart {
                index: 1,
                block_type: "tool-call".to_string(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: ToolCallId::new("c1"),
                name: Some("bash".to_string()),
                arguments_delta: "{\"a\":".to_string(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: ToolCallId::new("c1"),
                name: None,
                arguments_delta: "1}".to_string(),
            },
        ],
    );
    assert_eq!(
        assembler.blocks().expect("assembly succeeds"),
        vec![ContentBlock::ToolCall {
            id: ToolCallId::new("c1"),
            name: "bash".to_string(),
            arguments: "{\"a\":1}".to_string(),
        }]
    );
}
