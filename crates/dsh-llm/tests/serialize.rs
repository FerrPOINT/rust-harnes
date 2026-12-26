//! Tests of request serialization to the Messages wire (`serialize.ts`).

use dsh_llm::DeepSeekConfig;
use dsh_llm::deepseek::{
    DeepSeekOptions, ReplayBlock, WireBlock, WireEffort, WireRole, WireThinkingType, WireTool,
    replay_state, serialize as serialize_request,
};
use dsh_llm::error::codes;
use dsh_llm::provider::LlmRequest;
use dsh_protocol::ids::{MessageId, ReasoningEffortId, ToolCallId};
use dsh_protocol::llm::{LlmCallConfig, ToolSchema};
use dsh_protocol::message::{
    AssistantMessage, AssistantRole, ContentBlock, DeveloperMessage, DeveloperRole, ImageMediaType,
    Message, MessageSource, ModelMessageSource, ModelSourceKind, SystemMessage, SystemPromptSource,
    SystemPromptSourceKind, SystemRole, ToolMessageSource, ToolResultMessage, ToolRole,
    ToolSourceKind, UserMessage, UserRole,
};
use serde_json::{Map, Value};

fn options() -> DeepSeekOptions {
    DeepSeekConfig {
        base_url: Some("https://api.deepseek.com/anthropic".to_string()),
        api_key: Some("sk-test".to_string()),
        ..DeepSeekConfig::default()
    }
    .resolve()
    .expect("config resolves")
}

fn call_config(model: &str) -> LlmCallConfig {
    LlmCallConfig {
        provider: "deepseek-official".to_string(),
        model: model.to_string(),
        reasoning_effort: None,
        temperature: None,
        max_tokens: None,
        stop: None,
    }
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text {
        text: text.to_string(),
    }
}

fn user_message(id: &str, content: Vec<ContentBlock>) -> Message {
    Message::User(UserMessage {
        role: UserRole::Expected,
        id: MessageId::new(id),
        content,
        source: MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    })
}

fn system_message(id: &str, content: Vec<ContentBlock>) -> Message {
    Message::System(SystemMessage {
        role: SystemRole::Expected,
        id: MessageId::new(id),
        content,
        source: SystemPromptSource {
            kind: SystemPromptSourceKind::Expected,
            complete: None,
            reset: None,
            sections: None,
        },
    })
}

fn assistant_message(id: &str, content: Vec<ContentBlock>, replay_state: Option<Value>) -> Message {
    Message::Assistant(AssistantMessage {
        role: AssistantRole::Expected,
        id: MessageId::new(id),
        content,
        source: ModelMessageSource {
            kind: ModelSourceKind::Expected,
            provider: "deepseek-official".to_string(),
            model: "deepseek-flash".to_string(),
            replay_state,
        },
    })
}

fn tool_result(id: &str, call_id: &str, content: Vec<ContentBlock>) -> Message {
    Message::Tool(ToolResultMessage {
        role: ToolRole::Expected,
        id: MessageId::new(id),
        content,
        source: ToolMessageSource {
            kind: ToolSourceKind::Expected,
            call_id: ToolCallId::new(call_id),
        },
        tool_call_id: ToolCallId::new(call_id),
        is_error: None,
    })
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ContentBlock {
    ContentBlock::ToolCall {
        id: ToolCallId::new(id),
        name: name.to_string(),
        arguments: arguments.to_string(),
    }
}

fn developer_message(id: &str, content: Vec<ContentBlock>) -> Message {
    Message::Developer(DeveloperMessage {
        role: DeveloperRole::Expected,
        id: MessageId::new(id),
        content,
        source: MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    })
}

fn request(messages: Vec<Message>) -> LlmRequest {
    LlmRequest {
        messages,
        system: None,
        tools: None,
        session_id: None,
        purpose: None,
    }
}

fn serialize_basic(
    messages: Vec<Message>,
) -> Result<dsh_llm::deepseek::WireRequest, dsh_llm::LlmError> {
    serialize(
        &call_config("deepseek-flash"),
        &options(),
        &request(messages),
    )
}

fn serialize(
    config: &LlmCallConfig,
    options: &DeepSeekOptions,
    request: &LlmRequest,
) -> Result<dsh_llm::deepseek::WireRequest, dsh_llm::LlmError> {
    serialize_request(config, options, request, &Default::default())
}

#[test]
fn serializes_a_basic_user_turn() {
    let wire = serialize_basic(vec![user_message("u1", vec![text("hi")])]).expect("serialize");
    assert_eq!(wire.model, "deepseek-flash");
    assert!(wire.stream);
    assert_eq!(wire.max_tokens, 256_000);
    assert_eq!(wire.thinking.kind, WireThinkingType::Enabled);
    assert_eq!(
        wire.output_config.map(|config| config.effort),
        Some(WireEffort::High)
    );
    assert_eq!(wire.system, None);
    assert_eq!(wire.temperature, None);
    assert_eq!(wire.stop_sequences, None);
    assert_eq!(wire.tools, None);
    assert_eq!(wire.messages.len(), 1);
    assert_eq!(wire.messages[0].role, WireRole::User);
    assert_eq!(
        wire.messages[0].content,
        vec![WireBlock::Text {
            text: "hi".to_string(),
        }]
    );
}

#[test]
fn effort_maps_to_thinking_and_output_config() {
    for (effort, thinking, output) in [
        ("off", WireThinkingType::Disabled, None),
        ("low", WireThinkingType::Enabled, Some(WireEffort::Low)),
        ("high", WireThinkingType::Enabled, Some(WireEffort::High)),
        ("max", WireThinkingType::Enabled, Some(WireEffort::Max)),
    ] {
        let mut config = call_config("deepseek-flash");
        config.reasoning_effort = Some(ReasoningEffortId::new(effort));
        let wire = serialize(
            &config,
            &options(),
            &request(vec![user_message("u1", vec![text("hi")])]),
        )
        .expect("serialize");
        assert_eq!(wire.thinking.kind, thinking, "effort {effort}");
        assert_eq!(
            wire.output_config.map(|config| config.effort),
            output,
            "effort {effort}"
        );
    }
}

#[test]
fn system_prompt_joins_request_system_and_history_system() {
    let mut req = request(vec![
        system_message("s1", vec![text("first"), text("  second  ")]),
        user_message("u1", vec![text("hi")]),
    ]);
    req.system = Some("request".to_string());
    let wire = serialize(&call_config("deepseek-flash"), &options(), &req).expect("serialize");
    assert_eq!(wire.system.as_deref(), Some("request\n\nfirst\n\nsecond"));
}

#[test]
fn in_history_system_update_moves_after_the_user_turn() {
    let wire = serialize_basic(vec![
        user_message("u1", vec![text("a")]),
        system_message("s1", vec![text("upd")]),
        assistant_message("a1", vec![text("b")], None),
    ])
    .expect("serialize");
    assert_eq!(wire.messages.len(), 3);
    assert_eq!(wire.messages[0].role, WireRole::User);
    assert_eq!(wire.messages[1].role, WireRole::System);
    assert_eq!(
        wire.messages[1].content,
        vec![WireBlock::Text {
            text: "upd".to_string(),
        }]
    );
    assert_eq!(wire.messages[2].role, WireRole::Assistant);
}

#[test]
fn tool_change_blocks_outside_developer_messages_fail() {
    let error = serialize_basic(vec![user_message(
        "u1",
        vec![ContentBlock::ToolAddition {
            tool_name: "bash".to_string(),
        }],
    )])
    .expect_err("tool change outside developer must fail");
    assert_eq!(error.code(), codes::UNSUPPORTED_CONTENT);
    assert_eq!(
        error.message(),
        "DeepSeek Messages cannot represent tool-change blocks outside developer messages"
    );
}

#[test]
fn developer_tool_changes_become_system_updates() {
    let wire = serialize_basic(vec![
        user_message("u1", vec![text("a")]),
        developer_message(
            "d1",
            vec![
                ContentBlock::ToolAddition {
                    tool_name: "bash".to_string(),
                },
                ContentBlock::ToolRemoval {
                    tool_name: "read".to_string(),
                },
            ],
        ),
        assistant_message("a1", vec![text("b")], None),
    ])
    .expect("serialize");
    let system = &wire.messages[1];
    assert_eq!(system.role, WireRole::System);
    assert!(system.content.iter().all(WireBlock::is_tool_change));
    assert_eq!(system.content.len(), 2);
}

#[test]
fn pairing_rejects_unresolved_tool_calls() {
    let error = serialize_basic(vec![assistant_message(
        "a1",
        vec![tool_call("c1", "bash", "{}")],
        None,
    )])
    .expect_err("unresolved calls must fail");
    assert_eq!(error.code(), codes::INVALID_REQUEST);
    assert_eq!(
        error.message(),
        "DeepSeek Messages history ends with unresolved tools"
    );
}

#[test]
fn pairing_rejects_duplicate_tool_call_ids() {
    let error = serialize_basic(vec![
        assistant_message(
            "a1",
            vec![tool_call("c1", "bash", "{}"), tool_call("c1", "read", "{}")],
            None,
        ),
        tool_result("t1", "c1", vec![text("ok")]),
    ])
    .expect_err("duplicate ids must fail");
    assert_eq!(error.code(), codes::INVALID_REQUEST);
    assert_eq!(error.message(), "DeepSeek Messages duplicate tool call id");
}

#[test]
fn pairing_rejects_results_without_a_call() {
    let error = serialize_basic(vec![tool_result("t1", "c9", vec![text("ok")])])
        .expect_err("orphan result must fail");
    assert_eq!(error.code(), codes::INVALID_REQUEST);
    assert_eq!(
        error.message(),
        "DeepSeek Messages tool result has no matching call"
    );
}

#[test]
fn pairing_rejects_delayed_results() {
    let error = serialize_basic(vec![
        assistant_message("a1", vec![tool_call("c1", "bash", "{}")], None),
        user_message("u1", vec![text("no result")]),
    ])
    .expect_err("delayed results must fail");
    assert_eq!(error.code(), codes::INVALID_REQUEST);
    assert_eq!(
        error.message(),
        "DeepSeek Messages tool calls need immediate results"
    );
}

#[test]
fn pairing_orders_results_before_user_text() {
    let wire = serialize_basic(vec![
        assistant_message("a1", vec![tool_call("c1", "bash", "{}")], None),
        user_message("u1", vec![text("after")]),
        tool_result("t1", "c1", vec![text("ok")]),
    ])
    .expect("serialize");
    assert_eq!(wire.messages.len(), 2);
    assert!(matches!(
        wire.messages[1].content[0],
        WireBlock::ToolResult { .. }
    ));
    assert!(matches!(
        wire.messages[1].content[1],
        WireBlock::Text { .. }
    ));
}

#[test]
fn assistant_reasoning_replays_native_signatures() {
    let envelope = replay_state(
        "deepseek-flash",
        vec![
            ReplayBlock::reasoning(Some("sig".to_string())),
            ReplayBlock::text(),
        ],
    );
    let wire = serialize_basic(vec![assistant_message(
        "a1",
        vec![
            ContentBlock::Reasoning {
                text: "think".to_string(),
            },
            text("answer"),
        ],
        Some(serde_json::to_value(&envelope).expect("envelope serializes")),
    )])
    .expect("serialize");
    assert_eq!(
        wire.messages[0].content,
        vec![
            WireBlock::Thinking {
                thinking: "think".to_string(),
                signature: Some("sig".to_string()),
            },
            WireBlock::Text {
                text: "answer".to_string(),
            },
        ]
    );
}

#[test]
fn degraded_or_cross_model_replay_drops_signatures() {
    // Foreign envelope kind: metadata is unusable and degraded loudly logged.
    let foreign = serde_json::json!({
        "response": {"kind": "other", "version": 1, "model": "deepseek-flash"},
        "blocks": [{"type": "reasoning", "signature": "sig"}],
    });
    let wire = serialize_basic(vec![assistant_message(
        "a1",
        vec![ContentBlock::Reasoning {
            text: "think".to_string(),
        }],
        Some(foreign),
    )])
    .expect("serialize");
    assert_eq!(
        wire.messages[0].content,
        vec![WireBlock::Thinking {
            thinking: "think".to_string(),
            signature: None,
        }]
    );

    // Same provider, another model: signatures are not portable.
    let cross = replay_state(
        "deepseek-v4-pro",
        vec![ReplayBlock::reasoning(Some("sig".to_string()))],
    );
    let wire = serialize_basic(vec![assistant_message(
        "a1",
        vec![ContentBlock::Reasoning {
            text: "think".to_string(),
        }],
        Some(serde_json::to_value(&cross).expect("envelope serializes")),
    )])
    .expect("serialize");
    assert_eq!(
        wire.messages[0].content,
        vec![WireBlock::Thinking {
            thinking: "think".to_string(),
            signature: None,
        }]
    );
}

#[test]
fn unrepresentable_blocks_fail_loud() {
    let error = serialize_basic(vec![assistant_message(
        "a1",
        vec![ContentBlock::Unknown(serde_json::json!({"type": "weird"}))],
        None,
    )])
    .expect_err("unknown assistant block must fail");
    assert_eq!(error.code(), codes::UNSUPPORTED_CONTENT);
    assert_eq!(
        error.message(),
        "DeepSeek Messages cannot represent assistant content weird"
    );

    let image = ContentBlock::Image {
        attachment: dsh_protocol::message::ImageAttachmentRef {
            attachment_id: dsh_protocol::ids::AttachmentId::new("sha256:x"),
            media_type: ImageMediaType::Png,
            bytes: 1,
            width: 1,
            height: 1,
            name: None,
            original_dimensions: None,
        },
        offloaded: None,
    };
    let error =
        serialize_basic(vec![user_message("u1", vec![image])]).expect_err("image input must fail");
    assert_eq!(error.code(), codes::UNSUPPORTED_CONTENT);
    assert_eq!(
        error.message(),
        "DeepSeek Messages cannot represent user/tool-result content image"
    );
}

#[test]
fn recorded_offloaded_images_render_as_text_in_user_and_tool_inputs() {
    let image = ContentBlock::Image {
        attachment: dsh_protocol::message::ImageAttachmentRef {
            attachment_id: dsh_protocol::ids::AttachmentId::new("sha256:example"),
            media_type: ImageMediaType::Png,
            bytes: 42,
            width: 1,
            height: 1,
            name: Some("example.png".to_owned()),
            original_dimensions: None,
        },
        offloaded: Some(true),
    };
    let wire = serialize_basic(vec![
        user_message("u", vec![image.clone()]),
        assistant_message("a", vec![tool_call("call", "read", "{}")], None),
        tool_result("t", "call", vec![image]),
    ])
    .expect("offloaded references serialize without bytes");
    let placeholder = "[image omitted to fit request image limits; \"example.png\" (sha256:example). No local normalized image path is available; ask the user to attach it again if needed.]";
    assert!(
        matches!(wire.messages[0].content.as_slice(), [WireBlock::Text { text }] if text == placeholder)
    );
    assert!(
        matches!(wire.messages[2].content.as_slice(), [WireBlock::ToolResult { content, .. }]
        if matches!(content.as_slice(), [WireBlock::Text { text }] if text == placeholder))
    );
}

#[test]
fn user_content_drops_reasoning_and_tool_calls_and_skips_empty_messages() {
    let wire = serialize_basic(vec![
        user_message(
            "u1",
            vec![
                text("keep"),
                ContentBlock::Reasoning {
                    text: "drop".to_string(),
                },
                tool_call("c1", "bash", "{}"),
            ],
        ),
        user_message("u2", vec![text("")]),
    ])
    .expect("serialize");
    assert_eq!(wire.messages.len(), 1);
    assert_eq!(
        wire.messages[0].content,
        vec![WireBlock::Text {
            text: "keep".to_string(),
        }]
    );
}

#[test]
fn consecutive_same_role_messages_merge() {
    let wire = serialize_basic(vec![
        user_message("u1", vec![text("one")]),
        user_message("u2", vec![text("two")]),
    ])
    .expect("serialize");
    assert_eq!(wire.messages.len(), 1);
    assert_eq!(wire.messages[0].content.len(), 2);
}

#[test]
fn max_tokens_precedence_config_then_model_then_profile() {
    let mut options = options();
    options.models = vec![dsh_llm::deepseek::CatalogModel {
        id: "m".to_string(),
        name: None,
        description: None,
        context_window: None,
        max_tokens: Some(50_000),
        input_modalities: None,
        system_prompt_update: None,
        tool_update: None,
    }];
    let mut config = call_config("m");
    // Model cap wins over the profile default.
    let wire = serialize(&config, &options, &request(vec![])).expect("serialize");
    assert_eq!(wire.max_tokens, 50_000);
    // An explicit config value wins over both.
    config.max_tokens = Some(7);
    let wire = serialize(&config, &options, &request(vec![])).expect("serialize");
    assert_eq!(wire.max_tokens, 7);
    // Without a model entry, the profile default applies.
    let wire = serialize(&call_config("unknown"), &options, &request(vec![])).expect("serialize");
    assert_eq!(wire.max_tokens, 256_000);
}

#[test]
fn temperature_stop_and_tools_pass_through() {
    let mut config = call_config("deepseek-flash");
    config.temperature = Some(0.5);
    config.stop = Some(vec!["END".to_string()]);
    let parameters: Map<String, Value> =
        serde_json::from_value(serde_json::json!({"type": "object"})).expect("map");
    let mut req = request(vec![user_message("u1", vec![text("hi")])]);
    req.tools = Some(vec![ToolSchema {
        name: "bash".to_string(),
        description: "Run commands".to_string(),
        parameters: parameters.clone(),
        defer_loading: Some(true),
    }]);
    let wire = serialize(&config, &options(), &req).expect("serialize");
    assert_eq!(wire.temperature, Some(0.5));
    assert_eq!(wire.stop_sequences, Some(vec!["END".to_string()]));
    assert_eq!(
        wire.tools,
        Some(vec![WireTool {
            name: "bash".to_string(),
            description: "Run commands".to_string(),
            input_schema: parameters,
            defer_loading: Some(true),
        }])
    );
}

#[test]
fn tool_result_serializes_error_flag_and_content() {
    let mut message = tool_result("t1", "c1", vec![text("failed")]);
    if let Message::Tool(tool) = &mut message {
        tool.is_error = Some(true);
    }
    let wire = serialize_basic(vec![
        assistant_message("a1", vec![tool_call("c1", "bash", "{}")], None),
        message,
    ])
    .expect("serialize");
    assert_eq!(
        wire.messages[1].content,
        vec![WireBlock::ToolResult {
            tool_use_id: "c1".to_string(),
            content: vec![WireBlock::Text {
                text: "failed".to_string(),
            }],
            is_error: Some(true),
        }]
    );
}
