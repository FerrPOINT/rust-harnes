//! Tests of exact per-turn token accounting and the fixed-density estimate
//! (`turn-usage.ts`, `estimate.ts`).

use dsh_llm::meter::estimate::{
    BLOCK_OVERHEAD, CHARS_PER_TOKEN, ROLE_OVERHEAD, estimate_content, estimate_message,
    estimate_structural_block, estimate_system_message, estimate_tools_tokens,
};
use dsh_llm::meter::turn_usage::{TurnTokenUsage, TurnTokenUsageRoute, derive_turn_token_usage};
use dsh_protocol::events::{
    AssistantAttemptData, AssistantMessageData, EpochHeader, LlmRetryData, LlmRetryStartedData,
    SessionEvent, SessionEventKind, StepEndData, StepStartData, TurnEndData, TurnEndReason,
    TurnStartData,
};
use dsh_protocol::ids::{MessageId, RetryId, SessionSeq, TimestampMs};
use dsh_protocol::llm::{
    AssistantStreamRecord, LlmCallConfig, LlmFailure, StreamChunk, ToolSchema,
};
use dsh_protocol::message::{
    AssistantMessage, AssistantRole, ContentBlock, Message, MessageSource, ModelMessageSource,
    ModelSourceKind, SystemMessage, SystemPromptSource, SystemPromptSourceKind, SystemRole,
    TokenUsage, UserMessage, UserRole,
};
use serde_json::json;

fn event(seq: u64, kind: SessionEventKind) -> SessionEvent {
    SessionEvent {
        seq: SessionSeq::new(seq),
        time: TimestampMs::new(seq as i64),
        ignorable: None,
        surface_op: None,
        source_event_seqs: None,
        kind,
    }
}

fn usage(
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
) -> TokenUsage {
    TokenUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens,
    }
}

fn assistant(provider: &str, model: &str) -> AssistantMessage {
    AssistantMessage {
        role: AssistantRole::Expected,
        id: MessageId::new("a1"),
        content: vec![ContentBlock::Text {
            text: "answer".to_string(),
        }],
        source: ModelMessageSource {
            kind: ModelSourceKind::Expected,
            provider: provider.to_string(),
            model: model.to_string(),
            replay_state: None,
        },
    }
}

fn usage_record(usage: TokenUsage) -> AssistantStreamRecord {
    AssistantStreamRecord::Chunk {
        time: 0,
        chunk: StreamChunk::Usage { usage },
    }
}

fn turn_start(seq: u64, turn: i64) -> SessionEvent {
    event(seq, SessionEventKind::TurnStart(TurnStartData { turn }))
}

fn turn_end(seq: u64, turn: i64) -> SessionEvent {
    event(
        seq,
        SessionEventKind::TurnEnd(TurnEndData {
            turn,
            reason: TurnEndReason::Completed,
        }),
    )
}

fn step_start(seq: u64, turn: i64, step: i64) -> SessionEvent {
    event(
        seq,
        SessionEventKind::StepStart(StepStartData { turn, step }),
    )
}

fn step_end(seq: u64, turn: i64, step: i64) -> SessionEvent {
    event(seq, SessionEventKind::StepEnd(StepEndData { turn, step }))
}

fn assistant_message_event(
    seq: u64,
    turn: i64,
    step: i64,
    provider: &str,
    model: &str,
    usage: TokenUsage,
) -> SessionEvent {
    event(
        seq,
        SessionEventKind::AssistantMessage(AssistantMessageData {
            turn,
            step,
            message: assistant(provider, model),
            stream: Vec::new(),
            usage: Some(usage),
            interrupted: None,
        }),
    )
}

fn single_attempt_events() -> Vec<SessionEvent> {
    vec![
        turn_start(0, 1),
        step_start(1, 1, 1),
        assistant_message_event(
            2,
            1,
            1,
            "prov",
            "mod",
            usage(12, 3, Some(15), None, None, None),
        ),
        step_end(3, 1, 1),
        turn_end(4, 1),
    ]
}

#[test]
fn turn_usage_single_attempt() {
    let usage = derive_turn_token_usage(&single_attempt_events()).expect("usage is provable");
    assert_eq!(
        usage,
        TurnTokenUsage {
            uncached_input_tokens: 12,
            output_tokens: 3,
            total_tokens: 15,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            routes: Some(vec![TurnTokenUsageRoute {
                provider: "prov".to_string(),
                model: "mod".to_string(),
            }]),
        }
    );
}

#[test]
fn turn_usage_retry_flow_sums_attempts() {
    let failure = LlmFailure {
        message: "boom".to_string(),
        code: "SERVER".to_string(),
        status: None,
        provider_retry_after_ms: None,
        request_id: None,
        offload_images: None,
    };
    let events = vec![
        turn_start(0, 1),
        step_start(1, 1, 1),
        // First attempt failed with zero billed usage; its stream is durable.
        event(
            2,
            SessionEventKind::AssistantAttempt(AssistantAttemptData {
                turn: 1,
                step: 1,
                stream: vec![usage_record(usage(0, 0, Some(0), None, None, None))],
            }),
        ),
        event(
            3,
            SessionEventKind::LlmRetry(LlmRetryData::Normal {
                retry_id: RetryId::new("r1"),
                turn: 1,
                step: 1,
                provider: "prov".to_string(),
                policy_key: "k".to_string(),
                retry: 1,
                max_retries: 5,
                delay_ms: 500.0,
                failure: failure.clone(),
            }),
        ),
        event(
            4,
            SessionEventKind::LlmRetryStarted(LlmRetryStartedData {
                retry_id: RetryId::new("r1"),
                turn: 1,
                step: 1,
                retry: 1,
            }),
        ),
        assistant_message_event(
            5,
            1,
            1,
            "prov",
            "mod",
            usage(12, 3, Some(15), None, None, None),
        ),
        step_end(6, 1, 1),
        turn_end(7, 1),
    ];
    let usage = derive_turn_token_usage(&events).expect("usage is provable");
    assert_eq!(usage.uncached_input_tokens, 12);
    assert_eq!(usage.output_tokens, 3);
    assert_eq!(usage.total_tokens, 15);
    // The retried attempt has no message attribution, so no route disclosure.
    assert_eq!(usage.routes, None);
}

#[test]
fn turn_usage_optional_buckets_require_full_coverage() {
    let events = vec![
        turn_start(0, 1),
        step_start(1, 1, 1),
        assistant_message_event(
            2,
            1,
            1,
            "prov",
            "mod",
            usage(12, 3, Some(19), Some(3), Some(1), Some(2)),
        ),
        step_end(3, 1, 1),
        turn_end(4, 1),
    ];
    let usage = derive_turn_token_usage(&events).expect("usage is provable");
    assert_eq!(usage.total_tokens, 19);
    assert_eq!(usage.cache_read_tokens, Some(3));
    assert_eq!(usage.cache_write_tokens, Some(1));
    assert_eq!(usage.reasoning_tokens, Some(2));
}

#[test]
fn turn_usage_contradictory_total_is_unprovable() {
    let mut events = single_attempt_events();
    events[2] = assistant_message_event(
        2,
        1,
        1,
        "prov",
        "mod",
        usage(5, 2, Some(4), None, None, None),
    );
    assert_eq!(derive_turn_token_usage(&events), None);
}

#[test]
fn turn_usage_requires_turn_end_and_balanced_steps() {
    // No turn/end.
    assert_eq!(derive_turn_token_usage(&single_attempt_events()[..4]), None);
    // turn/end while an attempt is open.
    let unbalanced = vec![
        turn_start(0, 1),
        step_start(1, 1, 1),
        assistant_message_event(
            2,
            1,
            1,
            "prov",
            "mod",
            usage(12, 3, Some(15), None, None, None),
        ),
        turn_end(3, 1),
    ];
    assert_eq!(derive_turn_token_usage(&unbalanced), None);
}

#[test]
fn turn_usage_retry_on_an_open_attempt_without_usage_is_unprovable() {
    let failure = LlmFailure {
        message: "boom".to_string(),
        code: "SERVER".to_string(),
        status: None,
        provider_retry_after_ms: None,
        request_id: None,
        offload_images: None,
    };
    let events = vec![
        turn_start(0, 1),
        step_start(1, 1, 1),
        event(
            2,
            SessionEventKind::LlmRetry(LlmRetryData::Normal {
                retry_id: RetryId::new("r1"),
                turn: 1,
                step: 1,
                provider: "prov".to_string(),
                policy_key: "k".to_string(),
                retry: 1,
                max_retries: 5,
                delay_ms: 500.0,
                failure,
            }),
        ),
        step_end(3, 1, 1),
        turn_end(4, 1),
    ];
    assert_eq!(derive_turn_token_usage(&events), None);
}

// ---------------------------------------------------------------------------
// estimate
// ---------------------------------------------------------------------------

fn user(content: Vec<ContentBlock>) -> Message {
    Message::User(UserMessage {
        role: UserRole::Expected,
        id: MessageId::new("u1"),
        content,
        source: MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    })
}

fn system(content: Vec<ContentBlock>) -> SystemMessage {
    SystemMessage {
        role: SystemRole::Expected,
        id: MessageId::new("s1"),
        content,
        source: SystemPromptSource {
            kind: SystemPromptSourceKind::Expected,
            complete: None,
            reset: None,
            sections: None,
        },
    }
}

#[test]
fn estimate_priced_block_kinds() {
    assert_eq!(CHARS_PER_TOKEN, 4);
    assert_eq!(BLOCK_OVERHEAD, 4);
    assert_eq!(ROLE_OVERHEAD, 4);
    let text = ContentBlock::Text {
        text: "12345678".to_string(),
    };
    assert_eq!(estimate_content(&[text]), 2 + BLOCK_OVERHEAD);
    let reasoning = ContentBlock::Reasoning {
        text: "12345678".to_string(),
    };
    assert_eq!(estimate_content(&[reasoning]), 2 + BLOCK_OVERHEAD);
    let call = ContentBlock::ToolCall {
        id: dsh_protocol::ids::ToolCallId::new("c"),
        name: "ab".to_string(),
        arguments: "12345678".to_string(),
    };
    // name 1 + arguments 2 + overhead.
    assert_eq!(estimate_content(&[call]), 1 + 2 + BLOCK_OVERHEAD);
}

#[test]
fn estimate_structural_block_uses_json_density() {
    let unknown = ContentBlock::Unknown(json!({"type": "x", "v": 1}));
    let json_len = serde_json::to_string(&json!({"type": "x", "v": 1}))
        .expect("json")
        .len();
    assert_eq!(
        estimate_structural_block(&unknown),
        BLOCK_OVERHEAD + json_len.div_ceil(CHARS_PER_TOKEN)
    );
}

#[test]
fn estimate_message_adds_role_overhead() {
    let message = user(vec![ContentBlock::Text {
        text: "abcd".to_string(),
    }]);
    assert_eq!(
        estimate_message(&message),
        1 + BLOCK_OVERHEAD + ROLE_OVERHEAD
    );
}

#[test]
fn estimate_system_message_trims_and_joins() {
    assert_eq!(estimate_system_message(&system(vec![])), 0);
    let single = system(vec![ContentBlock::Text {
        text: "  abcd  ".to_string(),
    }]);
    assert_eq!(estimate_system_message(&single), 1 + ROLE_OVERHEAD);
    let pair = system(vec![
        ContentBlock::Text {
            text: "ab".to_string(),
        },
        ContentBlock::Text {
            text: "cd".to_string(),
        },
    ]);
    // 2 + 2 characters plus one blank-line separator, then role overhead.
    assert_eq!(
        estimate_system_message(&pair),
        6_usize.div_ceil(4) + ROLE_OVERHEAD
    );
}

#[test]
fn estimate_tools_tokens_prices_the_schema_part() {
    assert_eq!(estimate_tools_tokens(None), 0);
    let header = EpochHeader {
        config: LlmCallConfig {
            provider: "p".to_string(),
            model: "m".to_string(),
            reasoning_effort: None,
            temperature: None,
            max_tokens: None,
            stop: None,
        },
        adapter_defaults: None,
        tools: Some(vec![]),
    };
    assert_eq!(estimate_tools_tokens(Some(&header)), 0);
    let tools = vec![ToolSchema {
        name: "bash".to_string(),
        description: "Run commands".to_string(),
        parameters: serde_json::Map::new(),
        defer_loading: None,
    }];
    let json_len = serde_json::to_string(&tools).expect("json").len();
    let header = EpochHeader {
        tools: Some(tools),
        ..header
    };
    assert_eq!(
        estimate_tools_tokens(Some(&header)),
        json_len.div_ceil(CHARS_PER_TOKEN) + BLOCK_OVERHEAD
    );
}
