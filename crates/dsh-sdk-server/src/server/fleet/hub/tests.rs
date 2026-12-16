use std::io::Write;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::{Json, Router, routing::any};
use dsh_protocol::ids::MessageId;
use dsh_protocol::llm::FinishReason;
use dsh_protocol::message::{
    AssistantMessage, AssistantRole, ContentBlock, Message, ModelMessageSource, ModelSourceKind,
};

use super::*;

const AGENT: &str = "8ce88a09-7515-41fa-9c73-c80976e8843d";
const GENERATION: &str = "7550f8e9-d736-4c33-8388-e783b0f2c56f";
const MODEL: &str = "fixture-model";

fn final_completion() -> Value {
    json!({"id":"fixture","object":"chat.completion","model":MODEL,
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"retrieved"}}],
        "usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16,"prompt_tokens_details":{"cached_tokens":2}}})
}

#[test]
fn callback_request_uuid_is_stable_and_distinguishes_the_turn_step_and_invocation() {
    let make = |turn, step, prompt| {
        request_id(
            json!([AGENT, GENERATION, "native", turn, step, null]),
            &json!({"input":prompt}),
        )
    };
    let first = make(17, 18, "same");
    let uuid = Uuid::parse_str(&first).unwrap();
    assert_eq!(uuid.get_version_num(), 8);
    assert_eq!(first, make(17, 18, "same"));
    assert_ne!(first, make(17, 21, "same"));
    assert_ne!(first, make(19, 20, "same"));
    assert_ne!(first, make(17, 18, "changed"));
}

#[test]
fn completion_preserves_tools_usage_and_typed_reasoning_for_the_next_request() {
    let items = json!([{"type":"reasoning","encrypted_content":"opaque",
        "summary":[{"type":"summary_text","text":"summary"}]}]);
    let arguments = r#"{"operation":"instructions"}"#;
    let mut completion = final_completion();
    completion["choices"][0]["finish_reason"] = json!("tool_calls");
    completion["choices"][0]["message"] = json!({"role":"assistant","content":null,"reasoning_items":items,
        "tool_calls":[{"id":"call-id","type":"function","function":{"name":"fleet_research","arguments":arguments}}]});
    let chunks = wire::completion(&completion).unwrap();
    assert!(chunks.iter().any(|chunk| matches!(
        chunk, StreamChunk::ReasoningDelta {text,..} if text == "summary"
    )));
    assert!(chunks.iter().any(|chunk| matches!(
        chunk, StreamChunk::Usage { usage } if usage.input_tokens == 10 && usage.cache_read_tokens == Some(2)
    )));
    let stream_blocks = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::BlockEnd { block, .. } => Some((**block).clone()),
            _ => None,
        })
        .collect();
    let Some(StreamChunk::Finish {
        reason: FinishReason::ToolCalls,
        replay_state: Some(replay),
    }) = chunks.last()
    else {
        panic!("missing completed tool call");
    };
    let request = LlmRequest {
        messages: vec![Message::Assistant(AssistantMessage {
            role: AssistantRole::Expected,
            id: MessageId::new("msg"),
            content: stream_blocks,
            source: ModelMessageSource {
                kind: ModelSourceKind::Expected,
                provider: PROVIDER.to_owned(),
                model: MODEL.to_owned(),
                replay_state: Some(json!(replay)),
            },
        })],
        ..LlmRequest::default()
    };
    let config = LlmCallConfig {
        provider: PROVIDER.to_owned(),
        model: MODEL.to_owned(),
        reasoning_effort: None,
        temperature: None,
        max_tokens: Some(1024),
        stop: None,
    };
    let invocation = dsh_llm::chat_completions::invocation(
        &config,
        &request,
        dsh_llm::chat_completions::ChatTransport::SignedHub,
    )
    .unwrap();
    assert_eq!(
        invocation["messages"][0]["tool_calls"][0]["function"]["arguments"],
        arguments
    );
    assert_eq!(invocation["messages"][0]["reasoning_items"], items);
    assert_eq!(invocation["messages"][0]["content"], Value::Null);
    assert!(invocation.get("max_tokens").is_none());
    assert_eq!(invocation["stream"], false);
    assert!(
        request.messages[0]
            .content()
            .iter()
            .any(|block| matches!(block, ContentBlock::Reasoning { .. }))
    );
}

#[tokio::test]
async fn uncertain_post_reads_original_result_without_another_model_submission() {
    let path = format!("/internal/v1/agents/{AGENT}/generations/{GENERATION}/hub-calls");
    let proof = format!("fc_{}", "a".repeat(64));
    let native = format!("fleet-run-{}", "2".repeat(64));
    let id = Uuid::new_v4().to_string();
    let request = FleetHubCall {
        request_id: id.clone(),
        native_run_id: native.clone(),
        invocation: json!({"model":MODEL,"stream":false,"messages":[{"role":"user","content":"hello"}]}),
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/{*path}",
            any({
                let proof = proof.clone();
                let path = path.clone();
                let id = id.clone();
                let native = native.clone();
                move |State(calls): State<Arc<Mutex<Vec<Method>>>>,
                      method: Method,
                      uri: Uri,
                      headers: HeaderMap,
                      body: Bytes| {
                    let proof = proof.clone();
                    let path = path.clone();
                    let id = id.clone();
                    let native = native.clone();
                    async move {
                        assert_eq!(headers[CALLBACK_HEADER].to_str().unwrap(), proof);
                        assert!(!headers.contains_key("authorization"));
                        let mut calls = calls.lock().unwrap();
                        calls.push(method.clone());
                        if method == Method::POST {
                            let packet: FleetHubCall = serde_json::from_slice(&body).unwrap();
                            assert_eq!(uri.path(), path);
                            assert_eq!(packet.request_id, id);
                            assert_eq!(packet.native_run_id, native);
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        assert_eq!(uri.path(), format!("{path}/{id}"));
                        assert_eq!(uri.query().unwrap(), format!("native_run_id={native}"));
                        if calls.len() == 2 {
                            return (
                                StatusCode::CONFLICT,
                                Json(json!({"error":{"code":"request_in_progress"}})),
                            )
                                .into_response();
                        }
                        ([("x-aihub-result", "original")], Json(final_completion())).into_response()
                    }
                }
            }),
        )
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut credential = tempfile::NamedTempFile::new().unwrap();
    write!(
        credential,
        "{}",
        json!({"generation":GENERATION,"token":proof})
    )
    .unwrap();
    let route = HubRoute::load(
        HubCallbackConfig {
            origin,
            credential_file: credential.path().to_owned(),
        },
        AGENT,
        &"1".repeat(64),
        MODEL,
        false,
    )
    .await
    .unwrap();
    let chunks = route.call(&request).await.unwrap();
    assert!(chunks.iter().any(|chunk| matches!(
        chunk, StreamChunk::TextDelta {text,..} if text == "retrieved"
    )));
    assert_eq!(
        *calls.lock().unwrap(),
        [Method::POST, Method::GET, Method::GET]
    );
    server.abort();
}

#[tokio::test]
async fn signed_fleet_routes_two_identical_child_invocations_through_the_admitted_run() {
    use super::super::{FleetOptions, FleetPromptConfig, FleetServer, run_id};
    use crate::composition::SdkComposition;
    use dsh_session::JsonlStore;

    let revision = "b".repeat(64);
    let proof = format!("fc_{}", "a".repeat(64));
    let admitted_id = run_id(AGENT, "delegated");
    let calls = Arc::new(Mutex::new(Vec::<FleetHubCall>::new()));
    let callback = Router::new()
        .route(
            &format!("/internal/v1/agents/{AGENT}/generations/{GENERATION}/hub-calls"),
            any({
                let admitted_id = admitted_id.clone();
                let proof = proof.clone();
                move |State(calls): State<Arc<Mutex<Vec<FleetHubCall>>>>,
                      method: Method,
                      headers: HeaderMap,
                      body: Bytes| {
                    let admitted_id = admitted_id.clone();
                    let proof = proof.clone();
                    async move {
                        assert_eq!(method, Method::POST);
                        assert_eq!(headers[CALLBACK_HEADER], proof);
                        let packet: FleetHubCall = serde_json::from_slice(&body).unwrap();
                        assert_eq!(packet.native_run_id, admitted_id);
                        let messages = packet.invocation["messages"].to_string();
                        let mut completion = final_completion();
                        if messages
                            .contains("Agent lead sent a message: Inspect the signed fixture")
                        {
                            assert!(messages.contains("Persona for the admitted Fleet profile"));
                            completion["choices"][0]["message"]["content"] =
                                json!("signed delegate evidence");
                        } else if messages.matches("Its closing message:").count() >= 2 {
                            completion["choices"][0]["message"]["content"] =
                                json!("Fleet parent received both signed results");
                        } else if messages.contains("started subagent") {
                            completion["choices"][0]["message"]["content"] =
                                json!("Fleet parent waiting for results");
                        } else {
                            completion["choices"][0]["finish_reason"] = json!("tool_calls");
                            let tools = ["first", "second"].map(|name| {
                                json!({
                                    "id":format!("call-{name}"),
                                    "type":"function",
                                    "function":{
                                        "name":"subagent",
                                        "arguments":json!({
                                            "name":name,
                                            "description":"Inspect signed fixture",
                                            "prompt":"Inspect the signed fixture",
                                        }).to_string(),
                                    },
                                })
                            });
                            completion["choices"][0]["message"] = json!({
                                "role":"assistant",
                                "content":null,
                                "tool_calls":tools,
                            });
                        }
                        calls.lock().unwrap().push(packet);
                        Json(completion)
                    }
                }
            }),
        )
        .with_state(Arc::clone(&calls));
    let callback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback_address = callback_listener.local_addr().unwrap();
    let callback_server =
        tokio::spawn(async move { axum::serve(callback_listener, callback).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("workspace");
    let skills = home.path().join("skills");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&skills).unwrap();
    let credential = home.path().join("callback.json");
    std::fs::write(
        &credential,
        json!({"generation":GENERATION,"token":proof}).to_string(),
    )
    .unwrap();
    let token = "local-Fleet-test-token-123456789012345";
    let fleet = FleetServer::new(
        SdkComposition::new(JsonlStore::new(home.path().join("sessions"))),
        AGENT.to_owned(),
        revision.clone(),
        token,
        json!({"cwd":workspace,"provider":PROVIDER,"model":MODEL})
            .as_object()
            .unwrap()
            .clone(),
        FleetOptions {
            hub_callback: Some(HubCallbackConfig {
                origin: format!("http://{callback_address}"),
                credential_file: credential,
            }),
            prompt: Some(FleetPromptConfig {
                persona: Some("Persona for the admitted Fleet profile".to_owned()),
                skills_dir: skills,
            }),
            ..FleetOptions::default()
        },
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(fleet.serve(listener, stop.clone()));
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let response = client
        .post(format!("http://{address}/v1/runs"))
        .bearer_auth(token)
        .header("X-DSH-Deployment-Revision", &revision)
        .header("Idempotency-Key", "delegated")
        .json(&json!({"session_id":"fixture/delegation","input":"Inspect the signed profile"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let receipt: Value = response.json().await.unwrap();
    assert_eq!(receipt["run_id"], admitted_id);
    let events = client
        .get(format!("http://{address}/v1/runs/{admitted_id}/events"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        events.contains("Fleet parent received both signed results"),
        "{events}"
    );
    assert!(events.contains("event: run.completed"), "{events}");
    let packets = calls.lock().unwrap().clone();
    let children: Vec<_> = packets
        .iter()
        .filter(|packet| {
            packet.invocation["messages"]
                .to_string()
                .contains("Agent lead sent a message: Inspect the signed fixture")
        })
        .collect();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].invocation, children[1].invocation);
    assert_ne!(children[0].request_id, children[1].request_id);
    assert!(
        children
            .iter()
            .all(|child| child.native_run_id == admitted_id)
    );
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    callback_server.abort();
}
