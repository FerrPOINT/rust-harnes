use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_mcp::{McpClient, McpError, McpManager, ResourceRequest, ServerConfig};
use dsh_protocol::ids::ToolCallId;
use dsh_tools::{ToolExecutionInput, ToolPipeline, ToolRegistry};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

const VERSION: &str = "2026-07-28";
const URI: &str = "memo://résumé";

#[derive(Default)]
struct Peer {
    requests: Mutex<Vec<String>>,
    lists: AtomicUsize,
    first_list: tokio::sync::Notify,
    subscribe: bool,
    reject_version: bool,
    annotated_tools: bool,
    header_case: Option<HeaderCase>,
    attempts: AtomicUsize,
    executions: AtomicUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderCase {
    Rotated,
    Unchanged,
    ChangedOutput,
    RejectedAgain,
    Uncorrelated,
    RpcOnly,
    LostResponse,
}

impl Peer {
    async fn start(self) -> (Arc<Self>, ServerConfig, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let config = serde_json::from_value(json!({
            "transport":"streamable-http",
            "serverName":"srv",
            "protocolVersion":VERSION,
            "url":url,
        }))
        .unwrap();
        let peer = Arc::new(self);
        let router = Router::new()
            .route("/mcp", post(reply))
            .with_state(peer.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (peer, config, server)
    }

    fn seen(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn reply(
    State(peer): State<Arc<Peer>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let method = request["method"].as_str().unwrap();
    peer.requests.lock().unwrap().push(method.into());
    let params = &request["params"];
    let metadata = &params["_meta"];
    assert_eq!(request["jsonrpc"], "2.0");
    assert_eq!(headers["mcp-protocol-version"], VERSION);
    assert_eq!(headers["mcp-method"], method);
    assert!(!headers.contains_key("mcp-session-id"));
    assert!(!headers.contains_key("last-event-id"));
    assert_eq!(metadata["io.modelcontextprotocol/protocolVersion"], VERSION);
    assert_eq!(
        metadata["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );
    assert_eq!(
        metadata["io.modelcontextprotocol/clientInfo"]["name"],
        "dsh-mcp-client"
    );
    let id = request["id"].as_u64().unwrap();
    let complete = |mut result: Value| {
        result["resultType"] = json!("complete");
        json!({"jsonrpc":"2.0","id":id,"result":result})
    };
    match method {
        "server/discover" if peer.reject_version => (
            StatusCode::BAD_REQUEST,
            Json(json!({"jsonrpc":"2.0","id":id,"error":{
                "code":-32022, "message":"Unsupported protocol version",
                "data":{"supported":["2025-11-25"],"requested":VERSION}
            }})),
        )
            .into_response(),
        "server/discover" => Json(complete(json!({
            "supportedVersions":[VERSION],
            "capabilities":{"tools":{"listChanged":peer.subscribe},"resources":{}},
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"modern","version":"1"}}
        })))
        .into_response(),
        "tools/list" => {
            let count = peer.lists.fetch_add(1, Ordering::AcqRel);
            if count == 0 {
                peer.first_list.notify_one();
            }
            let name = if count > 0 && peer.subscribe {
                "changed"
            } else {
                "ping"
            };
            if let Some(case) = peer.header_case {
                let header = if count == 0 || case == HeaderCase::Unchanged {
                    "Old-Region"
                } else {
                    "New-Region"
                };
                let mut tool = json!({"name":"ping","inputSchema":{"type":"object","properties":{
                    "region":{"type":"string","x-mcp-header":header}
                }}});
                if count > 0 && case == HeaderCase::ChangedOutput {
                    tool["outputSchema"] = json!({"type":"object"});
                }
                return Json(complete(json!({"tools":[tool]}))).into_response();
            }
            if peer.annotated_tools {
                return Json(complete(json!({"tools":[
                    {"name":"ping","inputSchema":{"type":"object","properties":{
                        "context":{"type":"object","properties":{
                            "region":{"type":"string","x-mcp-header":"Region"},
                            "enabled":{"type":"boolean","x-mcp-header":"Enabled"}
                        }},
                        "count":{"type":"integer","x-mcp-header":"Count"},
                        "optional":{"type":"string","x-mcp-header":"Optional"}
                    }}},
                    {"name":"duplicate","inputSchema":{"type":"object","properties":{
                        "x":{"type":"string","x-mcp-header":"Region"},
                        "y":{"type":"string","x-mcp-header":"region"}
                    }}},
                    {"name":"items","inputSchema":{"type":"object","properties":{
                        "x":{"type":"array","items":{"type":"string","x-mcp-header":"Nested"}}
                    }}},
                    {"name":"fractional","inputSchema":{"type":"object","properties":{
                        "x":{"type":"number","x-mcp-header":"Fraction"}
                    }}},
                ]})))
                .into_response();
            }
            Json(complete(
                json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}]}),
            ))
            .into_response()
        }
        "tools/call" => {
            assert_eq!(headers["mcp-name"], "ping");
            if let Some(case) = peer.header_case {
                let attempt = peer.attempts.fetch_add(1, Ordering::AcqRel);
                assert_eq!(params["arguments"], json!({"region":"west"}));
                if attempt == 0 {
                    assert_eq!(headers["mcp-param-old-region"], "west");
                    assert!(!headers.contains_key("mcp-param-new-region"));
                } else {
                    assert_eq!(headers["mcp-param-new-region"], "west");
                    assert!(!headers.contains_key("mcp-param-old-region"));
                }
                if case == HeaderCase::LostResponse {
                    peer.executions.fetch_add(1, Ordering::AcqRel);
                    return std::future::pending::<Response>().await;
                }
                if attempt == 0 || case == HeaderCase::RejectedAgain {
                    let status = if case == HeaderCase::RpcOnly {
                        StatusCode::OK
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    let error_id = if case == HeaderCase::Uncorrelated {
                        id + 100
                    } else {
                        id
                    };
                    return (status, Json(json!({
                        "jsonrpc":"2.0","id":error_id,"error":{"code":-32020,"message":"Header mismatch"}
                    }))).into_response();
                }
                peer.executions.fetch_add(1, Ordering::AcqRel);
            }
            if peer.annotated_tools {
                let arguments = &params["arguments"];
                let region = arguments["context"]["region"].as_str().unwrap();
                let expected = format!("=?base64?{}?=", STANDARD.encode(region));
                assert_eq!(headers["mcp-param-region"], expected);
                assert_eq!(
                    headers["mcp-param-enabled"].to_str().unwrap(),
                    arguments["context"]["enabled"].to_string()
                );
                assert_eq!(headers["mcp-param-count"], "42");
                assert!(!headers.contains_key("mcp-param-optional"));
            }
            let result = if params["arguments"]["requireInput"] == true {
                json!({"jsonrpc":"2.0","id":id,"result":{"resultType":"input_required","requestState":"not logged"}})
            } else {
                complete(json!({"content":[{"type":"text","text":"pong"}]}))
            };
            (
                [("content-type", "text/event-stream")],
                format!("data: {result}\n\n"),
            )
                .into_response()
        }
        "resources/read" => {
            assert_eq!(params["uri"], URI);
            assert_eq!(headers["mcp-name"], "=?base64?bWVtbzovL3LDqXN1bcOp?=");
            Json(complete(json!({"contents":[{"uri":URI,"text":"memo"}]}))).into_response()
        }
        "subscriptions/listen" if peer.subscribe => {
            assert_eq!(params["notifications"]["toolsListChanged"], true);
            peer.first_list.notified().await;
            let ack = json!({"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{
                "notifications":{"toolsListChanged":true},
                "_meta":{"io.modelcontextprotocol/subscriptionId":id},
            }});
            let notice = json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{
                "_meta":{"io.modelcontextprotocol/subscriptionId":id},
            }});
            let done = complete(json!({}));
            (
                [("content-type", "text/event-stream")],
                format!("data: {ack}\n\ndata: {notice}\n\ndata: {done}\n\n"),
            )
                .into_response()
        }
        _ => panic!("unexpected MCP method {method}"),
    }
}

#[tokio::test]
async fn mounted_header_mismatch_replaces_the_catalog_and_executes_once_with_the_corrected_header()
{
    let (peer, config, server) = Peer {
        header_case: Some(HeaderCase::Rotated),
        ..Default::default()
    }
    .start()
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager.connect(config).await.unwrap();
    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(ToolExecutionInput::new(
            ToolCallId::new("header-rotation"),
            "mcp__srv__ping",
            json!({"region":"west"}),
        ))
        .await;
    assert!(!result.is_error(), "{:?}", result.error_info());
    assert_eq!(peer.lists.load(Ordering::Acquire), 2);
    assert_eq!(peer.attempts.load(Ordering::Acquire), 2);
    assert_eq!(peer.executions.load(Ordering::Acquire), 1);
    assert_eq!(
        registry
            .get("mcp__srv__ping", None)
            .unwrap()
            .unwrap()
            .parameters()["properties"]["region"]["x-mcp-header"],
        "New-Region"
    );
    manager
        .call_tool("srv", "ping", json!({"region":"west"}))
        .await
        .unwrap();
    assert_eq!(peer.lists.load(Ordering::Acquire), 2);
    assert_eq!(peer.attempts.load(Ordering::Acquire), 3);
    assert_eq!(peer.executions.load(Ordering::Acquire), 2);
    manager.disconnect_all().await;
    server.abort();
}

#[tokio::test]
async fn low_level_http_call_can_refresh_routing_headers_without_a_mounted_catalog() {
    let (peer, config, server) = Peer {
        header_case: Some(HeaderCase::Rotated),
        ..Default::default()
    }
    .start()
    .await;
    let client = McpClient::connect(&config).await.unwrap();
    assert!(
        client
            .call_tool("ping", json!({"region":"west"}))
            .await
            .is_ok()
    );
    assert_eq!(peer.lists.load(Ordering::Acquire), 2);
    assert_eq!(peer.attempts.load(Ordering::Acquire), 2);
    assert_eq!(peer.executions.load(Ordering::Acquire), 1);
    client.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn retry_requires_a_correlated_http_rejection_and_a_compatible_changed_header() {
    for (case, lists, attempts, executions) in [
        (HeaderCase::Unchanged, 2, 1, 0),
        (HeaderCase::ChangedOutput, 2, 1, 0),
        (HeaderCase::RejectedAgain, 2, 2, 0),
        (HeaderCase::RpcOnly, 1, 1, 0),
        (HeaderCase::Uncorrelated, 1, 1, 0),
        (HeaderCase::LostResponse, 1, 1, 1),
    ] {
        let (peer, mut config, server) = Peer {
            header_case: Some(case),
            ..Default::default()
        }
        .start()
        .await;
        if case == HeaderCase::LostResponse
            && let ServerConfig::StreamableHttp(config) = &mut config
        {
            config.tool_call_timeout_ms = 500;
        }
        let manager = McpManager::new(ToolRegistry::new(), None);
        manager.connect(config).await.unwrap();
        let result = manager
            .call_tool("srv", "ping", json!({"region":"west"}))
            .await;
        let classified = match case {
            HeaderCase::RpcOnly => matches!(result, Err(McpError::Rpc { code: -32020, .. })),
            HeaderCase::Uncorrelated => matches!(result, Err(McpError::Http { status: 400, .. })),
            HeaderCase::LostResponse => matches!(result, Err(McpError::Timeout { .. })),
            _ => matches!(result, Err(McpError::HeaderMismatch { .. })),
        };
        assert!(classified, "{case:?}: {result:?}");
        assert_eq!(peer.lists.load(Ordering::Acquire), lists, "{case:?}");
        assert_eq!(peer.attempts.load(Ordering::Acquire), attempts, "{case:?}");
        assert_eq!(
            peer.executions.load(Ordering::Acquire),
            executions,
            "{case:?}"
        );
        manager.disconnect_all().await;
        server.abort();
    }
}

#[tokio::test]
async fn stateless_http_discovers_calls_over_sse_and_reads_resources() {
    let (peer, config, server) = Peer::default().start().await;
    let client = McpClient::connect(&config).await.unwrap();
    assert_eq!(
        client
            .handshake()
            .as_ref()
            .unwrap()
            .server_info
            .as_ref()
            .unwrap()
            .name,
        "modern"
    );
    assert_eq!(client.list_tools().await.unwrap()[0].name, "ping");
    let result = client.call_tool("ping", json!({})).await.unwrap();
    assert_eq!(result.content[0]["text"], "pong");
    let result = client
        .resource(ResourceRequest::Read { uri: URI })
        .await
        .unwrap();
    assert_eq!(result, json!({"contents":[{"uri":URI,"text":"memo"}]}));
    let error = client
        .call_tool("ping", json!({"requireInput":true}))
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpError::Protocol { reason, .. } if reason.contains("unsupported MCP capability") && !reason.contains("not logged"))
    );
    client.close().await.unwrap();
    assert_eq!(
        peer.seen(),
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "resources/read",
            "tools/list",
            "tools/call"
        ]
    );
    server.abort();
}

#[tokio::test]
async fn stateless_http_mirrors_valid_tool_arguments_and_excludes_invalid_definitions() {
    let (peer, config, server) = Peer {
        annotated_tools: true,
        ..Default::default()
    }
    .start()
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager.connect(config).await.unwrap();
    assert_eq!(
        manager.status("srv").await.unwrap().tool_names,
        ["mcp__srv__ping"]
    );
    let args = json!({
        "context":{"region":"привет\n","enabled":false},
        "region":"unrelated root property","count":42.0,"optional":null,
    });
    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(ToolExecutionInput::new(
            ToolCallId::new("headers"),
            "mcp__srv__ping",
            args.clone(),
        ))
        .await;
    assert!(!result.is_error());

    let mut direct = args;
    direct["context"]["region"] = json!("=?base64?literal?=");
    manager
        .call_tool("srv", "ping", direct.clone())
        .await
        .unwrap();
    for bad in [json!(42.5), json!(9_007_199_254_740_992_u64)] {
        direct["count"] = bad;
        assert!(matches!(
            manager.call_tool("srv", "ping", direct.clone()).await,
            Err(McpError::Protocol { reason, .. }) if reason.contains("safe integer")
        ));
    }
    assert!(matches!(
        manager.call_tool("srv", "duplicate", json!({})).await,
        Err(McpError::Protocol { reason, .. }) if reason.contains("validated definition")
    ));
    assert_eq!(
        peer.seen().iter().filter(|op| *op == "tools/call").count(),
        2
    );
    manager.disconnect_all().await;
    server.abort();
}

#[tokio::test]
async fn rejected_stateless_http_revision_does_not_send_initialize() {
    let (peer, config, server) = Peer {
        reject_version: true,
        ..Default::default()
    }
    .start()
    .await;
    let result = McpClient::connect(&config).await;
    assert!(
        matches!(result, Err(McpError::Rpc { operation, code:-32022, .. }) if operation == "server/discover")
    );
    assert_eq!(peer.seen(), ["server/discover"]);
    server.abort();
}

#[tokio::test]
async fn stateless_http_subscription_refreshes_the_mounted_catalog() {
    let (peer, config, server) = Peer {
        subscribe: true,
        ..Default::default()
    }
    .start()
    .await;
    let manager = McpManager::new(ToolRegistry::new(), None);
    manager.connect(config).await.unwrap();
    assert_eq!(
        manager.status("srv").await.unwrap().tool_names,
        ["mcp__srv__ping"]
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            manager.refresh_tools().await.unwrap();
            if manager.status("srv").await.unwrap().tool_names == ["mcp__srv__changed"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    manager.disconnect_all().await;
    assert_eq!(
        peer.seen()
            .iter()
            .filter(|op| *op == "subscriptions/listen")
            .count(),
        1
    );
    assert!(peer.lists.load(Ordering::Acquire) > 1);
    server.abort();
}
