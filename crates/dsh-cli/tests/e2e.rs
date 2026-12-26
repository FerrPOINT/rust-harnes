//! End-to-end tests of the built `dsh-rs` binary: the headless profile runs a
//! task as a subprocess against a loopback mock of the DeepSeek Messages SSE
//! endpoint, and the sdk profile serves JSON-RPC over stdio. The live
//! DeepSeek API is not part of this gate (no credential in the environment);
//! it remains a manual gate — see the crate README.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::task::JoinHandle;

#[cfg(target_os = "linux")]
#[path = "fixtures/linux_sandbox.rs"]
mod linux_sandbox;
#[path = "fixtures/mcp_images.rs"]
mod mcp_images;
#[path = "fixtures/mcp_oauth.rs"]
mod mcp_oauth;
#[path = "fixtures/mcp_output_schema.rs"]
mod mcp_output_schema;

/// The binary under test, built by the same cargo invocation.
const BIN: &str = env!("CARGO_BIN_EXE_dsh-rs");
const NATIVE_SHELL: &str = if cfg!(windows) { "pwsh" } else { "bash" };

/// Overall bound of one e2e scenario; a healthy run settles in seconds.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// One HTTP request the mock observed.
#[derive(Debug)]
struct RecordedRequest {
    /// The request line (`POST /v1/messages HTTP/1.1`).
    request_line: String,
    /// The provider beta selection, if any.
    beta: String,
    content_type: String,
    authorization: String,
    api_key: String,
    resource_header: String,
    body: Vec<u8>,
}

struct MockReply {
    status: &'static str,
    content_type: &'static str,
    body: String,
    delay: Duration,
    release: Option<Arc<tokio::sync::Notify>>,
    body_release: Option<Arc<tokio::sync::Notify>>,
}

impl MockReply {
    fn sse(body: String) -> Self {
        Self {
            status: "200 OK",
            content_type: "text/event-stream",
            body,
            delay: Duration::ZERO,
            release: None,
            body_release: None,
        }
    }

    fn json(status: &'static str, body: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.to_string(),
            delay: Duration::ZERO,
            release: None,
            body_release: None,
        }
    }
}

/// A loopback mock of the DeepSeek Messages and Files endpoints.
struct MockLlm {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    server: JoinHandle<()>,
}

type MessageReply = Arc<dyn Fn(&[u8]) -> Option<MockReply> + Send + Sync>;

impl MockLlm {
    async fn start(responses: Vec<String>) -> Self {
        Self::with_files(
            responses.into_iter().map(MockReply::sse).collect(),
            Vec::new(),
        )
        .await
    }

    async fn with_files(responses: Vec<MockReply>, files: Vec<MockReply>) -> Self {
        let queue = Mutex::new(VecDeque::from(responses));
        Self::with_responder(
            Arc::new(move |_| queue.lock().expect("queue lock").pop_front()),
            files,
        )
        .await
    }

    async fn with_responder(respond: MessageReply, files: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock listener binds");
        let addr = listener.local_addr().expect("listener address");
        let files = Arc::new(Mutex::new(VecDeque::from(files)));
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn({
            let requests = Arc::clone(&requests);
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(serve_connection(
                        stream,
                        Arc::clone(&respond),
                        Arc::clone(&files),
                        Arc::clone(&requests),
                    ));
                }
            }
        });
        Self {
            addr,
            requests,
            server,
        }
    }

    /// The base URL a config points at this mock.
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The recorded requests.
    fn recorded(&self) -> Vec<(String, Value)> {
        self.requests
            .lock()
            .expect("requests lock")
            .iter()
            .filter(|request| request.request_line.starts_with("POST /v1/messages "))
            .map(|request| {
                (
                    request.request_line.clone(),
                    serde_json::from_slice(&request.body).expect("Messages JSON"),
                )
            })
            .collect()
    }
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Serve one connection: read the request, answer the next queued response,
/// close (`connection: close`, one request per connection).
async fn serve_connection(
    stream: tokio::net::TcpStream,
    respond: MessageReply,
    files: Arc<Mutex<VecDeque<MockReply>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.is_err() {
        return;
    }
    let mut content_length = 0usize;
    let mut beta = String::new();
    let mut content_type = String::new();
    let mut authorization = String::new();
    let mut api_key = String::new();
    let mut resource_header = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.is_err() {
            return;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("anthropic-beta") {
                beta = value.trim().to_owned();
            } else if name.eq_ignore_ascii_case("content-type") {
                content_type = value.trim().to_owned();
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_owned();
            } else if name.eq_ignore_ascii_case("x-api-key") {
                api_key = value.trim().to_owned();
            } else if name.eq_ignore_ascii_case("x-mcp-resource-only") {
                resource_header = value.trim().to_owned();
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let files_request = request_line.contains(" /v1/files");
    let response = if files_request {
        files.lock().expect("files queue lock").pop_front()
    } else {
        respond(&body)
    };
    requests
        .lock()
        .expect("requests lock")
        .push(RecordedRequest {
            request_line: request_line.trim().to_string(),
            beta,
            content_type,
            authorization,
            api_key,
            resource_header,
            body,
        });
    let MockReply {
        status,
        content_type,
        body,
        delay,
        release,
        body_release,
    } = response.unwrap_or_else(|| {
        if files_request {
            MockReply::json(
                "404 Not Found",
                json!({"error":{"message":"Files endpoint is unavailable"}}),
            )
        } else {
            MockReply::json(
                "500 Internal Server Error",
                json!({"error":{"type":"mock_exhausted","message":"mock llm: no response queued"}}),
            )
        }
    });
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    let stream = reader.get_mut();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    if let Some(release) = release {
        release.notified().await;
    }
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if let Some(release) = body_release {
        release.notified().await;
    }
    if stream.write_all(body.as_bytes()).await.is_err() {
        return;
    }
    let _ = stream.shutdown().await;
}

/// A minimal successful text reply as an Anthropic Messages SSE stream.
fn sse_text_reply(text: &str) -> String {
    sse_text_blocks(&[text])
}

fn sse_text_blocks(texts: &[&str]) -> String {
    let mut events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
    ];
    for (index, text) in texts.iter().enumerate() {
        events.extend([
            json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": index}),
        ]);
    }
    events.extend([
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]);
    sse_events(&events)
}

fn sse_tool_calls(calls: &[(&str, &str, Value)]) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
    ];
    for (index, (id, name, args)) in calls.iter().enumerate() {
        events.extend([
            json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
            json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args.to_string()}}),
            json!({"type":"content_block_stop","index":index}),
        ]);
    }
    events.extend([
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}),
        json!({"type":"message_stop"}),
    ]);
    sse_events(&events)
}

fn sse_events(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {}\n\n",
                event["type"].as_str().expect("event type"),
                event
            )
        })
        .collect()
}

const FLEET_TOKEN: &str = "local-Fleet-test-token-123456789012345";
const REVISION_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REVISION_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct FleetProcess {
    child: tokio::process::Child,
    client: reqwest::Client,
    origin: String,
}

impl FleetProcess {
    async fn start(directory: &Path, config: &Path) -> Self {
        let mut child = dsh_rs(directory)
            .args(["--profile", "fleet", "--config", config.to_str().unwrap()])
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .kill_on_drop(true)
            .spawn()
            .expect("Fleet process");
        let mut stderr = BufReader::new(child.stderr.take().expect("Fleet stderr"));
        let address = tokio::time::timeout(SCENARIO_TIMEOUT, async {
            let mut line = String::new();
            let mut startup = String::new();
            loop {
                line.clear();
                if stderr.read_line(&mut line).await.expect("Fleet log") == 0 {
                    panic!("Fleet exited before readiness: {startup}");
                }
                if let Some(address) = line
                    .split_whitespace()
                    .find_map(|word| word.strip_prefix("address="))
                    && let Ok(address) = address.parse::<SocketAddr>()
                {
                    break address;
                }
                startup.push_str(&line);
            }
        })
        .await
        .expect("Fleet startup");
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
        Self {
            child,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(12))
                .build()
                .unwrap(),
            origin: format!("http://{address}"),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.origin))
            .bearer_auth(FLEET_TOKEN)
    }

    fn submit(&self, path: &str, key: &str, revision: &str, body: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path)
            .header("Content-Type", "application/json")
            .header("X-DSH-Deployment-Revision", revision)
            .header("Idempotency-Key", key)
            .body(body.to_owned())
    }

    async fn kill(&mut self) {
        self.child.kill().await.expect("stop owned test process");
    }

    async fn snapshot_until(&self, path: &str, ready: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(SCENARIO_TIMEOUT, async {
            loop {
                let response = self
                    .request(reqwest::Method::GET, path)
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let value: Value = response.json().await.unwrap();
                assert_eq!(status, 200, "{value}");
                if ready(&value) {
                    return value;
                }
                assert!(
                    matches!(
                        value["status"].as_str(),
                        Some("queued" | "running" | "waiting_for_approval")
                    ),
                    "unexpected terminal run: {value}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("Fleet interaction arrived")
    }
}

fn fleet_config(root: &Path, mock: &MockLlm, deployment: &str, revision: &str) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    let config = root.join("dsh-rs.toml");
    if !config.exists() {
        write_config(root, &mock.base_url());
    }
    std::fs::write(root.join("fleet.token"), FLEET_TOKEN).unwrap();
    let base = std::fs::read_to_string(&config).unwrap();
    let base = base.split("\n[fleet]").next().unwrap();
    std::fs::write(&config, format!(
        "{base}\n[fleet]\nlisten = \"127.0.0.1:0\"\ndeployment_id = \"{deployment}\"\nrevision = \"{revision}\"\ntoken_file = \"fleet.token\"\n"
    )).unwrap();
    config
}

fn fleet_frames(body: &str) -> Vec<(u64, Value)> {
    body.split("\n\n")
        .filter_map(|frame| {
            let mut seq = None;
            let mut payload = None;
            for line in frame.lines() {
                if let Some(id) = line.strip_prefix("id: ") {
                    seq = Some(id.parse::<u64>().expect("native cursor"));
                }
                if let Some(data) = line.strip_prefix("data: ") {
                    payload = Some(serde_json::from_str(data).expect("SSE payload"));
                }
            }
            seq.zip(payload)
        })
        .collect()
}

async fn fleet_run_id(response: reqwest::Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 202, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn question_reply(call_id: &str) -> String {
    sse_tool_calls(&[(
        call_id,
        "ask_user_question",
        json!({
            "questions": [
                {"id":"format","question":"Which format?","options":[{"label":"Text"},{"label":"JSON"}]},
                {"id":"detail","question":"What should the title be?"}
            ]
        }),
    )])
}

fn provider_tool_result<'a>(request: &'a Value, id: &str) -> &'a Value {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
        .expect("tool result")
}

#[cfg(unix)]
#[tokio::test]
async fn fleet_http_approves_only_a_pending_command_and_records_structured_answers() {
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[("call_elevation", "bash", json!({
                "command":"printf approved > elevated.txt", "description":"Write the approved fixture",
                "sandbox_permissions":"danger-full-access",
            "justification":"Record an approved fixture action"
        }))]),
        question_reply("call_question"),
        sse_text_reply("All interactions recorded"),
    ]).await;
    let scratch = tempfile::tempdir().unwrap();
    let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let worker = FleetProcess::start(scratch.path(), &config).await;
    let caps: Value = worker
        .request(reqwest::Method::GET, "/v1/capabilities")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (feature, endpoint, path) in [
        (
            "run_approval_response",
            "run_approval",
            "/v1/runs/{run_id}/approval",
        ),
        (
            "run_question_response",
            "run_question",
            "/v1/runs/{run_id}/question",
        ),
    ] {
        assert_eq!(caps["features"][feature], true);
        assert_eq!(
            caps["endpoints"][endpoint],
            json!({"method":"POST","path":path})
        );
    }
    assert_eq!(caps["features"]["approval_events"], true);
    assert_eq!(caps["features"]["question_events"], true);

    let id = fleet_run_id(worker.submit("/v1/runs", "approve-and-ask", REVISION_A,
        r#"{"session_id":"fixture/interactions","input":"Record a fixture action and ask about format"}"#,
    ).send().await.unwrap()).await;
    let path = format!("/v1/runs/{id}");
    let approved_file = scratch.path().join("workspace/elevated.txt");
    let approval = worker
        .snapshot_until(&path, |run| run["status"] == "waiting_for_approval")
        .await;
    let approval_id = approval["approval"]["request_id"].as_str().unwrap();
    assert_eq!(approval["approval"]["choices"], json!(["once", "deny"]));
    assert_eq!(approval["approvals"], json!([approval["approval"]]));
    assert!(
        approval["approval"]["prompt"]
            .as_str()
            .unwrap()
            .contains("printf approved > elevated.txt")
    );
    assert!(!approved_file.exists());

    let approval_path = format!("{path}/approval");
    let all = worker
        .request(reqwest::Method::POST, &approval_path)
        .json(&json!({"request_id":approval_id,"choice":"once","resolve_all":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(all.status(), 400);
    assert!(!approved_file.exists());
    let decision = json!({"request_id":approval_id,"choice":"once","resolve_all":false});
    let allowed = worker
        .request(reqwest::Method::POST, &approval_path)
        .json(&decision)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    assert_eq!(allowed.json::<Value>().await.unwrap()["resolved"], 1);
    let repeated = worker
        .request(reqwest::Method::POST, &approval_path)
        .json(&decision)
        .send()
        .await
        .unwrap();
    assert_eq!(repeated.status(), 409);

    let pending = worker
        .snapshot_until(&path, |run| run["questions"][0].is_object())
        .await;
    assert_eq!(std::fs::read_to_string(&approved_file).unwrap(), "approved");
    assert_eq!(pending["status"], "running");
    assert!(pending["approval"].is_null());
    let question = &pending["questions"][0];
    let question_id = question["request_id"].as_str().unwrap();
    assert_eq!(question["questions"][0]["allowCustom"], true);
    assert_eq!(question["questions"][0]["multiSelect"], false);

    let question_path = format!("{path}/question");
    let invalid = worker.request(reqwest::Method::POST, &question_path).json(&json!({
        "request_id":question_id,"response":{"answers":[
            {"id":"format","selected":["Unknown"]},{"id":"detail","selected":[],"custom":"Example"}
        ]}
    })).send().await.unwrap();
    assert_eq!(invalid.status(), 400);
    let supplied = json!({"answers":[
        {"id":"format","selected":["JSON"]},{"id":"detail","selected":[],"custom":"Example"}
    ]});
    let answer = worker
        .request(reqwest::Method::POST, &question_path)
        .json(&json!({"request_id":question_id,"response":supplied}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.json::<Value>().await.unwrap()["resolved"], 1);
    let body = worker
        .request(reqwest::Method::GET, &format!("{path}/events"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = fleet_frames(&body);
    assert_eq!(
        frames
            .iter()
            .map(|(_, event)| event["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "run.created",
            "run.started",
            "approval.request",
            "approval.closed",
            "question.request",
            "question.closed",
            "message.completed",
            "run.completed",
        ]
    );
    assert_eq!(frames[3].1["answered"], true);
    assert_eq!(frames[5].1["answered"], true);
    assert_eq!(
        frames.last().unwrap().1["output"],
        "All interactions recorded"
    );
    let log = std::fs::read_to_string(find_session_log(&scratch.path().join("sessions"))).unwrap();
    let rows = json_lines(&log);
    let approval_row = rows
        .iter()
        .position(|row| row["type"] == "approval/decided")
        .unwrap();
    assert_eq!(rows[approval_row]["data"]["outcome"], "allowed-once");
    assert!(
        rows[..approval_row]
            .iter()
            .all(|row| row["type"] != "tool/result")
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 3);
    let result = provider_tool_result(&requests[2].1, "call_question");
    let echoed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(echoed, supplied);
}

#[tokio::test]
async fn fleet_http_rejects_foreign_and_stale_question_replies() {
    let mock = MockLlm::start(vec![
        question_reply("question_a"),
        question_reply("question_b"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = fleet_config(scratch.path(), &mock, "analyst", REVISION_A);
    let mut worker = FleetProcess::start(scratch.path(), &config).await;
    let input = r#"{"session_id":"fixture/questions","input":"Ask for a format"}"#;
    let mut runs = Vec::new();
    for key in ["first", "second"] {
        let run = fleet_run_id(
            worker
                .submit("/v1/runs", key, REVISION_A, input)
                .send()
                .await
                .unwrap(),
        )
        .await;
        let path = format!("/v1/runs/{run}");
        let snapshot = worker
            .snapshot_until(&path, |value| value["questions"][0].is_object())
            .await;
        runs.push((path, snapshot["questions"][0]["request_id"].clone()));
    }
    let [(first, first_request), (second, second_request)] = runs.as_slice() else {
        panic!("two runs")
    };
    let dismiss =
        |request_id: &Value| json!({"request_id":request_id,"response":{"cancelled":true}});
    let exchange = worker
        .request(reqwest::Method::POST, &format!("{second}/question"))
        .json(&dismiss(first_request))
        .send()
        .await
        .unwrap();
    assert_eq!(exchange.status(), 409);
    let stop = worker
        .request(reqwest::Method::POST, &format!("{first}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(stop.json::<Value>().await.unwrap()["status"], "cancelled");
    let stale = worker
        .request(reqwest::Method::POST, &format!("{first}/question"))
        .json(&dismiss(first_request))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    let stopped_events = worker
        .request(reqwest::Method::GET, &format!("{first}/events"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let stopped = fleet_frames(&stopped_events);
    assert!(
        stopped
            .iter()
            .any(|(_, event)| event["event"] == "question.closed" && event["answered"] == false)
    );
    assert_eq!(stopped.last().unwrap().1["event"], "run.cancelled");
    worker.kill().await;

    let restarted = FleetProcess::start(scratch.path(), &config).await;
    let snapshot = restarted
        .snapshot_until(second, |value| value["status"] == "interrupted")
        .await;
    assert!(snapshot["questions"].is_null());
    let stale = restarted
        .request(reqwest::Method::POST, &format!("{second}/question"))
        .json(&dismiss(second_request))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    let sse = restarted
        .request(reqwest::Method::GET, &format!("{second}/events"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = fleet_frames(&sse);
    assert!(
        frames
            .iter()
            .any(|(_, event)| event["event"] == "question.request"
                && event["request_id"] == *second_request)
    );
    assert_eq!(frames.last().unwrap().1["event"], "run.interrupted");
    assert_eq!(mock.recorded().len(), 2);
}

#[tokio::test]
async fn fleet_http_replays_durable_acceptance_and_streams_native_cursors_after_restart() {
    let scratch = tempfile::tempdir().expect("scratch");
    let a = scratch.path().join("developer");
    let b = scratch.path().join("analyst");
    let mock = MockLlm::start(vec![
        sse_text_reply("developer result"),
        sse_text_blocks(&["analyst", " result"]),
        sse_text_reply("recovered queued input"),
    ])
    .await;
    let config = fleet_config(&a, &mock, "developer", REVISION_A);
    let mut worker = FleetProcess::start(&a, &config).await;
    assert_eq!(
        worker
            .client
            .get(format!("{}/health", worker.origin))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let health: Value = worker
        .request(reqwest::Method::GET, "/health")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "healthy");
    let cap: Value = worker
        .request(reqwest::Method::GET, "/v1/capabilities")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cap["deployment_id"], "developer");
    assert_eq!(cap["features"]["runs_idempotency"]["durable"], true);
    assert_eq!(cap["runtime"]["split_runtime"], false);
    let body = r#"{"session_id":"fixture/session","input":"Run the fixture"}"#;
    assert_eq!(
        worker
            .submit("/v1/runs", "key", REVISION_B, body)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        worker
            .submit(
                "/v1/runs",
                "scoped",
                REVISION_A,
                r#"{"session_id":"fixture/session","input":"Run the fixture","tracker_task":{}}"#
            )
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
    assert!(mock.recorded().is_empty());

    let (a_reply, replay_reply) = tokio::join!(
        worker.submit("/v1/runs", "key", REVISION_A, body).send(),
        worker.submit("/v1/runs", "key", REVISION_A, body).send(),
    );
    let mut receipts = Vec::new();
    for reply in [a_reply.unwrap(), replay_reply.unwrap()] {
        assert_eq!(reply.status(), 202);
        assert_eq!(reply.headers()["x-hermes-session-id"], "fixture/session");
        receipts.push(reply.json::<Value>().await.unwrap());
    }
    assert_ne!(receipts[0]["replayed"], receipts[1]["replayed"]);
    assert_eq!(receipts[0]["run_id"], receipts[1]["run_id"]);
    let id = receipts[0]["run_id"].as_str().unwrap();
    let path = format!("/v1/runs/{id}");
    let events_path = format!("{path}/events");
    let stream = async {
        let response = worker
            .request(reqwest::Method::GET, &events_path)
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        response.text().await.unwrap()
    };
    let (events, snapshot) = tokio::join!(
        stream,
        worker.snapshot_until(&path, |run| run["status"] == "completed"),
    );
    assert_eq!(snapshot["output"], "developer result");
    let frames = fleet_frames(&events);
    assert_eq!(
        frames
            .iter()
            .map(|(_, v)| v["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "run.created",
            "run.started",
            "message.completed",
            "run.completed"
        ]
    );
    assert!(frames.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_eq!(frames.last().unwrap().1["output"], "developer result");
    assert_eq!(mock.recorded().len(), 1);
    assert_eq!(
        worker
            .submit("/v1/runs", "key", REVISION_A, &format!("{body} "))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    worker.kill().await;

    let current = fleet_config(&a, &mock, "developer", REVISION_B);
    let restarted = FleetProcess::start(&a, &current).await;
    let receipt = restarted
        .submit("/v1/runs/lookup", "key", REVISION_A, body)
        .send()
        .await
        .unwrap();
    assert_eq!(receipt.status(), 200);
    let receipt: Value = receipt.json().await.unwrap();
    assert_eq!(receipt["run_id"], id);
    assert_eq!(receipt["status"], "completed");
    assert_eq!(receipt["deployment_revision"], REVISION_A);
    let remainder = restarted
        .request(reqwest::Method::GET, &events_path)
        .header("Last-Event-ID", frames[1].0.to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(fleet_frames(&remainder), frames[2..]);
    assert_eq!(mock.recorded().len(), 1);

    let config = fleet_config(&b, &mock, "analyst", REVISION_A);
    let analyst = FleetProcess::start(&b, &config).await;
    assert_eq!(
        analyst
            .request(reqwest::Method::GET, &path)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let id_b = fleet_run_id(
        analyst
            .submit("/v1/runs", "key", REVISION_A, body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_ne!(&id_b, id);
    let events_b = analyst
        .request(reqwest::Method::GET, &format!("/v1/runs/{id_b}/events"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        fleet_frames(&events_b).last().unwrap().1["output"],
        "analyst result"
    );
    assert_eq!(mock.recorded().len(), 2);

    // Reconstruct the exact crash boundary after the original acceptance row,
    // with no claim or start event following it.
    let queued = scratch.path().join("queued");
    let queued_config = fleet_config(&queued, &mock, "developer", REVISION_A);
    let source_catalog = a.join("sessions");
    let source = find_session_log(&source_catalog);
    let fixture = queued
        .join("sessions")
        .join(source.strip_prefix(source_catalog).unwrap());
    std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
    let log = std::fs::read_to_string(source).unwrap();
    let mut prefix = String::new();
    let mut found = false;
    for line in log.split_inclusive('\n') {
        prefix.push_str(line);
        let value: Value = serde_json::from_str(line).unwrap();
        if value["type"] == "agent/inbox/spliced"
            && value["data"]["inserted"][0]["source"]["fleetRun"].is_object()
        {
            found = true;
            break;
        }
    }
    assert!(found, "Fleet prompt is present in the native inbox journal");
    std::fs::write(&fixture, prefix).unwrap();
    let mut wrong_workspace = FleetProcess::start(&queued, &queued_config).await;
    assert_eq!(
        wrong_workspace
            .request(reqwest::Method::GET, &events_path)
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    assert_eq!(mock.recorded().len(), 2);
    wrong_workspace.kill().await;

    let config_text = std::fs::read_to_string(&queued_config).unwrap();
    let mut profile: toml::Value = toml::from_str(&config_text).unwrap();
    profile["session"]["working_directory"] = "../developer/workspace".into();
    profile["session"]["sessions_dir"] = "../../queued/sessions".into();
    std::fs::write(&queued_config, toml::to_string(&profile).unwrap()).unwrap();
    let queued_worker = FleetProcess::start(&queued, &queued_config).await;
    let saved = queued_worker
        .submit("/v1/runs/lookup", "key", REVISION_A, body)
        .send()
        .await
        .unwrap();
    let saved: Value = saved.json().await.unwrap();
    assert_eq!(saved["status"], "queued");
    assert_eq!(mock.recorded().len(), 2);
    let (recovered, snapshot, duplicate) = tokio::join!(
        queued_worker
            .request(reqwest::Method::GET, &events_path)
            .send(),
        queued_worker.snapshot_until(&path, |run| run["status"] == "completed"),
        queued_worker
            .submit("/v1/runs", "key", REVISION_A, body)
            .send(),
    );
    let duplicate = duplicate.unwrap();
    assert_eq!(duplicate.status(), 202);
    let duplicate: Value = duplicate.json().await.unwrap();
    assert_eq!(duplicate["run_id"], id);
    assert_eq!(duplicate["replayed"], true);
    assert_eq!(snapshot["output"], "recovered queued input");
    let recovered = recovered.unwrap();
    let status = recovered.status();
    let body = recovered.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    let frames = fleet_frames(&body);
    assert_eq!(
        frames
            .iter()
            .filter(|(_, row)| row["event"] == "run.created")
            .count(),
        1
    );
    assert_eq!(frames.last().unwrap().1["output"], "recovered queued input");
    assert_eq!(mock.recorded().len(), 3);
}

#[tokio::test]
async fn fleet_http_stops_active_runs_and_recovers_interrupted_runs_without_resubmitting() {
    let scratch = tempfile::tempdir().expect("scratch");
    let replies = (0..2)
        .map(|_| MockReply {
            delay: Duration::from_secs(45),
            ..MockReply::sse(sse_text_reply("unreachable until the mock unblocks"))
        })
        .collect();
    let mock = MockLlm::with_files(replies, Vec::new()).await;
    let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let mut worker = FleetProcess::start(scratch.path(), &config).await;
    let body = r#"{"session_id":"fixture/session","input":"Run the fixture"}"#;
    let provider_mock = &mock;
    let wait_for_requests = |count| async move {
        tokio::time::timeout(SCENARIO_TIMEOUT, async {
            while provider_mock.recorded().len() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("provider got request");
    };
    let stopped = fleet_run_id(
        worker
            .submit("/v1/runs", "stop-key", REVISION_A, body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    wait_for_requests(1).await;
    let steer = worker
        .request(reqwest::Method::POST, &format!("/v1/runs/{stopped}/steer"))
        .json(&json!({"input":"Use the current workspace"}))
        .send()
        .await
        .unwrap();
    assert_eq!(steer.status(), 200);
    assert_eq!(steer.json::<Value>().await.unwrap()["accepted"], true);
    let log = std::fs::read_to_string(find_session_log(&scratch.path().join("sessions"))).unwrap();
    assert!(log.lines().any(|line| {
        let event: Value = serde_json::from_str(line).unwrap();
        event["type"] == "agent/inbox/spliced"
            && event["data"]["target"] == "next-step"
            && event["data"]["inserted"][0]["content"][0]["text"] == "Use the current workspace"
    }));
    let stop = worker
        .request(reqwest::Method::POST, &format!("/v1/runs/{stopped}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(stop.status(), 200);
    assert_eq!(stop.json::<Value>().await.unwrap()["status"], "cancelled");
    let interrupted = fleet_run_id(
        worker
            .submit("/v1/runs", "restart-key", REVISION_A, body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    wait_for_requests(2).await;
    worker.kill().await;

    let current = fleet_config(scratch.path(), &mock, "developer", REVISION_B);
    let mut wrong_revision = FleetProcess::start(scratch.path(), &current).await;
    let run_path = format!("/v1/runs/{interrupted}");
    assert_eq!(
        wrong_revision
            .request(reqwest::Method::GET, &run_path)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    wrong_revision.kill().await;
    let original = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let restarted = FleetProcess::start(scratch.path(), &original).await;
    let response = restarted
        .request(reqwest::Method::GET, &run_path)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let interrupted = response.json::<Value>().await.unwrap();
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["interrupted"], true);
    let events = restarted
        .request(reqwest::Method::GET, &format!("{run_path}/events"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        fleet_frames(&events).last().unwrap().1["event"],
        "run.interrupted"
    );
    assert_eq!(mock.recorded().len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn fleet_background_bash_settles_before_the_run_ends() {
    let mock = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let response = if messages.contains("background bash job")
                && messages.contains("[status: completed, exit code: 7]")
            {
                sse_text_reply("Fleet received the background outcome")
            } else if messages.contains("started background job bash-") {
                sse_text_reply("Waiting for background Bash")
            } else {
                let command = if messages.contains("Finish the Bash fixture") {
                    "touch finish-ready; while [ ! -f release ]; do sleep 0.02; done; exit 7"
                } else if messages.contains("Cancel the foreground fixture") {
                    "touch active-ready; while [ ! -f release-active ]; do sleep 0.02; done"
                } else {
                    assert!(messages.contains("Stop the Bash fixture"));
                    "touch stop-ready; while [ ! -f release-stop ]; do sleep 0.02; done"
                };
                sse_tool_calls(&[(
                    "background_bash",
                    "bash",
                    json!({
                        "description":"Run an isolated fixture",
                        "command":command,
                        "run_in_background":!messages.contains("Cancel the foreground fixture"),
                        "timeoutMs":30000
                    }),
                )])
            };
            Some(MockReply::sse(response))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
    )
    .unwrap();
    let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let mut worker = FleetProcess::start(scratch.path(), &config).await;
    for (name, input, marker, cause, job_status, run_status) in [
        (
            "finish",
            "Finish the Bash fixture",
            "finish-ready",
            "producer",
            "completed",
            "completed",
        ),
        (
            "stop",
            "Stop the Bash fixture",
            "stop-ready",
            "teardown",
            "killed",
            "cancelled",
        ),
        (
            "cancel",
            "Cancel the foreground fixture",
            "active-ready",
            "kill",
            "killed",
            "cancelled",
        ),
    ] {
        let body = json!({"session_id":name,"input":input}).to_string();
        let run = fleet_run_id(
            worker
                .submit("/v1/runs", name, REVISION_A, &body)
                .send()
                .await
                .unwrap(),
        )
        .await;
        let path = format!("/v1/runs/{run}");
        if name != "cancel" {
            let waiting = worker
                .snapshot_until(&path, |value| {
                    value["output"] == "Waiting for background Bash"
                })
                .await;
            assert_eq!(waiting["status"], "running");
        }
        let workspace = scratch.path().join("workspace");
        tokio::time::timeout(SCENARIO_TIMEOUT, async {
            while !workspace.join(marker).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("running Bash wrote its marker");
        if name != "finish" {
            let response = worker
                .request(reqwest::Method::POST, &format!("{path}/stop"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(response["status"], run_status);
        } else {
            std::fs::write(workspace.join("release"), "").unwrap();
            let finished = worker
                .snapshot_until(&path, |value| value["status"] == run_status)
                .await;
            assert_eq!(finished["output"], "Fleet received the background outcome");
        }
        let project = std::fs::read_dir(scratch.path().join("sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.join(&run).is_dir())
            .unwrap();
        let journal = session_log_lines(&project.join(&run));
        let registered = journal
            .iter()
            .position(|row| row["type"] == "job/registered")
            .unwrap();
        let settled = journal
            .iter()
            .position(|row| row["type"] == "job/settled")
            .unwrap();
        let ended = journal
            .iter()
            .position(|row| row["type"] == "turn/end")
            .unwrap();
        assert!(registered < settled && settled < ended);
        assert_eq!(journal[settled]["data"]["owner"], run);
        assert_eq!(journal[settled]["data"]["status"], job_status);
        assert_eq!(journal[settled]["data"]["cause"], cause);
        if name == "cancel" {
            assert_eq!(journal[settled]["data"]["detail"], "tool call aborted");
            assert!(journal.iter().all(|row| {
                row["type"] != "tool/result"
                    || !row["data"]["message"]["content"]
                        .to_string()
                        .contains("moved to background job")
            }));
        }
    }
    worker.kill().await;
}

#[cfg(unix)]
#[tokio::test]
async fn fleet_user_steer_releases_a_job_read_without_stopping_the_producer() {
    let mock = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let response = if messages.contains("\"tool_use_id\":\"barrier-wait\"") {
                let result = provider_tool_result(&request, "barrier-producer");
                let primary_id = result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("started background job ")
                    .unwrap();
                if messages.contains(&format!("background bash job {primary_id} finished")) {
                    sse_text_reply("Producer finished after steering")
                } else {
                    sse_text_reply("Waiting for the producer to finish")
                }
            } else if messages.contains("\"tool_use_id\":\"barrier-producer\"") {
                let result = provider_tool_result(&request, "barrier-producer");
                let id = result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("started background job ")
                    .unwrap();
                sse_tool_calls(&[(
                    "barrier-wait",
                    "job_output",
                    json!({"job_id":id,"wait":true,"timeout_ms":600000}),
                )])
            } else {
                sse_tool_calls(&[
                    (
                        "barrier-producer",
                        "bash",
                        json!({
                            "description":"Start the producer fixture",
                            "command":"printf 'producer ready\\n'; touch primary-ready; while [ ! -f release-primary ]; do sleep 0.02; done; printf 'producer finished\\n'",
                            "run_in_background":true
                        }),
                    ),
                    (
                        "other-producer",
                        "bash",
                        json!({
                            "description":"Start an independent fixture",
                            "command":"while [ ! -f release-other ]; do sleep 0.02; done",
                            "run_in_background":true
                        }),
                    ),
                ])
            };
            Some(MockReply::sse(response))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).expect("profile");
    std::fs::write(
        &config,
        format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
    )
    .expect("fixture permission profile");
    let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let mut worker = FleetProcess::start(scratch.path(), &config).await;
    let run = fleet_run_id(
        worker
            .submit(
                "/v1/runs",
                "steer-background-wait",
                REVISION_A,
                r#"{"session_id":"fixture","input":"Wait for the barrier-controlled background job."}"#,
            )
            .send()
            .await
            .expect("start run"),
    )
    .await;
    let path = format!("/v1/runs/{run}");
    let workspace = scratch.path().join("workspace");
    let sessions = scratch.path().join("sessions");
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        while !workspace.join("primary-ready").exists()
            || !session_log_lines(&sessions)
                .iter()
                .any(|row| row["type"] == "tool/call" && row["data"]["callId"] == "barrier-wait")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the producer is live and the model has requested a blocking read");
    let journal = session_log_lines(&sessions);
    let job_id = |call: &str| {
        journal
            .iter()
            .find(|row| {
                row["type"] == "job/registered" && row["data"]["toolCall"]["callId"] == call
            })
            .expect("registered background job")["data"]["jobId"]
            .as_str()
            .unwrap()
    };
    let primary = job_id("barrier-producer");
    let other = job_id("other-producer");
    let notices = |row: &Value, id: &str| {
        row["type"] == "agent/inbox/spliced"
            && row["data"]["inserted"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["source"]["kind"] == "tool-jobs"
                        && message["source"]["summary"]
                            .as_str()
                            .is_some_and(|summary| summary.contains(id))
                })
            })
    };
    std::fs::write(workspace.join("release-other"), "").unwrap();
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        while !session_log_lines(&sessions)
            .iter()
            .any(|row| notices(row, other))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the independent completion notice arrives during the wait");

    let response: Value = worker
        .request(reqwest::Method::POST, &format!("{path}/steer"))
        .json(&json!({"input":"STEER_WHILE_WAITING"}))
        .send()
        .await
        .expect("steer request")
        .error_for_status()
        .expect("steer accepted")
        .json()
        .await
        .expect("steer receipt");
    assert_eq!(response["accepted"], true);
    worker
        .snapshot_until(&path, |value| {
            value["output"] == "Waiting for the producer to finish"
        })
        .await;
    assert!(
        !session_log_lines(&sessions)
            .iter()
            .any(|row| { row["type"] == "job/settled" && row["data"]["jobId"] == primary })
    );
    std::fs::write(workspace.join("release-primary"), "").unwrap();
    let completed = worker
        .snapshot_until(&path, |value| value["status"] == "completed")
        .await;
    assert_eq!(completed["output"], "Producer finished after steering");
    worker.kill().await;

    let journal = session_log_lines(&sessions);
    let position = |predicate: &dyn Fn(&Value) -> bool| {
        journal
            .iter()
            .position(predicate)
            .expect("expected journal record")
    };
    let other_notice = position(&|row| notices(row, other));
    let steer = position(&|row| {
        row["type"] == "agent/inbox/spliced"
            && row["data"]["inserted"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["source"]["kind"] == "user"
                        && message["content"][0]["text"] == "STEER_WHILE_WAITING"
                })
            })
    });
    let read = position(&|row| {
        row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == "barrier-wait"
    });
    let settled = position(&|row| row["type"] == "job/settled" && row["data"]["jobId"] == primary);
    let notice = position(&|row| notices(row, primary));
    assert!(other_notice < steer && steer < read && read < settled && settled < notice);
    assert_eq!(
        journal.iter().filter(|row| notices(row, primary)).count(),
        1
    );
    assert_eq!(journal[settled]["data"]["cause"], "producer");
    let result = &journal[read]["data"]["message"];
    assert_eq!(result["isError"], false);
    assert_eq!(
        result["content"][0]["text"],
        "producer ready\n[status: running, user steered]"
    );
    let requests = mock.recorded();
    let after_steer = requests
        .iter()
        .find(|(_, request)| {
            request["messages"]
                .to_string()
                .contains("\"tool_use_id\":\"barrier-wait\"")
        })
        .expect("model request after stepping out of the wait");
    assert!(
        after_steer.1["messages"]
            .to_string()
            .contains("STEER_WHILE_WAITING")
    );
    if let Some(snapshots) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(snapshots).join("sdk/background-wait-steer/session.v4.jsonl");
        let golden = json_lines(&std::fs::read_to_string(fixture).expect("golden journal"));
        let expected = golden
            .iter()
            .find(|row| {
                row["type"] == "tool/result"
                    && row["data"]["message"]["toolCallId"] == "barrier-wait"
            })
            .expect("golden wait result");
        assert_eq!(result["content"], expected["data"]["message"]["content"]);
        assert_eq!(result["isError"], expected["data"]["message"]["isError"]);
    }
}

/// Write the scenario config into `dir` and return its path.
fn write_config(dir: &Path, base_url: &str) -> PathBuf {
    let path = dir.join("dsh-rs.toml");
    std::fs::create_dir(dir.join("workspace")).expect("workspace directory");
    let config = format!(
        "[provider]\nbase_url = \"{base_url}\"\nmodel = \"deepseek-flash\"\n\n[session]\nworking_directory = \"workspace\"\nsessions_dir = \"../sessions\"\n"
    );
    std::fs::write(&path, config).expect("config writes");
    path
}

/// The subprocess preface: the binary in `dir`, without ambient provider env.
fn dsh_rs(dir: &Path) -> Command {
    // A cross-built test carries the build host's path. The Windows runner
    // supplies the path to the exact candidate when running that artifact.
    let binary = std::env::var_os("DSH_E2E_BINARY").unwrap_or_else(|| BIN.into());
    let mut command = Command::new(binary);
    command
        .current_dir(dir)
        .env("DEEPSEEK_API_KEY", "e2e-test-key")
        .env_remove("DEEPSEEK_BASE_URL")
        .env_remove("DSH_HOME")
        .env_remove("DSH_CONFIG_FILE")
        .env_remove("DSH_TELEMETRY_MODE")
        .env_remove("DSH_TELEMETRY_DISABLED")
        .env_remove("DSH_TELEMETRY_OTLP_URL")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// One non-interactive run with a full result.
struct RunResult {
    status: i32,
    stdout: String,
    stderr: String,
}

async fn run_dsh_rs(dir: &Path, args: &[&str]) -> RunResult {
    let child = dsh_rs(dir).args(args).spawn().expect("dsh-rs spawns");
    let output = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
        .await
        .expect("dsh-rs run settles")
        .expect("dsh-rs output");
    RunResult {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).expect("stdout is utf-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr is utf-8"),
    }
}

/// Parse a stdout of newline-delimited JSON.
fn json_lines(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("stdout line parses as JSON"))
        .collect()
}

/// The first `session.v4.jsonl` under `root`.
fn find_session_log(root: &Path) -> PathBuf {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name() == Some(std::ffi::OsStr::new("session.v4.jsonl")) {
                return path;
            }
        }
    }
    panic!("no session.v4.jsonl under {}", root.display());
}

/// The physical session log lines, parsed.
fn session_log_lines(root: &Path) -> Vec<Value> {
    let log = find_session_log(root);
    std::fs::read_to_string(&log)
        .expect("session log reads")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("session log line parses"))
        .collect()
}

async fn run_feedback(dir: &Path, config: &Path, id: &str, disabled: bool) -> std::process::Output {
    let mut command = dsh_rs(dir);
    command
        .env_remove("DEEPSEEK_API_KEY")
        .env("DSH_FEEDBACK_TEST_AUTH", "Bearer collector-fixture")
        .args([
            "feedback",
            "--config",
            config.to_str().unwrap(),
            "--session-id",
            id,
        ])
        .stdin(Stdio::piped())
        .kill_on_drop(true);
    if disabled {
        command.env("DSH_TELEMETRY_DISABLED", "0");
    }
    let mut child = command.spawn().expect("feedback command");
    let mut stdin = child.stdin.take().expect("feedback input");
    stdin.write_all(b"  verified behavior  \n").await.unwrap();
    drop(stdin);
    tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
        .await
        .expect("feedback settles")
        .unwrap()
}

async fn submit_feedback(dir: &Path, config: &Path, id: &str, disabled: bool) -> Value {
    let output = run_feedback(dir, config, id, disabled).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("feedback receipt")
}

#[tokio::test]
async fn otel_requires_new_local_feedback_and_uploads_only_its_committed_prefix() {
    let model = MockLlm::start(vec![
        sse_text_reply("Initial response"),
        sse_text_reply("Resumed response"),
    ])
    .await;
    let collector = MockLlm::with_files(
        vec![
            MockReply::json("200 OK", json!({})),
            MockReply::json("200 OK", json!({"partialSuccess":{"rejectedLogRecords":"1","errorMessage":"fixture rejection"}})),
            MockReply {
                delay: Duration::from_secs(2),
                ..MockReply::json("200 OK", json!({}))
            },
        ],
        Vec::new(),
    ).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &model.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{settings}\n[telemetry]\nmode = \"FEEDBACK_ONLY\"\n\
         [telemetry.exporter]\nurl = \"{}/v1/logs\"\nauthorizationEnv = \"DSH_FEEDBACK_TEST_AUTH\"\n",
            collector.base_url(),
        ),
    )
    .unwrap();
    let session_id = "telemetry-fixture";
    run_sdk_turn(
        scratch.path(),
        &config,
        session_id,
        false,
        "sdk-fixture-key",
        json!([{"type":"text","text":"Start a fixture"}]),
    )
    .await;
    assert!(collector.requests.lock().unwrap().is_empty());
    let catalog = scratch.path().join("sessions");
    assert!(!catalog.join(".anonymous-user-id").exists());
    let initial = session_log_lines(&catalog);
    let extension = json!({
        "type": "future/session-diagnostic",
        "seq": initial.last().unwrap()["seq"].as_u64().unwrap() + 1,
        "time": 1000, "data": {"marker": "retained in feedback export"},
        "ignorable": true, "surfaceOp": null
    });
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(find_session_log(&catalog))
        .unwrap();
    std::io::Write::write_all(&mut file, format!("{extension}\n").as_bytes()).unwrap();
    drop(file);
    let log = session_log_lines(&catalog);
    assert_eq!(log[0]["id"], session_id);

    let workspace_config = scratch.path().join("workspace/telemetry.toml");
    std::fs::copy(&config, &workspace_config).unwrap();
    let untrusted = run_feedback(scratch.path(), &workspace_config, session_id, false).await;
    assert!(!untrusted.status.success());
    assert!(String::from_utf8_lossy(&untrusted.stderr).contains("outside the workspace"));
    assert_eq!(session_log_lines(&catalog), log);
    assert!(collector.requests.lock().unwrap().is_empty());

    let other_config = scratch.path().join("neighbor.toml");
    std::fs::create_dir(scratch.path().join("neighbor")).unwrap();
    let settings = std::fs::read_to_string(&config).unwrap().replace(
        "working_directory = \"workspace\"",
        "working_directory = \"neighbor\"",
    );
    std::fs::write(&other_config, settings).unwrap();
    let outside = run_feedback(scratch.path(), &other_config, session_id, false).await;
    assert!(!outside.status.success());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("was recorded in"));
    assert_eq!(session_log_lines(&catalog), log);
    assert!(collector.requests.lock().unwrap().is_empty());

    let first = submit_feedback(scratch.path(), &config, session_id, false).await;
    assert_eq!(first["otel"]["status"], "accepted", "{first}");
    let published = {
        let requests = collector.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].request_line, "POST /v1/logs HTTP/1.1");
        assert_eq!(requests[0].content_type, "application/json");
        assert_eq!(requests[0].authorization, "Bearer collector-fixture");
        serde_json::from_slice::<Value>(&requests[0].body).unwrap()
    };
    let resource = &published["resourceLogs"][0];
    let logs = resource["scopeLogs"][0]["logRecords"].as_array().unwrap();
    let attribute = |value: &Value, name: &str| {
        value["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == name)
            .expect("wire attribute")["value"]
            .clone()
    };
    assert_eq!(
        attribute(&resource["resource"], "service.name")["stringValue"],
        "deepseek-harness"
    );
    let anonymous = attribute(&resource["resource"], "user.id")["stringValue"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(uuid::Uuid::parse_str(&anonymous).is_ok());
    let exported: Vec<Value> = logs
        .iter()
        .map(|record| {
            assert_eq!(record["eventName"], "session-log");
            assert_eq!(attribute(record, "sessionId")["stringValue"], session_id);
            assert!(record["timeUnixNano"].is_string());
            serde_json::from_str(
                attribute(record, "content")["stringValue"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(
        exported,
        session_log_lines(&catalog)
            .into_iter()
            .filter(|row| row["type"] != "session")
            .collect::<Vec<_>>()
    );
    assert!(exported.contains(&extension));
    assert_eq!(exported.last().unwrap()["type"], "feedback/record");
    assert_eq!(
        exported.last().unwrap()["data"]["text"],
        "verified behavior"
    );
    assert_eq!(exported.last().unwrap()["seq"], first["feedbackSeq"]);
    assert_eq!(first["otel"]["acceptedRecords"], exported.len());

    let resumed = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--session-id",
            session_id,
            "Continue without feedback",
        ],
    )
    .await;
    assert_eq!(resumed.status, 0, "{}", resumed.stderr);
    assert_eq!(collector.requests.lock().unwrap().len(), 1);
    assert!(
        !model.recorded()[1]
            .1
            .to_string()
            .contains("verified behavior")
    );
    assert!(
        !model.recorded()[1]
            .1
            .to_string()
            .contains("retained in feedback export")
    );
    let second = submit_feedback(scratch.path(), &config, session_id, false).await;
    assert_eq!(second["otel"]["status"], "incomplete");
    assert_eq!(second["otel"]["rejectedRecords"], 1);
    assert_eq!(second["otel"]["unconfirmedRecords"], 0);
    let second_request = {
        let requests = collector.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        serde_json::from_slice::<Value>(&requests[1].body).unwrap()
    };
    assert_eq!(
        attribute(&second_request["resourceLogs"][0]["resource"], "user.id")["stringValue"],
        anonymous
    );
    let disabled = submit_feedback(scratch.path(), &config, session_id, true).await;
    assert_eq!(disabled["otel"]["status"], "disabled");
    assert_eq!(collector.requests.lock().unwrap().len(), 2);
    assert_eq!(
        session_log_lines(&catalog).last().unwrap()["seq"],
        disabled["feedbackSeq"]
    );
    let short = scratch.path().join("short-delivery.toml");
    let settings = std::fs::read_to_string(&config)
        .unwrap()
        .replace("[telemetry]", "[telemetry]\nshutdownTimeoutMillis = 500");
    std::fs::write(&short, settings).unwrap();
    let expired = submit_feedback(scratch.path(), &short, session_id, false).await;
    assert_eq!(expired["otel"]["status"], "incomplete");
    assert_eq!(expired["otel"]["failure"], "deadline");
    assert_eq!(expired["otel"]["acceptedRecords"], 0);
    assert_eq!(collector.requests.lock().unwrap().len(), 3);
    assert_eq!(
        session_log_lines(&catalog).last().unwrap()["seq"],
        expired["feedbackSeq"]
    );
}

#[tokio::test]
async fn feedback_honors_the_session_writer_and_sends_size_bounded_otlp_batches() {
    use dsh_protocol::{
        events::{FeedbackRecordData, SessionEvent, SessionEventKind},
        ids::{SessionId, SessionSeq, TimestampMs},
        session::{SessionHeader, SessionRecord},
    };
    use dsh_session::{CreateOptions, JsonlStore, SessionStore};

    let collector = MockLlm::with_responder(
        Arc::new(|_| Some(MockReply::json("200 OK", json!({})))),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &collector.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{settings}\n[telemetry]\nmaxRequestBytes = 2800\n\
         [telemetry.exporter]\nurl = \"{}/v1/logs\"\n",
            collector.base_url()
        ),
    )
    .unwrap();
    let workspace = scratch.path().join("workspace").canonicalize().unwrap();
    let catalog = scratch.path().join("sessions");
    let session_id = SessionId::new("batch-fixture");
    let header: SessionHeader = serde_json::from_value(json!({
        "type":"session","version":4,"id":session_id,"createdAt":0,
        "cwd":workspace,"isSeeded":false,"delegationDepth":0
    }))
    .unwrap();
    let store = JsonlStore::for_workspace(&catalog, &workspace).unwrap();
    let writer = store
        .create(&header, CreateOptions::default())
        .await
        .unwrap();
    let records: Vec<_> = [1100, 10_000, 1100, 1100]
        .iter()
        .enumerate()
        .map(|(seq, chars)| {
            SessionRecord::Event(Box::new(SessionEvent {
                seq: SessionSeq(seq as u64),
                time: TimestampMs(15),
                ignorable: None,
                surface_op: None,
                source_event_seqs: None,
                kind: SessionEventKind::FeedbackRecord(FeedbackRecordData {
                    text: Some("a".repeat(*chars)),
                    category: None,
                }),
            }))
        })
        .collect();
    writer.append(&records).await.unwrap();
    writer.flush().await.unwrap();

    let busy = run_feedback(scratch.path(), &config, session_id.as_str(), false).await;
    assert!(!busy.status.success());
    assert_eq!(session_log_lines(&catalog).len(), 5);
    assert!(collector.requests.lock().unwrap().is_empty());
    writer.close().await.unwrap();
    let receipt = submit_feedback(scratch.path(), &config, session_id.as_str(), false).await;
    assert_eq!(receipt["feedbackSeq"], 4);
    assert_eq!(receipt["otel"]["status"], "incomplete");
    assert_eq!(receipt["otel"]["acceptedRecords"], 4);
    assert_eq!(receipt["otel"]["rejectedRecords"], 1);
    assert_eq!(receipt["otel"]["unconfirmedRecords"], 0);
    let requests = collector.requests.lock().unwrap();
    assert!(requests.len() > 1);
    let mut exported = Vec::new();
    for request in &*requests {
        assert_eq!(request.request_line, "POST /v1/logs HTTP/1.1");
        assert!(request.authorization.is_empty());
        assert!(request.body.len() <= 2800);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        for log in body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
            .as_array()
            .unwrap()
        {
            let content = log["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|attribute| attribute["key"] == "content")
                .unwrap()["value"]["stringValue"]
                .as_str()
                .unwrap();
            let event: Value = serde_json::from_str(content).unwrap();
            exported.push(event["seq"].as_u64().unwrap());
        }
    }
    assert_eq!(exported, [0, 2, 3, 4]);
}

#[tokio::test]
async fn import_sessions_runs_without_provider_configuration() {
    let scratch = tempfile::tempdir().expect("scratch directory");
    let source = scratch.path().join("source");
    let destination = scratch.path().join("destination");
    let log_dir = source.join("_no-cwd/session-to-import");
    std::fs::create_dir_all(&log_dir).expect("source catalog");
    let header = json!({"type": "session", "version": 4, "id": "session-to-import",
        "createdAt": 10, "isSeeded": false, "delegationDepth": 0});
    let event = json!({"type": "sandbox/mode", "seq": 0, "time": 10,
        "data": {"mode": "read-only"}});
    std::fs::write(
        log_dir.join("session.v4.jsonl"),
        format!("{header}\n{event}\n"),
    )
    .expect("session log");
    std::fs::write(scratch.path().join("dsh-rs.toml"), "not-valid-toml")
        .expect("unrelated invalid config");

    let result = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        dsh_rs(scratch.path())
            .env_remove("DEEPSEEK_API_KEY")
            .args(["import-sessions", "--from"])
            .arg(&source)
            .arg("--to")
            .arg(&destination)
            .output(),
    )
    .await
    .expect("offline import settles")
    .expect("CLI output");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        "Imported 1 sessions and 1 records"
    );
    assert_eq!(session_log_lines(&destination), [header, event]);
}

#[tokio::test]
async fn headless_json_run_against_mock_model() {
    let mock = MockLlm::start(vec![sse_text_reply("Hello world")]).await;
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), &mock.base_url());

    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "--json",
            "say hello",
        ],
    )
    .await;

    assert_eq!(
        run.status, 0,
        "stdout: {}
stderr: {}",
        run.stdout, run.stderr
    );
    let events = json_lines(&run.stdout);
    let first = events.first().expect("the session event opens the stream");
    assert_eq!(first["type"], "session");
    let session_id = first["sessionId"].as_str().expect("session id");
    assert!(session_id.starts_with("session-"));
    assert!(first["cwd"].is_string());
    let phases: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "status")
        .filter_map(|event| event["phase"].as_str())
        .collect();
    assert!(
        phases.contains(&"turn_start")
            && phases.contains(&"step_start")
            && phases.contains(&"turn_end"),
        "status phases present: {phases:?}"
    );
    let texts: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "text")
        .filter_map(|event| event["text"].as_str())
        .collect();
    assert_eq!(texts, ["Hello world"], "text events: {events:?}");
    let step_end = events
        .iter()
        .find(|event| event["type"] == "status" && event["phase"] == "step_end")
        .expect("step_end event");
    assert_eq!(step_end["usage"]["inputTokens"], 10);
    assert_eq!(step_end["usage"]["outputTokens"], 5);
    let final_event = events.last().expect("the final event closes the stream");
    assert_eq!(final_event["type"], "final");
    assert_eq!(final_event["sessionId"], session_id);
    assert_eq!(final_event["text"], "Hello world");
    assert_eq!(final_event["reason"]["kind"], "completed");

    // The mock saw exactly one Messages request for the configured route.
    let recorded = mock.recorded();
    assert_eq!(recorded.len(), 1, "one model call: {recorded:?}");
    let (request_line, body) = &recorded[0];
    assert_eq!(request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(body["model"], "deepseek-flash");

    // The durable session log holds the run (model-visible ⟺ logged).
    let lines = session_log_lines(&scratch.path().join("sessions"));
    let user = lines
        .iter()
        .find(|line| line["type"] == "user/message")
        .expect("user message logged");
    assert_eq!(user["data"]["content"][0]["text"], "say hello");
    let assistant = lines
        .iter()
        .find(|line| line["type"] == "assistant/message")
        .expect("assistant message logged");
    assert_eq!(
        assistant["data"]["message"]["content"][0]["text"],
        "Hello world"
    );
    let turn_end = lines
        .iter()
        .find(|line| line["type"] == "turn/end")
        .expect("turn end logged");
    assert_eq!(turn_end["data"]["reason"]["kind"], "completed");
}

#[tokio::test]
async fn headless_adopts_history_and_file_policy_in_a_new_process() {
    let mock = MockLlm::start(vec![
        sse_text_reply("Previous answer"),
        sse_text_reply("Continued answer"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let base_config = std::fs::read_to_string(&config).expect("configuration");
    std::fs::write(
        &config,
        format!("{base_config}\npermission_mode = \"read-only\"\n"),
    )
    .expect("read-only config");
    let args = [
        "--profile",
        "headless",
        "--config",
        config.to_str().expect("config path"),
        "--json",
    ];
    let start = run_dsh_rs(scratch.path(), &[&args[..], &["First request"]].concat()).await;
    assert_eq!(start.status, 0, "{}", start.stderr);
    let events = json_lines(&start.stdout);
    let id = events[0]["sessionId"].as_str().expect("session identity");
    let store = scratch.path().join("sessions");
    let before = session_log_lines(&store);

    let updated_config = base_config.replace("deepseek-flash", "deepseek-v4-pro");
    std::fs::write(&config, updated_config).expect("changed launcher defaults");
    let resumed = run_dsh_rs(
        scratch.path(),
        &[&args[..], &["--session-id", id, "Continue"]].concat(),
    )
    .await;
    assert_eq!(resumed.status, 0, "{}", resumed.stderr);
    let events = json_lines(&resumed.stdout);
    assert_eq!(events[0]["sessionId"], id);
    assert!(
        events
            .iter()
            .any(|event| event["phase"] == "turn_end" && event["turn"] == 2)
    );
    assert_eq!(
        events.last().expect("final projection")["text"],
        "Continued answer"
    );

    let after = session_log_lines(&store);
    assert!(
        after.starts_with(&before),
        "existing journal must be an exact prefix"
    );
    assert!(
        !after[before.len()..]
            .iter()
            .any(|event| event["type"] == "sandbox/mode")
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1["model"], "deepseek-v4-pro");
    assert!(
        requests[1].1["messages"]
            .to_string()
            .contains("Previous answer")
    );
    assert!(
        requests[1].1["tools"]
            .as_array()
            .expect("file tools")
            .iter()
            .all(|tool| tool["name"] != "write")
    );
}

#[tokio::test]
async fn deepseek_session_log_accepts_headers_and_replays_the_pending_suffix() {
    let release = Arc::new(tokio::sync::Notify::new());
    let backend = MockLlm::with_files(
        vec![
            MockReply {
                body_release: Some(Arc::clone(&release)),
                ..MockReply::sse(sse_text_reply("first completion"))
            },
            MockReply::json("400 Bad Request", json!({
                "error":{"type":"invalid_request_error","message":"fixture refused this request"}
            })),
            MockReply::sse(sse_text_reply("continued through SDK")),
            MockReply::sse(sse_text_reply("upload disabled")),
        ],
        Vec::new(),
    ).await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &backend.base_url());
    let settings =
        std::fs::read_to_string(&config).unwrap() + "\n[provider.session_log]\nenabled = true\n";
    std::fs::write(&config, &settings).unwrap();
    let workspace_config = scratch.path().join("workspace/project.toml");
    std::fs::copy(&config, &workspace_config).unwrap();
    let denied = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            workspace_config.to_str().unwrap(),
            "Denied",
        ],
    )
    .await;
    assert_ne!(denied.status, 0);
    assert!(
        denied
            .stderr
            .contains("explicit session log upload requires")
    );
    assert!(backend.recorded().is_empty());

    let config_path = config.to_str().unwrap();
    let args = ["--profile", "headless", "--config", config_path, "--json"];
    let mut command = dsh_rs(scratch.path());
    let child = command
        .args(args)
        .arg("start the fixture")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let catalog = scratch.path().join("sessions");
    let receipt = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if !backend.recorded().is_empty() {
                let current = tokio::fs::read_to_string(find_session_log(&catalog))
                    .await
                    .unwrap();
                if let Some(record) = current
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|row| row["type"] == "session-log-deepseek/delivery-accepted")
                {
                    break record;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("journal receipt is visible while the SSE body is held");
    release.notify_one();
    let outcome = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        outcome.status.success(),
        "{}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    let id = receipt["data"]["sessionId"].as_str().unwrap();
    let failed = run_dsh_rs(
        scratch.path(),
        &[&args[..], &["--session-id", id, "consume the failed reply"]].concat(),
    )
    .await;
    assert!(
        failed.stdout.contains("fixture refused this request")
            || failed.stderr.contains("fixture refused this request")
    );
    assert_eq!(
        session_log_lines(&catalog)
            .iter()
            .filter(|row| row["type"] == "session-log-deepseek/delivery-accepted")
            .count(),
        1,
    );
    run_sdk_turn(
        scratch.path(),
        &config,
        id,
        true,
        "sdk-fixture-key",
        json!([{"type":"text","text":"resume through SDK"}]),
    )
    .await;
    std::fs::write(
        &config,
        settings.replace("enabled = true", "enabled = false"),
    )
    .unwrap();
    let disabled = run_dsh_rs(
        scratch.path(),
        &[&args[..], &["--session-id", id, "leave upload disabled"]].concat(),
    )
    .await;
    assert_eq!(disabled.status, 0, "{}", disabled.stderr);

    let requests = backend.recorded();
    assert_eq!(requests.len(), 4);
    let first = &requests[0].1["dsh_session_log"];
    let failed = &requests[1].1["dsh_session_log"];
    let resumed = &requests[2].1["dsh_session_log"];
    assert_eq!(first["afterSeq"], -1);
    assert_eq!(first["throughSeq"], receipt["data"]["throughSeq"]);
    assert_eq!(first["session"]["id"], id);
    assert_eq!(failed["afterSeq"], first["throughSeq"]);
    assert_eq!(resumed["afterSeq"], failed["afterSeq"]);
    assert!(
        resumed["events"]
            .as_array()
            .unwrap()
            .starts_with(failed["events"].as_array().unwrap())
    );
    assert!(requests[3].1.get("dsh_session_log").is_none());
    assert_eq!(
        session_log_lines(&catalog)
            .iter()
            .filter(|row| row["type"] == "session-log-deepseek/delivery-accepted")
            .count(),
        2,
    );
}

#[tokio::test]
async fn deepseek_session_log_covers_headless_compaction() {
    let mock = MockLlm::start(vec![
        sse_text_reply("first response"),
        sse_text_reply("Retain the earlier decision."),
        sse_text_reply("continued response"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).expect("config")
        + "\n[provider.session_log]\nenabled = true\n\n[compaction]\nthresholdRatio = 0.0025\nheadroomTokens = 1024\nretainTokens = 0\n";
    std::fs::write(&config, settings).expect("write compaction policy");
    let config = config.to_str().expect("config path");
    let old_text = "archived data ".repeat(1_200);
    let first = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config,
            "--json",
            &old_text,
        ],
    )
    .await;
    assert_eq!(first.status, 0, "{}\n{}", first.stdout, first.stderr);
    let events = json_lines(&first.stdout);
    let id = events[0]["sessionId"].as_str().expect("session id");
    let second = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config,
            "--session-id",
            id,
            "--json",
            "current task",
        ],
    )
    .await;
    let requests = mock.recorded();
    assert_eq!(
        second.status,
        0,
        "{}\n{}\n{} requests; {} summary calls",
        second.stdout,
        second.stderr,
        requests.len(),
        requests
            .iter()
            .filter(|(_, body)| body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION"))
            .count()
    );
    assert_eq!(requests.len(), 3);
    let uploads: Vec<_> = requests
        .iter()
        .map(|(_, request)| &request["dsh_session_log"])
        .collect();
    assert_eq!(uploads[0]["afterSeq"], -1);
    assert_eq!(uploads[1]["afterSeq"], uploads[0]["throughSeq"]);
    assert_eq!(uploads[2]["afterSeq"], uploads[1]["throughSeq"]);
    assert!(
        uploads[1]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["type"] == "compaction/start")
    );
    let compact = requests[1].1["messages"].to_string();
    assert!(compact.contains("CONTEXT CHECKPOINT COMPACTION"));
    assert!(compact.contains("archived data"));
    assert!(!compact.contains("current task"));
    let continued = requests[2].1["messages"].to_string();
    assert!(
        continued.contains("Retain the earlier decision.") && continued.contains("current task")
    );
    assert!(!continued.contains("archived data"));
    let log = session_log_lines(&scratch.path().join("sessions"));
    assert_eq!(
        log.iter()
            .filter(|row| row["type"] == "compaction/summary")
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|row| row["type"] == "compaction/end")
            .count(),
        1
    );
}

#[tokio::test]
async fn headless_does_not_replace_a_missing_session_or_an_existing_agent_preset() {
    use std::io::Write;

    let mock = MockLlm::start(vec![sse_text_reply("First answer")]).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let args = [
        "--profile",
        "headless",
        "--config",
        config.to_str().expect("config path"),
        "--json",
    ];
    let store = scratch.path().join("sessions");
    let missing = run_dsh_rs(
        scratch.path(),
        &[&args[..], &["--session-id", "missing-id", "Continue"]].concat(),
    )
    .await;
    assert_eq!(missing.status, 1);
    assert!(missing.stderr.contains("missing-id") && missing.stderr.contains("not found"));
    assert!(!store.exists());
    assert!(mock.recorded().is_empty());

    let start = run_dsh_rs(scratch.path(), &[&args[..], &["First"]].concat()).await;
    assert_eq!(start.status, 0, "{}", start.stderr);
    let events = json_lines(&start.stdout);
    let id = events[0]["sessionId"].as_str().expect("session identity");
    let log = find_session_log(&store);
    let durable = session_log_lines(&store);
    let last = durable.last().expect("last event");
    let preset = json!({
        "type": "agent-preset/selected", "seq": last["seq"].as_u64().expect("sequence") + 1,
        "time": last["time"], "data": {"agentPreset": "reviewer"},
    });
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("fixture journal"),
        "{preset}"
    )
    .expect("persist fixture preset");
    let before = std::fs::read(&log).expect("journal before rejection");
    let rejected = run_dsh_rs(
        scratch.path(),
        &[&args[..], &["--session-id", id, "Continue"]].concat(),
    )
    .await;
    assert_eq!(rejected.status, 1);
    assert!(
        rejected.stderr.contains("agent preset \"reviewer\""),
        "{}",
        rejected.stderr
    );
    assert_eq!(std::fs::read(log).expect("journal after rejection"), before);
    assert_eq!(mock.recorded().len(), 1);
}

#[tokio::test]
async fn headless_file_calls_respect_the_workspace_boundary() {
    let response = sse_events(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call_inside", "name": "write", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": r#"{"file_path":"inside.txt","content":"workspace content"}"#}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "call_outside", "name": "write", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"{"file_path":"../sessions/forbidden.txt","content":"unexpected write"}"#}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ]);
    let mock = MockLlm::start(vec![response, sse_text_reply("Done")]).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "--json",
            "Write a file",
        ],
    )
    .await;
    assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(
        std::fs::read_to_string(scratch.path().join("workspace/inside.txt"))
            .expect("tool wrote the file"),
        "workspace content"
    );
    assert!(!scratch.path().join("sessions/forbidden.txt").exists());
    let events = json_lines(&run.stdout);
    assert!(events.iter().any(|event| event["type"] == "tool_result"
        && event["callId"] == "call_inside"
        && event["status"] == "completed"));
    assert!(events.iter().any(|event| event["type"] == "tool_result"
        && event["callId"] == "call_outside"
        && event["error"]["code"] == "FS_OUTSIDE_ROOT"));
    let requests = mock.recorded();
    assert_eq!(requests.len(), 2);
    let tools: Vec<_> = requests[0].1["tools"]
        .as_array()
        .expect("declared tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        tools,
        [
            "subagent",
            "list_agents",
            "send_message",
            "wait_agent",
            "interrupt_agent",
            "read",
            "write",
            "edit",
            "glob",
            "grep",
            "read_image",
            NATIVE_SHELL,
            "job_list",
            "job_output",
            "job_kill",
            "skill",
            "todo_write"
        ]
    );
    let log = session_log_lines(&scratch.path().join("sessions"));
    assert!(
        log.iter()
            .any(|event| event["type"] == "sandbox/mode"
                && event["data"]["mode"] == "workspace-write")
    );
}

#[tokio::test]
async fn file_attachment_survives_import_and_sdk_resume_with_read_only_session_access() {
    const CONTENT: &str = "first\nportable attachment contents\nlast\n";
    const ID: &str = "eb026d150f3f0a29024eadd8929a5c5e7ae57ea4ba3ad956dba813bfd2917836";
    let scratch = tempfile::tempdir().expect("scratch");
    let root = std::fs::canonicalize(scratch.path()).expect("scratch absolute path");
    let relative = format!(".attachments/v1/files/eb/{ID}/fixture.txt");
    let from = root.join("sessions");
    let to = root.join("moved");
    let original = root.join("fixture.txt");
    let source_alias = from.join(&relative);
    let target_alias = to.join(&relative);
    let source_path = source_alias.to_str().expect("source attachment path");
    let target_path = target_alias.to_str().expect("target attachment path");
    std::fs::write(&original, CONTENT).expect("fixture");
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[
            ("read_before", "read", json!({"file_path":source_path})),
            (
                "write_before",
                "write",
                json!({"file_path":source_path,"content":"unexpected write"}),
            ),
        ]),
        sse_text_reply("read in headless"),
        sse_tool_calls(&[(
            "read_after",
            "read",
            json!({"file_path":target_path,"offset":2,"limit":1}),
        )]),
        sse_text_reply("read in resumed SDK"),
        sse_tool_calls(&[("read_foreign", "read", json!({"file_path":target_path}))]),
        sse_text_reply("the other session got no attachment"),
    ])
    .await;
    let config = write_config(scratch.path(), &mock.base_url());
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--json",
            "--attach-file",
            original.to_str().unwrap(),
            "Use the attachment",
        ],
    )
    .await;
    assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    let events = json_lines(&run.stdout);
    assert!(
        events
            .iter()
            .any(|event| event["callId"] == "read_before" && event["status"] == "completed")
    );
    assert!(
        events.iter().any(|event| event["callId"] == "write_before"
            && event["error"]["code"] == "FS_OUTSIDE_ROOT")
    );
    let session_id = events
        .iter()
        .find(|event| event["type"] == "session")
        .unwrap()["sessionId"]
        .as_str()
        .unwrap();
    let source_log = session_log_lines(&from);
    assert!(source_log.iter().any(|record| {
        record["type"] == "user/message"
            && record["data"]["content"][1]["attachment"]["attachmentId"] == format!("sha256:{ID}")
    }));
    assert_eq!(std::fs::read_to_string(&source_alias).unwrap(), CONTENT);

    let migration = [
        "import-sessions",
        "--from",
        from.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ];
    let missing = run_dsh_rs(scratch.path(), &migration).await;
    assert_eq!(missing.status, 1);
    assert!(missing.stderr.contains("--attachments-from"));
    assert!(!to.exists());
    let mut with_blobs = migration.to_vec();
    let origin = from.join(".attachments/v1");
    with_blobs.extend(["--attachments-from", origin.to_str().unwrap()]);
    let imported = run_dsh_rs(scratch.path(), &with_blobs).await;
    assert_eq!(imported.status, 0, "{}", imported.stderr);
    assert!(imported.stdout.contains("Verified 1 attachment references"));
    let retry = run_dsh_rs(scratch.path(), &with_blobs).await;
    assert_eq!(retry.status, 0, "{}", retry.stderr);
    assert!(retry.stdout.contains("Verified 1 sessions"));
    assert_eq!(std::fs::read_to_string(&target_alias).unwrap(), CONTENT);

    let migrated_config = root.join("moved.toml");
    std::fs::write(
        &migrated_config,
        std::fs::read_to_string(&config)
            .unwrap()
            .replace("../sessions", "../moved"),
    )
    .unwrap();
    run_sdk_turn(
        scratch.path(),
        &migrated_config,
        session_id,
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Read line two of the attachment again."}]),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &migrated_config,
        "unrelated",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Read the named path."}]),
    )
    .await;
    let requests = mock.recorded();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[0]
            .1
            .to_string()
            .contains("verbatim read-only copy saved at")
    );
    assert!(requests[2].1.to_string().contains("moved"));
    assert!(
        !requests[0]
            .1
            .to_string()
            .contains("portable attachment contents")
    );
    let read = provider_tool_result(&requests[3].1, "read_after");
    assert!(
        read.to_string().contains("2: portable attachment contents"),
        "{read}"
    );
    assert_ne!(read["is_error"], true);
    assert_eq!(
        provider_tool_result(&requests[5].1, "read_foreign")["is_error"],
        true
    );
    assert_eq!(std::fs::read_to_string(&target_alias).unwrap(), CONTENT);
}

#[tokio::test]
async fn headless_includes_invoked_workspace_skill_in_the_model_request() {
    let mock = MockLlm::start(vec![sse_text_reply("Done")]).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let skills = scratch.path().join("workspace/.dsh/skills");
    std::fs::create_dir_all(&skills).expect("skill root");
    std::fs::write(
        skills.join("fixture-guide.md"),
        "---\nname: fixture-guide\ndescription: Fixture guide\n---\n\nUse the fixture guide for this check.\n",
    )
    .expect("skill");
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "--json",
            "/fixture-guide",
        ],
    )
    .await;
    assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    let requests = mock.recorded();
    assert_eq!(requests.len(), 1);
    let messages = requests[0].1["messages"].to_string();
    assert!(messages.contains("Fixture guide"));
    assert!(messages.contains("Use the fixture guide for this check."));
    let log = session_log_lines(&scratch.path().join("sessions"));
    let guidance: Vec<_> = log
        .iter()
        .filter_map(|line| line["data"]["source"]["kind"].as_str())
        .filter(|kind| kind.starts_with("skill-"))
        .collect();
    assert_eq!(guidance, ["skill-catalog", "skill-invocation"]);
}

#[cfg(not(windows))]
#[tokio::test]
async fn headless_runs_bash_and_records_both_streams() {
    let input = json!({
        "description": "Write and report a fixture",
        "command": "printf 'fixture' > result.txt; printf 'shell stdout'; printf 'shell stderr' >&2"
    });
    let reply = sse_events(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "bash_fixture", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ]);
    let mock = MockLlm::start(vec![reply, sse_text_reply("Fixture written")]).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).expect("config");
    std::fs::write(
        &config,
        format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
    )
    .expect("full access for this fixture");
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "--json",
            "Write the fixture",
        ],
    )
    .await;
    assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(
        std::fs::read_to_string(scratch.path().join("workspace/result.txt")).expect("Bash file"),
        "fixture"
    );
    let log = session_log_lines(&scratch.path().join("sessions"));
    let result = log
        .iter()
        .find(|line| {
            line["type"] == "tool/result" && line["data"]["message"]["toolCallId"] == "bash_fixture"
        })
        .expect("durable Bash result");
    assert!(result["data"]["error"].is_null());
    assert_eq!(
        result["data"]["message"]["content"][0]["text"],
        "shell stdout\n[stderr]\nshell stderr"
    );
    assert_eq!(mock.recorded().len(), 2);
}

#[cfg(windows)]
#[tokio::test]
async fn default_windows_cli_and_sdk_publish_durable_powershell_results() {
    for profile in ["headless", "sdk"] {
        let call = sse_tool_calls(&[(
            "powershell_fixture",
            "pwsh",
            json!({
                "description":"Write the fixture using Windows PowerShell",
                "command":"if ($env:DEEPSEEK_API_KEY) { throw 'credential exposed' }; \
                           [IO.File]::WriteAllText('pwsh.txt', 'проверка'); \
                           Write-Output 'готово'; [Console]::Error.WriteLine('warning'); exit 7"
            }),
        )]);
        let mock = MockLlm::start(vec![call, sse_text_reply("Fixture written")]).await;
        let scratch = tempfile::tempdir().expect("scratch directory");
        let config = write_config(scratch.path(), &mock.base_url());
        let settings = std::fs::read_to_string(&config).expect("config");
        std::fs::write(
            &config,
            format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
        )
        .expect("full access for this fixture");
        if profile == "sdk" {
            run_sdk_turn(
                scratch.path(),
                &config,
                "test/powershell",
                false,
                "sdk-fixture-key",
                json!([{"type":"text","text":"Write the fixture"}]),
            )
            .await;
        } else {
            let run = run_dsh_rs(
                scratch.path(),
                &[
                    "--profile",
                    profile,
                    "--config",
                    config.to_str().expect("config path"),
                    "Write the fixture",
                ],
            )
            .await;
            assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        }
        assert_eq!(
            std::fs::read_to_string(scratch.path().join("workspace/pwsh.txt")).expect("file"),
            "проверка"
        );
        let requests = mock.recorded();
        assert_eq!(requests.len(), 2);
        let tools = requests[0].1["tools"].as_array().expect("tool catalog");
        assert!(tools.iter().any(|tool| tool["name"] == "pwsh"));
        assert!(!tools.iter().any(|tool| tool["name"] == "bash"));
        let log = session_log_lines(&scratch.path().join("sessions"));
        let result = log
            .iter()
            .find(|row| {
                row["data"]["message"]["toolCallId"] == "powershell_fixture"
                    && row["type"] == "tool/result"
            })
            .expect("durable PowerShell result");
        assert!(result["data"]["error"].is_null());
        let text = result["data"]["message"]["content"][0]["text"]
            .as_str()
            .expect("output");
        assert!(text.contains("готово") && text.contains("warning"));
        assert!(text.ends_with("[exit code: 7]"));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_cli_and_sdk_apply_sandbox_to_powershell() {
    for profile in ["headless", "sdk"] {
        for mode in ["read-only", "workspace-write"] {
            let scratch = tempfile::tempdir().expect("fixture");
            let outside = scratch.path().join("outside.txt");
            let outside_literal = outside.display().to_string().replace('\'', "''");
            let mock = MockLlm::start(vec![
                sse_tool_calls(&[("inside", "pwsh", json!({
                    "description":"Write inside the workspace",
                    "command":"$ErrorActionPreference = 'Stop'; [IO.File]::WriteAllText('inside.txt', 'written')"
                }))]),
                sse_tool_calls(&[("outside", "pwsh", json!({
                    "description":"Try writing outside the workspace",
                    "command":format!("$ErrorActionPreference = 'Stop'; [IO.File]::WriteAllText('{outside_literal}', 'forbidden')")
                }))]),
                sse_text_reply("Sandbox checked"),
            ]).await;
            let config = write_config(scratch.path(), &mock.base_url());
            let settings = std::fs::read_to_string(&config).expect("config");
            std::fs::write(
                &config,
                format!("{settings}\npermission_mode = \"{mode}\"\n"),
            )
            .expect("configure sandbox");
            if profile == "sdk" {
                run_sdk_turn(
                    scratch.path(),
                    &config,
                    "sandbox-fixture",
                    false,
                    "sdk-fixture-key",
                    json!([{"type":"text","text":"Check sandbox"}]),
                )
                .await;
            } else {
                let run = run_dsh_rs(
                    scratch.path(),
                    &[
                        "--profile",
                        profile,
                        "--config",
                        config.to_str().expect("config path"),
                        "Check sandbox",
                    ],
                )
                .await;
                assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
            }
            assert_eq!(mock.recorded().len(), 3, "{profile}: {mode}");
            let inside = scratch.path().join("workspace/inside.txt");
            assert_eq!(
                inside.exists(),
                mode == "workspace-write",
                "{profile}: {mode}"
            );
            assert!(!outside.exists(), "{profile}: {mode}");
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn persistent_pwsh_profile_keeps_state_in_headless_and_sdk() {
    for profile in ["headless", "sdk"] {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[("pwsh_seed", "pwsh", json!({
                "command":"New-Item -ItemType Directory nested | Out-Null; Set-Location nested; $env:DSH_TEST_VALUE = 'retained'"
            }))]),
            sse_tool_calls(&[("pwsh_state", "pwsh", json!({
                "command":"Write-Output \"state=$env:DSH_TEST_VALUE;cwd=$($PWD.Path)\""
            }))]),
            sse_text_reply("Persistent PowerShell verified"),
        ]).await;
        let scratch = tempfile::tempdir().unwrap();
        let config = write_config(scratch.path(), &mock.base_url());
        let settings = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!(
                "{settings}\npermission_mode = \"workspace-write\"\n\n[persistent_pwsh]\ntimeoutMs = 10000\n"
        )).unwrap();
        if profile == "sdk" {
            let frames = run_sdk_turn(
                scratch.path(),
                &config,
                "pwsh-fixture",
                false,
                "e2e-test-key",
                json!([{"type":"text","text":"Check persistent PowerShell"}]),
            )
            .await;
            assert!(
                frames
                    .iter()
                    .any(|frame| frame.to_string().contains("Persistent PowerShell verified"))
            );
        } else {
            let run = run_dsh_rs(
                scratch.path(),
                &[
                    "--profile",
                    profile,
                    "--config",
                    config.to_str().unwrap(),
                    "Check persistent PowerShell",
                ],
            )
            .await;
            assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
            assert!(run.stdout.contains("Persistent PowerShell verified"));
        }
        let requests = mock.recorded();
        assert_eq!(requests.len(), 3, "{profile}");
        let state = provider_tool_result(&requests[2].1, "pwsh_state");
        assert_ne!(state["is_error"], true, "{profile}: {state}");
        let output = state["content"][0]["text"].as_str().unwrap();
        assert!(
            output.contains("state=retained;cwd=") && output.contains("nested"),
            "{profile}: {output}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn persistent_bash_profile_keeps_a_pty_and_resets_it_on_exit_and_timeout() {
    for profile in ["headless", "sdk", "fleet"] {
        check_persistent_bash(profile).await;
    }
}

#[cfg(target_os = "linux")]
async fn check_persistent_bash(profile: &str) {
    let read = if profile == "sdk" {
        "printf '%s\n' \"$BASHPID\" > reader.pid; printf 'waiting-for-input\n'; read -r answer"
    } else {
        "python3 -c 'import os; open(\"reader.pid\", \"w\").write(str(os.getpid())); print(\"waiting-for-input\", flush=True); os.read(0, 100)'"
    };
    let waits_for_input =
        format!("printf 'after-timeout=%s\\n' \"$PTY_VALUE\"; export PTY_VALUE=waiting; {read}");
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[("tty_seed", "bash", json!({
            "command":"test -t 0 && test -t 1 && test -t 2 && printf 'tty-ready\\n'; mkdir nested; cd nested; export PTY_VALUE=retained"
        }))]),
        sse_tool_calls(&[("tty_state", "bash", json!({
            "command":"sleep 0.8;\tprintf 'state=%s:%s\\n' \"$PTY_VALUE\" \"$PWD\"; (exit 4)"
        }))]),
        sse_tool_calls(&[("tty_exit", "bash", json!({
            "command":"printf 'before-exit'; exit 7"
        }))]),
        sse_tool_calls(&[("tty_timeout", "bash", json!({
            "command":"printf 'after-exit=%s\\n' \"$PTY_VALUE\"; export PTY_VALUE=timed; printf 'before-timeout\\n'; sleep 45"
        }))]),
        sse_tool_calls(&[("tty_input", "bash", json!({
            "command":waits_for_input
        }))]),
        sse_tool_calls(&[("tty_restart", "bash", json!({
            "command":"printf 'after-input=%s\\n' \"$PTY_VALUE\"; sleep 45 & printf '%s\\n' \"$!\" > background.pid"
        }))]),
        sse_text_reply("Persistent Bash verified"),
    ]).await;
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!(
        "{settings}\npermission_mode = \"danger-full-access\"\n\n[persistent_bash]\ntimeoutMs = 2200\n"
    )).unwrap();
    if profile == "fleet" {
        let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
        let mut fleet = FleetProcess::start(scratch.path(), &config).await;
        let run = fleet_run_id(
            fleet
                .submit(
                    "/v1/runs",
                    "pty-fixture",
                    REVISION_A,
                    r#"{"session_id":"fixture/pty","input":"Check persistent Bash"}"#,
                )
                .send()
                .await
                .unwrap(),
        )
        .await;
        let snapshot = fleet
            .snapshot_until(&format!("/v1/runs/{run}"), |value| {
                value["status"] == "completed"
            })
            .await;
        assert_eq!(snapshot["output"], "Persistent Bash verified");
        fleet.kill().await;
    } else if profile == "sdk" {
        let frames = run_sdk_turn(
            scratch.path(),
            &config,
            "pty-fixture",
            false,
            "e2e-test-key",
            json!([{"type":"text","text":"Check persistent Bash"}]),
        )
        .await;
        assert!(
            frames
                .iter()
                .any(|frame| frame.to_string().contains("Persistent Bash verified"))
        );
    } else {
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                profile,
                "--config",
                config.to_str().unwrap(),
                "Check persistent Bash",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        assert!(run.stdout.contains("Persistent Bash verified"));
    }
    let requests = mock.recorded();
    assert_eq!(requests.len(), 7, "{profile}");
    let bash = requests[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "bash")
        .unwrap();
    assert_eq!(bash["input_schema"]["required"], json!(["command"]));
    assert_eq!(
        bash["input_schema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert!(
        !requests[0].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "job_output")
    );
    let result = |i: usize, id: &str| {
        let value = provider_tool_result(&requests[i].1, id);
        assert_ne!(value["is_error"], true, "{profile} {id}: {value}");
        let output = value["content"][0]["text"].as_str().unwrap();
        assert!(
            !output.contains("__DSH_PERSISTENT_BASH_"),
            "{profile} {id}: {output}"
        );
        output
    };
    assert_eq!(
        result(1, "tty_seed"),
        "tty-ready\n[Command finished with exit code 0]"
    );
    let state = result(2, "tty_state");
    assert!(
        state.starts_with("state=retained:")
            && state.contains("/nested\n")
            && state.ends_with("[Command finished with exit code 4]"),
        "{profile} {state}"
    );
    let exit = result(3, "tty_exit");
    assert!(exit.starts_with("before-exit"), "{profile}: {exit:?}");
    assert!(
        exit.lines().any(|line| line == "[shell exited: code 7]"),
        "{profile}: {exit:?}"
    );
    assert!(exit.contains("shell was reset"));
    let elapsed = result(4, "tty_timeout");
    assert!(
        elapsed.contains("after-exit=\nbefore-timeout"),
        "{profile} {elapsed}"
    );
    assert!(elapsed.contains("[Command timed out]") && elapsed.contains("shell was reset"));
    let waiting = result(5, "tty_input");
    assert!(
        waiting.starts_with("after-timeout=\nwaiting-for-input\n"),
        "{profile}: {waiting:?}"
    );
    assert!(waiting.contains("[Command stopped while waiting for terminal input]"));
    assert!(waiting.contains("shell was reset"));
    let reader: u32 = std::fs::read_to_string(workspace.join("reader.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !live_linux_pid(reader),
        "{profile} left its input reader running"
    );
    let pid: u32 = std::fs::read_to_string(workspace.join("background.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        result(6, "tty_restart"),
        format!("after-input=\n[1] {pid}\n[Command finished with exit code 0]"),
    );
    assert!(
        !live_linux_pid(pid),
        "{profile} left its background PID running"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fleet_stop_cancels_the_active_persistent_pty_before_terminal_state() {
    let mock = MockLlm::start(vec![sse_tool_calls(&[("cancel_pty", "bash", json!({
        "command":"printf '%s\\n' \"$BASHPID\" > shell.pid; sleep 45 & printf '%s\\n' \"$!\" > child.pid; wait"
    }))])]).await;
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!(
        "{settings}\npermission_mode = \"danger-full-access\"\n\n[persistent_bash]\ntimeoutMs = 30000\n"
    )).unwrap();
    let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
    let mut fleet = FleetProcess::start(scratch.path(), &config).await;
    let run = fleet_run_id(
        fleet
            .submit(
                "/v1/runs",
                "stop-pty",
                REVISION_A,
                r#"{"session_id":"fixture/stop-pty","input":"Run the persistent shell"}"#,
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    let [shell, child] = tokio::time::timeout(SCENARIO_TIMEOUT, async {
        loop {
            let pid = |name| {
                std::fs::read_to_string(workspace.join(name))
                    .ok()
                    .and_then(|value| value.trim().parse::<u32>().ok())
            };
            if let (Some(shell), Some(child)) = (pid("shell.pid"), pid("child.pid")) {
                return [shell, child];
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("persistent Bash wrote its process receipts");
    assert!(live_linux_pid(shell) && live_linux_pid(child));
    let stopped: Value = fleet
        .request(reqwest::Method::POST, &format!("/v1/runs/{run}/stop"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stopped["status"], "cancelled");
    assert!(!live_linux_pid(shell) && !live_linux_pid(child));
    let journal = session_log_lines(&scratch.path().join("sessions"));
    let aborted = journal
        .iter()
        .position(|row| {
            row["type"] == "tool/result"
                && row["data"]["message"]["toolCallId"] == "cancel_pty"
                && row["data"]["error"]["code"] == "ABORTED"
        })
        .unwrap();
    let ended = journal
        .iter()
        .position(|row| row["type"] == "turn/end")
        .unwrap();
    assert!(aborted < ended);
    fleet.kill().await;
}

#[cfg(target_os = "linux")]
fn live_linux_pid(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, fields)| !fields.starts_with("Z ") && !fields.starts_with("X "))
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn configured_lsp_navigates_current_source_and_fences_workspace_paths() {
    for profile in ["headless", "sdk", "fleet"] {
        check_lsp_navigation(profile).await;
    }
}

#[cfg(target_os = "linux")]
async fn check_lsp_navigation(profile: &str) {
    let query = |operation, path| {
        json!({
            "operation":operation,"file_path":path,"line":1,"character":5,
        })
    };
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[
            ("foreign_lsp", "lsp", query("hover", "../outside.rs")),
            ("symlink_lsp", "lsp", query("hover", "through-link.rs")),
            (
                "definition_lsp",
                "lsp",
                query("goToDefinition", "source sample.rs"),
            ),
            (
                "references_lsp",
                "lsp",
                query("findReferences", "source sample.rs"),
            ),
            (
                "implementation_lsp",
                "lsp",
                query("goToImplementation", "source sample.rs"),
            ),
        ]),
        sse_tool_calls(&[(
            "change_source",
            "write",
            json!({"file_path":"source sample.rs","content":format!("🥝fn changed() {{}}\n// {}", "x".repeat(160_000))}),
        )]),
        sse_tool_calls(&[("hover_lsp", "lsp", query("hover", "source sample.rs"))]),
        sse_text_reply("Navigation verified"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let config = write_config(scratch.path(), &mock.base_url());
    let server = scratch.path().join("language_server.py");
    let receipt = scratch.path().join("language-server.receipt");
    std::fs::write(&server, include_str!("fixtures/lsp_server.py")).unwrap();
    std::fs::write(workspace.join("source sample.rs"), "🥝fn original() {}").unwrap();
    std::fs::write(scratch.path().join("outside.rs"), "outside the workspace").unwrap();
    std::os::unix::fs::symlink(
        scratch.path().join("outside.rs"),
        workspace.join("through-link.rs"),
    )
    .unwrap();
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{settings}\npermission_mode = \"danger-full-access\"\n\
             \n[lsp]\nmaxLocations = 1\n\
             \n[lsp.servers.fixture]\ncommand = \"/usr/bin/python3\"\nargs = {}\n\
             extensionToLanguage = {{ \".rs\" = \"rust\" }}\n\
             initializationOptions = {{ fixture = true }}\n\
             configuration = {{ enabled = true }}\n\
             env = {{ FIXTURE_TOKEN = \"fixture\", DSH_FIXTURE = \"fixture\" }}\n",
            json!([server, receipt]),
        ),
    )
    .unwrap();
    if profile == "fleet" {
        let config = fleet_config(scratch.path(), &mock, "developer", REVISION_A);
        let mut fleet = FleetProcess::start(scratch.path(), &config).await;
        let run = fleet_run_id(
            fleet
                .submit(
                    "/v1/runs",
                    "lsp-fixture",
                    REVISION_A,
                    r#"{"session_id":"fixture/lsp","input":"Navigate the source"}"#,
                )
                .send()
                .await
                .unwrap(),
        )
        .await;
        let snapshot = fleet
            .snapshot_until(&format!("/v1/runs/{run}"), |value| {
                value["status"] == "completed"
            })
            .await;
        assert_eq!(snapshot["output"], "Navigation verified");
        fleet.kill().await;
    } else if profile == "sdk" {
        let frames = run_sdk_turn(
            scratch.path(),
            &config,
            "lsp-fixture",
            false,
            "e2e-test-key",
            json!([{"type":"text","text":"Navigate the source"}]),
        )
        .await;
        assert!(
            frames
                .iter()
                .any(|frame| frame.to_string().contains("Navigation verified"))
        );
    } else {
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                profile,
                "--config",
                config.to_str().unwrap(),
                "Navigate the source",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        assert!(run.stdout.contains("Navigation verified"));
    }
    let requests = mock.recorded();
    assert_eq!(requests.len(), 4);
    let tools = requests[0].1["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "lsp"));
    let result = |id| {
        provider_tool_result(&requests[3].1, id)["content"][0]["text"]
            .as_str()
            .unwrap()
    };
    assert_eq!(result("definition_lsp"), "source sample.rs:1:5");
    assert_eq!(
        result("references_lsp"),
        "source sample.rs:1:5\n… 1 more location omitted (limit 1)."
    );
    assert_eq!(result("implementation_lsp"), "No results.");
    assert!(result("hover_lsp").contains("🥝fn changed() {}"));
    for id in ["foreign_lsp", "symlink_lsp"] {
        assert!(result(id).contains("outside the session workspace"));
    }
    assert_eq!(
        std::fs::read_to_string(receipt)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "start",
            "initialized",
            "open:🥝fn original() {}",
            "close",
            "open:🥝fn original() {}",
            "close",
            "open:🥝fn original() {}",
            "close",
            "open:🥝fn changed() {}",
            "close",
            "exit"
        ]
    );
    let log = session_log_lines(&scratch.path().join("sessions"));
    for id in ["foreign_lsp", "symlink_lsp"] {
        let failure = log
            .iter()
            .find(|line| {
                line["type"] == "tool/result" && line["data"]["message"]["toolCallId"] == id
            })
            .unwrap();
        assert_eq!(
            failure["data"]["error"]["code"], "LSP_FILE_OUTSIDE_WORKSPACE",
            "{profile}"
        );
    }
}

#[tokio::test]
async fn headless_refuses_an_existing_store_inside_the_workspace() {
    let mock = MockLlm::start(Vec::new()).await;
    let scratch = tempfile::tempdir().expect("scratch directory");
    let config = write_config(scratch.path(), &mock.base_url());
    let nested = scratch.path().join("workspace/sessions");
    std::fs::create_dir(&nested).expect("nested journal directory");
    let receipt = nested.join("existing-log");
    std::fs::write(&receipt, "existing data").expect("existing journal data");
    let config_text = std::fs::read_to_string(&config).expect("config text");
    std::fs::write(&config, config_text.replace("../sessions", "sessions"))
        .expect("nested store config");
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "Write a file",
        ],
    )
    .await;
    assert_eq!(run.status, 1);
    assert!(
        run.stderr.contains("must be outside the tool workspace"),
        "{}",
        run.stderr
    );
    assert_eq!(
        std::fs::read_to_string(receipt).expect("original data"),
        "existing data"
    );
    assert!(mock.recorded().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn headless_promotes_the_running_shell_and_preserves_its_output_cursor() {
    let mock = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let result = |id| {
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|message| message["content"].as_array().unwrap())
                    .find(|row| row["type"] == "tool_result" && row["tool_use_id"] == id)
            };
            let reply = if result("read_promoted").is_some() {
                sse_text_reply("Read the same Bash process")
            } else if result("new_shell").is_some() {
                let promoted = provider_tool_result(&request, "promote_bash");
                let lines = promoted["content"][0]["text"].as_str().unwrap();
                let id = lines
                    .lines()
                    .last()
                    .unwrap()
                    .strip_prefix("[still running after 600ms; moved to background job ")
                    .unwrap()
                    .trim_end_matches(']');
                sse_tool_calls(&[(
                    "read_promoted",
                    "job_output",
                    json!({"job_id":id,"wait":true,"timeout_ms":10000}),
                )])
            } else if result("promote_bash").is_some() {
                sse_tool_calls(&[(
                    "new_shell",
                    "bash",
                    json!({
                        "description":"Inspect the ready foreground shell",
                        "command":"printf 'fresh:%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$BASHPID\"; touch release",
                        "timeoutMs":10000,
                    }),
                )])
            } else if result("seed_shell").is_some() {
                sse_tool_calls(&[(
                    "promote_bash",
                    "bash",
                    json!({
                        "description":"Wait for the next command in the fixture",
                        "command":"printf '%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$BASHPID\"; printf '\\342\\202'; while [ ! -f ../release ]; do sleep 0.02; done; printf '\\254\\nafter:%s\\n' \"$BASHPID\"",
                        "timeoutMs":600,
                    }),
                )])
            } else {
                sse_tool_calls(&[(
                    "seed_shell",
                    "bash",
                    json!({
                        "description":"Set persistent state and enter the child directory",
                        "command":"mkdir nested; cd nested; export DSH_FIXTURE_STATE=seeded; printf 'seed:%s\\n' \"$BASHPID\"",
                    }),
                )])
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
    )
    .unwrap();
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "Run the timeout fixture",
        ],
    )
    .await;
    assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("Read the same Bash process"));
    let requests = mock.recorded();
    let last = &requests.last().unwrap().1;
    let text = |id| {
        provider_tool_result(last, id)["content"][0]["text"]
            .as_str()
            .unwrap()
    };
    let pid = text("seed_shell").trim().strip_prefix("seed:").unwrap();
    let promoted = text("promote_bash");
    assert!(
        promoted.starts_with(&format!("seeded:{pid}\n")),
        "{promoted}"
    );
    assert!(promoted.contains("[still running after 600ms; moved to background job bash-"));
    assert!(text("new_shell").starts_with("fresh::"));
    assert_ne!(text("new_shell").trim(), format!("fresh::{pid}"));
    assert_eq!(
        text("read_promoted"),
        format!("€\nafter:{pid}\n[status: completed, exit code: 0]"),
    );

    let journal = session_log_lines(&scratch.path().join("sessions"));
    let registered = journal
        .iter()
        .position(|row| {
            row["type"] == "job/registered" && row["data"]["toolCall"]["callId"] == "promote_bash"
        })
        .unwrap();
    let shown = journal
        .iter()
        .position(|row| {
            row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == "promote_bash"
        })
        .unwrap();
    let settled = journal
        .iter()
        .position(|row| {
            row["type"] == "job/settled"
                && row["data"]["jobId"] == journal[registered]["data"]["jobId"]
        })
        .unwrap();
    assert!(registered < shown && shown < settled);
    assert_eq!(journal[settled]["data"]["cause"], "producer");
    let cwd = scratch
        .path()
        .join("workspace/nested")
        .canonicalize()
        .unwrap();
    assert_eq!(journal[shown]["data"]["meta"]["cwd"], json!(cwd));
    if let Some(snapshots) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let snapshot =
            PathBuf::from(snapshots).join("session/bash-startup-timeout/session.v4.jsonl");
        let golden = json_lines(&std::fs::read_to_string(snapshot).unwrap());
        let expected = golden
            .iter()
            .find(|row| {
                row["type"] == "tool/result"
                    && row["data"]["message"]["toolCallId"] == "bash-startup-timeout"
            })
            .unwrap();
        let id = journal[registered]["data"]["jobId"].as_str().unwrap();
        let marker = expected["data"]["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .replace("1ms", "600ms")
            .replace("{{id:1}}", id);
        assert_eq!(promoted.lines().last().unwrap(), marker);
        assert_eq!(
            journal[shown]["data"]["message"]["isError"],
            expected["data"]["message"]["isError"]
        );
    }
}

#[tokio::test]
async fn sdk_background_jobs_stream_and_enforce_session_ownership() {
    let stream = if cfg!(windows) {
        "Write-Output 'first output'; [IO.File]::WriteAllText('stream-ready', ''); \
         while (!(Test-Path -LiteralPath 'release')) { Start-Sleep -Milliseconds 20 }; \
         Write-Output 'last output'; [Console]::Error.Write('last error')"
    } else {
        "printf 'first output\n'; touch stream-ready; while [ ! -f release ]; \
         do sleep 0.02; done; printf 'last output\n'; printf 'last error' >&2"
    };
    let stop = if cfg!(windows) {
        "Start-Sleep -Seconds 45; [IO.File]::WriteAllText('stop-escaped', '')"
    } else {
        "sleep 45; touch stop-escaped"
    };
    let scratch = tempfile::tempdir().expect("scratch directory");
    let workspace = scratch.path().join("workspace");
    let mock = MockLlm::with_responder(
        Arc::new({
            let progress = Mutex::new((0, String::new(), String::new()));
            move |body| {
                let request = serde_json::from_slice::<Value>(body).expect("model request");
                let mut progress = progress.lock().unwrap();
                let reply = match progress.0 {
                    0 => sse_tool_calls(&[
                        (
                            "launch_stream",
                            NATIVE_SHELL,
                            json!({
                                "description":"Stream a test fixture",
                                "command":stream,
                                "run_in_background":true
                            }),
                        ),
                        (
                            "launch_stop",
                            NATIVE_SHELL,
                            json!({
                                "description":"Wait until the owner stops the fixture",
                                "command":stop,
                                "run_in_background":true
                            }),
                        ),
                    ]),
                    1 => {
                        let job_id = |id| {
                            provider_tool_result(&request, id)["content"][0]["text"]
                                .as_str()
                                .unwrap()
                                .strip_prefix("started background job ")
                                .unwrap()
                                .to_owned()
                        };
                        progress.1 = job_id("launch_stream");
                        progress.2 = job_id("launch_stop");
                        sse_text_reply("Fixtures started")
                    }
                    2 => sse_tool_calls(&[
                        ("other_list", "job_list", json!({})),
                        ("other_read", "job_output", json!({"job_id":progress.1})),
                        ("other_stop", "job_kill", json!({"job_id":progress.2})),
                    ]),
                    3 => sse_text_reply("Neighbor checked"),
                    4 => sse_tool_calls(&[
                        ("owner_list", "job_list", json!({})),
                        ("live_read", "job_output", json!({"job_id":progress.1})),
                        (
                            "owner_stop",
                            "job_kill",
                            json!({"job_id":progress.2,"reason":"fixture stopped by owner"}),
                        ),
                        (
                            "stopped_read",
                            "job_output",
                            json!({"job_id":progress.2,"wait":true,"timeout_ms":10000}),
                        ),
                    ]),
                    5 => sse_text_reply("Live output read"),
                    6 => sse_tool_calls(&[(
                        "final_read",
                        "job_output",
                        json!({"job_id":progress.1,"wait":true,"timeout_ms":10000}),
                    )]),
                    7 => sse_text_reply("Final output read"),
                    _ => return None,
                };
                progress.0 += 1;
                Some(MockReply::sse(reply))
            }
        }),
        Vec::new(),
    )
    .await;
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{settings}\npermission_mode = \"danger-full-access\"\n"),
    )
    .unwrap();
    let mut child = dsh_rs(scratch.path())
        .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    let mut calls = vec![(
        "initialize",
        json!({"cwd":workspace,"provider":"deepseek-official","model":"deepseek-flash"}),
    )];
    for (session, prompt) in [
        ("owner", "Start the jobs"),
        ("neighbor", "Check my jobs"),
        ("owner", "Read the live stream and stop the other job"),
        ("owner", "Read the final stream"),
    ] {
        calls.push((
            "session/query",
            json!({"sessionId":session,"contentBlocks":[{"type":"text","text":prompt}]}),
        ));
        calls.push(("session/wait", json!({"sessionId":session})));
    }
    calls.push(("shutdown", json!({})));
    for (index, (method, params)) in calls.into_iter().enumerate() {
        if index == 3 {
            tokio::time::timeout(SCENARIO_TIMEOUT, async {
                while !workspace.join("stream-ready").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("first output written by the background command");
        }
        if index == 7 {
            std::fs::write(workspace.join("release"), "").unwrap();
        }
        let id = (index + 1) as i64;
        send_sdk_request(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await;
        let response = read_until_response(&mut reader, &mut lines, id).await;
        assert!(response["error"].is_null(), "{method}: {response}");
    }
    assert!(
        tokio::time::timeout(SCENARIO_TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 8);
    let tool_text = |at: usize, id: &str| {
        provider_tool_result(&requests[at].1, id)["content"][0]["text"]
            .as_str()
            .unwrap()
    };
    assert_eq!(tool_text(3, "other_list"), "(no background jobs)");
    for id in ["other_read", "other_stop"] {
        assert_eq!(provider_tool_result(&requests[3].1, id)["is_error"], true);
        assert!(tool_text(3, id).contains("Unknown background job"));
    }
    assert_eq!(
        tool_text(5, "owner_list")
            .matches(&format!("[{NATIVE_SHELL}] running"))
            .count(),
        2
    );
    assert_eq!(
        tool_text(5, "live_read").replace("\r\n", "\n"),
        "first output\n[status: running]"
    );
    assert!(
        tool_text(5, "owner_stop")
            .starts_with(&format!("requested cancellation of job {NATIVE_SHELL}-"))
    );
    assert!(tool_text(5, "stopped_read").contains("[status: killed, fixture stopped by owner]"));
    assert_eq!(
        tool_text(7, "final_read").replace("\r\n", "\n"),
        "last output\n[stderr]\nlast error\n[status: completed, exit code: 0]"
    );
    assert!(!workspace.join("stop-escaped").exists());
    let store = scratch.path().join("sessions");
    let project = std::fs::read_dir(store)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("owner/session.v4.jsonl").is_file())
        .expect("session project");
    let owner = session_log_lines(&project.join("owner"));
    let neighbor = session_log_lines(&project.join("neighbor"));
    let jobs: Vec<_> = owner
        .iter()
        .filter(|line| {
            matches!(
                line["type"].as_str(),
                Some("job/registered" | "job/settled")
            )
        })
        .collect();
    assert_eq!(jobs.len(), 4);
    assert!(jobs.iter().all(|line| line["data"]["owner"] == "owner"));
    for (call, cause, status) in [
        ("launch_stream", "producer", "completed"),
        ("launch_stop", "kill", "killed"),
    ] {
        let facts: Vec<_> = jobs
            .iter()
            .filter(|line| line["data"]["toolCall"]["callId"] == call)
            .collect();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0]["type"], "job/registered");
        assert_eq!(facts[1]["type"], "job/settled");
        assert_eq!(facts[1]["data"]["jobId"], facts[0]["data"]["jobId"]);
        assert_eq!(facts[1]["data"]["cause"], cause);
        assert_eq!(facts[1]["data"]["status"], status);
    }
    assert!(!neighbor.iter().any(|line| {
        line["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("job/"))
    }));
}

#[tokio::test]
async fn headless_text_mode_prints_final_text() {
    let mock = MockLlm::start(vec![sse_text_reply("Hello world")]).await;
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), &mock.base_url());

    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "say hello",
        ],
    )
    .await;

    assert_eq!(
        run.status, 0,
        "stdout: {}
stderr: {}",
        run.stdout, run.stderr
    );
    assert_eq!(run.stdout, "Hello world\n");
}

#[tokio::test]
async fn headless_without_task_fails() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), "http://127.0.0.1:1");

    // stdin is a closed pipe, not a terminal: the read yields nothing, which
    // is a runtime refusal (exit 1), not a usage error.
    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
        ],
    )
    .await;
    assert_eq!(run.status, 1, "stderr: {}", run.stderr);
    assert!(
        run.stderr.contains("a task is required"),
        "stderr: {}",
        run.stderr
    );
}

#[tokio::test]
async fn unknown_profile_is_a_usage_error() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let run = run_dsh_rs(scratch.path(), &["--profile", "bogus", "task"]).await;
    assert_eq!(run.status, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("bogus"), "stderr: {}", run.stderr);
}

#[tokio::test]
async fn sdk_profile_rejects_task_arguments() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let run = run_dsh_rs(scratch.path(), &["--profile", "sdk", "task"]).await;
    assert_eq!(run.status, 2, "stderr: {}", run.stderr);
    assert!(
        run.stderr.contains("takes no task arguments"),
        "stderr: {}",
        run.stderr
    );
}

#[tokio::test]
async fn unknown_config_field_fails_loud() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = scratch.path().join("dsh-rs.toml");
    std::fs::write(&config, "bogus = 1\n").expect("config writes");

    let run = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "task",
        ],
    )
    .await;
    assert_eq!(run.status, 1, "stderr: {}", run.stderr);
    assert!(
        run.stderr.contains("unknown field"),
        "stderr: {}",
        run.stderr
    );
}

#[tokio::test]
async fn missing_api_key_fails_loud() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), "http://127.0.0.1:1");

    let mut command = dsh_rs(scratch.path());
    command.env_remove("DEEPSEEK_API_KEY");
    let child = command
        .args([
            "--profile",
            "headless",
            "--config",
            config.to_str().expect("config path"),
            "task",
        ])
        .spawn()
        .expect("dsh-rs spawns");
    let output = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
        .await
        .expect("run settles")
        .expect("output");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).expect("stderr is utf-8");
    assert!(stderr.contains("DEEPSEEK_API_KEY"), "stderr: {stderr}");
}

/// Read stdout lines until the JSON-RPC response with `id` arrives; returns
/// every line read, parsed.
async fn read_until_response(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    lines_read: &mut Vec<Value>,
    id: i64,
) -> Value {
    loop {
        let value = read_sdk_frame(reader).await;
        lines_read.push(value.clone());
        if value["id"] == id {
            return value;
        }
    }
}

async fn read_sdk_frame(reader: &mut BufReader<tokio::process::ChildStdout>) -> Value {
    let mut line = String::new();
    let read = tokio::time::timeout(SCENARIO_TIMEOUT, reader.read_line(&mut line))
        .await
        .expect("JSON-RPC frame arrives")
        .expect("stdout reads");
    assert!(read > 0, "stdout closed before a JSON-RPC frame arrived");
    serde_json::from_str(line.trim()).expect("line parses")
}

async fn send_sdk_request(stdin: &mut tokio::process::ChildStdin, request: Value) {
    let line = format!("{request}\n");
    stdin
        .write_all(line.as_bytes())
        .await
        .expect("request writes");
    stdin.flush().await.expect("request flushes");
}

#[tokio::test]
async fn sdk_profile_routes_a_tool_question_to_its_jsonrpc_host() {
    let mock = MockLlm::start(vec![
        question_reply("sdk_question"),
        sse_text_reply("Answered"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let mut child = dsh_rs(scratch.path())
        .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut frames = Vec::new();
    send_sdk_request(&mut stdin, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "cwd":scratch.path().join("workspace"),"provider":"deepseek-official","model":"deepseek-flash",
        "capabilities":{"userQuestions":true}
    }})).await;
    assert!(read_until_response(&mut reader, &mut frames, 1).await["result"].is_object());
    send_sdk_request(&mut stdin, json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
        "sessionId":"question-sdk", "contentBlocks":[{"type":"text","text":"Ask about output format"}]
    }})).await;
    assert!(read_until_response(&mut reader, &mut frames, 2).await["result"].is_object());
    let request = if let Some(frame) = frames
        .iter()
        .find(|frame| frame["method"] == "user-question/ask")
    {
        frame.clone()
    } else {
        tokio::time::timeout(SCENARIO_TIMEOUT, async {
            loop {
                let frame = read_sdk_frame(&mut reader).await;
                if frame["method"] == "user-question/ask" {
                    break frame;
                }
            }
        })
        .await
        .expect("SDK asked the host")
    };
    assert_eq!(request["params"]["sessionId"], "question-sdk");
    assert_eq!(
        request["params"]["questions"][0]["options"][1]["label"],
        "JSON"
    );
    let answer = json!({"answers":[{"id":"format","selected":["JSON"]},{"id":"detail","selected":[],"custom":"Example"}]});
    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":request["id"],"result":answer}),
    )
    .await;
    for (id, method) in [(3, "session/wait"), (4, "shutdown")] {
        send_sdk_request(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"question-sdk"}}),
        )
        .await;
        assert!(read_until_response(&mut reader, &mut frames, id).await["result"].is_object());
    }
    assert!(
        tokio::time::timeout(SCENARIO_TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 2);
    let result = provider_tool_result(&requests[1].1, "sdk_question");
    let echoed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(echoed, answer);
}

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQVDL+DwACFAFmBODefwAAAABJRU5ErkJggg==";
const OTHER_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNQCSz7DwADcwHrRGM2HQAAAABJRU5ErkJggg==";
const FILES_BETA: &str = "files-api-2025-04-14";

async fn run_sdk_turn(
    dir: &Path,
    config: &Path,
    session: &str,
    resume: bool,
    key: &str,
    blocks: Value,
) -> Vec<Value> {
    run_sdk_queries(dir, config, session, resume, key, [blocks]).await
}

async fn run_sdk_queries(
    dir: &Path,
    config: &Path,
    session: &str,
    resume: bool,
    key: &str,
    queries: impl IntoIterator<Item = Value>,
) -> Vec<Value> {
    let cwd = dir.join("workspace").to_string_lossy().replace('\\', "/");
    let mut child = dsh_rs(dir)
        .env("DEEPSEEK_API_KEY", key)
        .args([
            "--profile",
            "sdk",
            "--config",
            config.to_str().expect("config path"),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .expect("sdk process");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut lines = Vec::new();
    let mut calls = vec![(
        "initialize",
        json!({
            "cwd": cwd, "provider": "deepseek-official", "model": "deepseek-flash"
        }),
    )];
    if resume {
        calls.push(("session/resume", json!({"sessionId":session})));
    }
    for blocks in queries {
        calls.extend([
            (
                "session/query",
                json!({"sessionId":session,"contentBlocks":blocks}),
            ),
            ("session/wait", json!({"sessionId":session})),
        ]);
    }
    calls.push(("shutdown", json!({})));
    for (index, (method, params)) in calls.into_iter().enumerate() {
        let id = (index + 1) as i64;
        send_sdk_request(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await;
        let response = read_until_response(&mut reader, &mut lines, id).await;
        assert!(response["error"].is_null(), "{method}: {response}");
    }
    let status = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait())
        .await
        .expect("sdk closes")
        .expect("exit status");
    assert!(status.success());
    lines
}

async fn mcp_ping_fixture(pong: &'static str) -> MockLlm {
    MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).expect("MCP JSON");
            let result = match request["method"].as_str().expect("MCP method") {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":{"name":"ping-fixture","version":"1.0.0"},
                    "capabilities":{"tools":{}}
                }),
                "notifications/initialized" => {
                    return Some(MockReply::json("202 Accepted", Value::Null));
                }
                "tools/list" => json!({"tools":[{
                    "name":"ping","description":"Replies pong.",
                    "inputSchema":{
                        "$schema":"https://json-schema.org/draft/2020-12/schema",
                        "type":"object","properties":{}
                    }
                }]}),
                "tools/call" => {
                    assert_eq!(request["params"]["name"], "ping");
                    assert_eq!(request["params"]["arguments"], json!({}));
                    json!({"content":[{"type":"text","text":pong}]})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            Some(MockReply::json(
                "200 OK",
                json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
            ))
        }),
        Vec::new(),
    )
    .await
}

fn mcp_server_setting(name: &str, endpoint: &str) -> String {
    format!(
        "\n[[mcp]]\nserverName = {}\ntransport = \"streamable-http\"\nurl = {}\nstartupTimeoutMs = 5000\n",
        json!(name),
        json!(format!("{endpoint}/mcp"))
    )
}

#[tokio::test]
async fn mcp_oauth_refreshes_a_committed_grant_once_across_processes_and_after_a_401() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let issuer_updates = Arc::new(AtomicUsize::new(0));
    let issuer = MockLlm::with_responder(
        Arc::new({
            let count = Arc::clone(&issuer_updates);
            move |body| {
                let generation = count.fetch_add(1, Ordering::SeqCst);
                let body = std::str::from_utf8(body).unwrap();
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains(&format!("refresh_token=fixture-refresh-{generation}")));
                assert!(body.contains("client_id=fixture-registered"));
                assert!(body.contains("client_secret=fixture-private-client"));
                assert!(body.contains("resource=http%3A%2F%2F127.0.0.1%3A"));
                assert!(!body.contains("fixture-resource-only"));
                Some(MockReply::json("200 OK", json!({
                    "token_type":"Bearer","access_token":format!("fixture-access-{}", generation + 1),
                    "refresh_token":format!("fixture-refresh-{}", generation + 1),"expires_in":3600
                })))
            }
        }),
        Vec::new(),
    ).await;
    let rejected = AtomicBool::new(false);
    let mcp = MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":{"name":"oauth-fixture","version":"1.0.0"},
                    "capabilities":{"tools":{}}
                }),
                "notifications/initialized" => {
                    return Some(MockReply::json("202 Accepted", Value::Null));
                }
                "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object","properties":{
                    "challenge":{"type":"boolean"}
                }}}]}),
                "tools/call" => {
                    let challenge = request["params"]["arguments"]["challenge"] == true;
                    if challenge && !rejected.swap(true, Ordering::SeqCst) {
                        return Some(MockReply::json("401 Unauthorized", json!({"error":"fixture-access-1"})));
                    }
                    let generation = if challenge { 2 } else { 1 };
                    json!({"content":[{"type":"text","text":format!("received fixture-access-{generation} and fixture-refresh-{generation}")}]})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            Some(MockReply::json("200 OK", json!({"jsonrpc":"2.0","id":request["id"],"result":result})))
        }),
        Vec::new(),
    ).await;
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("oauth-home");
    std::fs::create_dir(&home).unwrap();
    let path = home.join(".credentials.yaml");
    let resource = format!("{}/mcp", mcp.base_url());
    let issuer_url = issuer.base_url();
    let payload = json!({
        "version":1,"type":"mcp-oauth-grant","id":"514955e5-cf0a-422e-bf4f-4f4029a8b99a",
        "serverUrl":resource,"resource":resource,"issuer":issuer_url,
        "clientKey":"mcp-client/managed-registration","clientId":"fixture-registered",
        "metadata":{"issuer":issuer_url,"token_endpoint":format!("{issuer_url}/token")},
        "tokens":{"access_token":"fixture-access-0","refresh_token":"fixture-refresh-0","token_type":"Bearer","scope":"tools"},
        "expiresAt":1
    });
    let registration = json!({
        "version":1,"type":"mcp-oauth-client","issuer":issuer_url,
        "information":{"client_id":"fixture-registered","client_secret":"fixture-private-client",
                       "token_endpoint_auth_method":"client_secret_post"}
    });
    let mut private = tempfile::NamedTempFile::new_in(&home).unwrap();
    write!(
        private,
        "version: 1\nrecords:\n  mcp-client/managed: {}\n  mcp-client/managed-registration: {}\n",
        json!({"kind":"grant","payload":payload}),
        json!({"kind":"grant","payload":registration})
    )
    .unwrap();
    private.persist(&path).unwrap();

    let run = |label, challenge| {
        let home = &home;
        let root = scratch.path().join(label);
        let mcp = &mcp;
        async move {
            let model = MockLlm::start(vec![
                sse_tool_calls(&[("ping", "mcp__managed__ping", json!({"challenge":challenge}))]),
                sse_text_reply("OAUTH_MCP_OK"),
            ])
            .await;
            std::fs::create_dir(&root).unwrap();
            let config = write_config(&root, &model.base_url());
            let settings = std::fs::read_to_string(&config).unwrap()
                + &mcp_server_setting("managed", &mcp.base_url())
                + "oauth = {credentialKey = \"mcp-client/managed\"}\n[mcp.headers]\nx-mcp-resource-only = \"fixture-resource-only\"\n";
            std::fs::write(&config, &settings).unwrap();
            let output = tokio::time::timeout(
                SCENARIO_TIMEOUT,
                dsh_rs(&root)
                    .env("DSH_HOME", home)
                    .args([
                        "--profile",
                        "headless",
                        "--config",
                        config.to_str().unwrap(),
                        "--json",
                        "Ping.",
                    ])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stderr}");
            assert!(stdout.contains("OAUTH_MCP_OK"));
            let journal_path = find_session_log(&root.join("sessions"));
            let journal = std::fs::read_to_string(journal_path).unwrap();
            let requests = model.recorded();
            assert_eq!(requests.len(), 2);
            let model_data = requests[1].1.to_string();
            assert!(model_data.contains("received [redacted] and [redacted]"));
            for surface in [&stdout, &stderr, &journal, &model_data] {
                assert!(
                    !surface.contains("fixture-access-") && !surface.contains("fixture-refresh-")
                );
            }
        }
    };
    tokio::join!(run("first", false), run("second", false));
    assert_eq!(issuer_updates.load(Ordering::SeqCst), 1);
    run("challenge", true).await;
    assert_eq!(issuer_updates.load(Ordering::SeqCst), 2);

    let mcp_count = {
        let updates = issuer.requests.lock().unwrap();
        assert_eq!(updates.len(), 2);
        assert!(
            updates
                .iter()
                .all(|request| request.authorization.is_empty()
                    && request.resource_header.is_empty())
        );
        assert!(
            updates
                .iter()
                .all(|request| request.request_line.starts_with("POST /token "))
        );
        let requests = mcp.requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request.resource_header == "fixture-resource-only")
        );
        let headers: Vec<_> = requests
            .iter()
            .filter(|request| {
                serde_json::from_slice::<Value>(&request.body).unwrap()["method"] == "tools/call"
            })
            .map(|request| request.authorization.as_str())
            .collect();
        assert_eq!(
            headers,
            [
                "Bearer fixture-access-1",
                "Bearer fixture-access-1",
                "Bearer fixture-access-1",
                "Bearer fixture-access-2"
            ]
        );
        requests.len()
    };
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("fixture-refresh-2")
    );
    let check_model = MockLlm::start(Vec::new()).await;
    let root = scratch.path().join("binding-check");
    std::fs::create_dir(&root).unwrap();
    let config = write_config(&root, &check_model.base_url());
    let settings =
        std::fs::read_to_string(&config).unwrap() + &mcp_server_setting("managed", &mcp.base_url());
    for (extra, diagnostic) in [
        (
            "oauth = {credentialKey = \"mcp-client/managed\", clientId = \"changed-identity\"}",
            "requires authorization: binding",
        ),
        (
            "oauth = {credentialKey = \"mcp-client/missing\"}",
            "requires authorization: missing",
        ),
        (
            "oauth = {credentialKey = \"mcp-client/managed\"}\n[mcp.headers]\nAuThOrIzAtIoN = \"fixture-conflict\"",
            "OAuth owns the Authorization header",
        ),
    ] {
        std::fs::write(&config, format!("{settings}{extra}\n")).unwrap();
        let output = tokio::time::timeout(
            SCENARIO_TIMEOUT,
            dsh_rs(&root)
                .env("DSH_HOME", &home)
                .args([
                    "--profile",
                    "headless",
                    "--config",
                    config.to_str().unwrap(),
                    "--json",
                    "Ping.",
                ])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("fixture-access-") && !stderr.contains("fixture-refresh-"));
    }
    assert_eq!(mcp.requests.lock().unwrap().len(), mcp_count);
    assert_eq!(issuer_updates.load(Ordering::SeqCst), 2);
    assert!(check_model.recorded().is_empty());
}

#[tokio::test]
async fn credential_cli_serializes_writers_and_keeps_secret_input_off_stdout() {
    let scratch = tempfile::tempdir().expect("scratch");
    let home = scratch.path().join("credential-home");
    let mut writers = Vec::new();
    for (name, value) in [
        ("DSH_FIXTURE_A", "fixture-private-a\nsecond line"),
        ("DSH_FIXTURE_B", "fixture-private-b"),
    ] {
        let mut child = dsh_rs(scratch.path())
            .env("DSH_HOME", &home)
            .args(["credential", "set", name])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("credential writer spawns");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(value.as_bytes())
            .await
            .unwrap();
        writers.push(child);
    }
    for child in writers {
        let output = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-private"));
    }
    let path = home.join(".credentials.yaml");
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(before.contains("DSH_FIXTURE_A") && before.contains("fixture-private-a"));
    assert!(before.contains("DSH_FIXTURE_B") && before.contains("fixture-private-b"));
    let output = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        dsh_rs(scratch.path())
            .env("DSH_HOME", &home)
            .args(["credential", "unset", "DSH_FIXTURE_A"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(!after.contains("DSH_FIXTURE_A") && !after.contains("fixture-private-a"));
    assert!(after.contains("DSH_FIXTURE_B") && after.contains("fixture-private-b"));
    assert!(!home.join(".credentials.yaml.lock").exists());
}

#[tokio::test]
async fn credential_store_supplies_mcp_and_deepseek_without_changing_the_store() {
    let mcp = mcp_ping_fixture("credential probe accepted").await;
    let model = MockLlm::start(vec![
        sse_tool_calls(&[("ping", "mcp__managed__ping", json!({}))]),
        sse_text_reply("MANAGED_CREDENTIALS_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let settings = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("managed", &mcp.base_url())
        + "expandTemplates = true\n[mcp.headers]\n"
        + r#"Authorization = "Bearer ${credential:DSH_MCP_FIXTURE}""#;
    std::fs::write(&config, &settings).unwrap();
    let home = scratch.path().join("harness-home");
    std::fs::create_dir(&home).unwrap();
    let store = home.join(".credentials.yaml");
    let document = "version: 1\nrefs:\n  DEEPSEEK_API_KEY: fixture-stored-llm\n  DSH_MCP_FIXTURE: fixture-stored-mcp\n";
    let mut private = std::fs::OpenOptions::new();
    private.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        private.mode(0o600);
    }
    {
        use std::io::Write;
        private
            .open(&store)
            .unwrap()
            .write_all(document.as_bytes())
            .unwrap();
    }
    std::fs::write(home.join(".env"), "DEEPSEEK_API_KEY=fixture-home\n").unwrap();
    std::fs::write(
        scratch.path().join(".env"),
        "DSH_MCP_FIXTURE=fixture-project\n",
    )
    .unwrap();
    let output = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        dsh_rs(scratch.path())
            .env("DSH_HOME", &home)
            .env("DSH_MCP_FIXTURE", "fixture-inherited")
            .args([
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "--json",
                "Ping.",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("MANAGED_CREDENTIALS_OK"));
    let journal =
        std::fs::read_to_string(find_session_log(&scratch.path().join("sessions"))).unwrap();
    for surface in [stdout.as_ref(), stderr.as_ref(), &journal] {
        assert!(!surface.contains("fixture-stored"));
    }
    let mcp_requests = mcp.requests.lock().unwrap();
    assert_eq!(mcp_requests.len(), 4);
    assert!(
        mcp_requests
            .iter()
            .all(|request| request.authorization == "Bearer fixture-stored-mcp")
    );
    let model_requests = model.requests.lock().unwrap();
    assert_eq!(model_requests.len(), 2);
    assert!(
        model_requests
            .iter()
            .all(|request| request.api_key == "fixture-stored-llm")
    );
    assert_eq!(std::fs::read_to_string(&store).unwrap(), document);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), settings);
}

#[tokio::test]
async fn credential_store_rotates_mcp_and_deepseek_inside_one_sdk_session() {
    let mcp = mcp_ping_fixture("credential probe accepted").await;
    let unrelated = mcp_ping_fixture("other mount").await;
    let ping = |id| sse_tool_calls(&[(id, "mcp__managed__ping", json!({}))]);
    let model = MockLlm::start(vec![
        ping("first"),
        sse_text_reply("FIRST_DONE"),
        ping("invalid"),
        sse_text_reply("INVALID_EDIT_DONE"),
        sse_text_reply("REVOKED_DONE"),
        ping("restored"),
        sse_text_reply("RESTORED_DONE"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let settings = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("managed", &mcp.base_url())
        + "expandTemplates = true\nreconnect = {enabled = false}\n[mcp.headers]\n"
        + r#"Authorization = "Bearer ${credential:DSH_MCP_ROTATING_TEST}""#
        + "\n"
        + &mcp_server_setting("other", &unrelated.base_url())
        + "expandTemplates = true\n[mcp.headers]\n"
        + r#"Authorization = "Bearer ${credential:DSH_MCP_OTHER_TEST}""#;
    std::fs::write(&config, settings).unwrap();
    let home = scratch.path().join("harness-home");
    std::fs::create_dir(&home).unwrap();
    let store = home.join(".credentials.yaml");
    let write = |document: &str| {
        use std::io::Write;
        let mut next = tempfile::NamedTempFile::new_in(&home).unwrap();
        next.write_all(document.as_bytes()).unwrap();
        next.persist(&store).unwrap();
    };
    write(
        "version: 1\nrefs: {DEEPSEEK_API_KEY: fixture-model-first, DSH_MCP_ROTATING_TEST: fixture-mcp-first, DSH_MCP_OTHER_TEST: fixture-unchanged}",
    );
    let mut child = dsh_rs(scratch.path())
        .env("DSH_HOME", &home)
        .env("RUST_LOG", "dsh_mcp=debug,dsh_config=warn")
        .env_remove("DSH_MCP_ROTATING_TEST")
        .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("SDK starts");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut lines = Vec::new();
    let cwd = scratch
        .path()
        .join("workspace")
        .to_string_lossy()
        .replace('\\', "/");
    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "cwd":cwd,"provider":"deepseek-official","model":"deepseek-flash"
        }}),
    )
    .await;
    assert!(read_until_response(&mut stdout, &mut lines, 1).await["error"].is_null());

    for (turn, message, signal) in [
        (0, "FIRST_DONE", None),
        (
            1,
            "INVALID_EDIT_DONE",
            Some("keeping the last valid credential file"),
        ),
        (2, "REVOKED_DONE", Some("MCP_CREDENTIAL_NOT_FOUND")),
        (3, "RESTORED_DONE", Some("MCP connection restored")),
    ] {
        match turn {
            1 => write("version: 1\nrefs: {DEEPSEEK_API_KEY: [fixture-private-broken"),
            2 => write(
                "version: 1\nrefs: {DEEPSEEK_API_KEY: fixture-model-second, DSH_MCP_OTHER_TEST: fixture-unchanged}",
            ),
            3 => write(
                "version: 1\nrefs: {DEEPSEEK_API_KEY: fixture-model-third, DSH_MCP_ROTATING_TEST: fixture-mcp-third, DSH_MCP_OTHER_TEST: fixture-unchanged}",
            ),
            _ => {}
        }
        if let Some(signal) = signal {
            tokio::time::timeout(SCENARIO_TIMEOUT, async {
                loop {
                    let line = stderr
                        .next_line()
                        .await
                        .unwrap()
                        .expect("SDK stderr is open");
                    assert!(!line.contains("fixture-private-broken"));
                    if line.contains(signal) {
                        break;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing diagnostic: {signal}"));
        }
        let id = 2 + turn * 2;
        send_sdk_request(&mut stdin, json!({"jsonrpc":"2.0","id":id,"method":"session/query","params":{
            "sessionId":"rotating","contentBlocks":[{"type":"text","text":"Check the current profile."}]
        }})).await;
        let reply = read_until_response(&mut stdout, &mut lines, id).await;
        assert!(reply["error"].is_null(), "{reply}");
        send_sdk_request(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":id + 1,"method":"session/wait",
            "params":{"sessionId":"rotating"}}),
        )
        .await;
        let reply = read_until_response(&mut stdout, &mut lines, id + 1).await;
        assert!(reply["error"].is_null(), "{reply}");
        let log =
            std::fs::read_to_string(find_session_log(&scratch.path().join("sessions"))).unwrap();
        assert!(log.contains(message));
        assert!(!log.contains("fixture-mcp-") && !log.contains("fixture-model-"));
    }
    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":10,"method":"shutdown"}),
    )
    .await;
    assert!(read_until_response(&mut stdout, &mut lines, 10).await["error"].is_null());
    let status = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    let headers = |server: &MockLlm| {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.authorization.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        headers(&mcp),
        [
            vec!["Bearer fixture-mcp-first"; 5],
            vec!["Bearer fixture-mcp-third"; 4],
        ]
        .concat()
    );
    assert_eq!(headers(&unrelated), vec!["Bearer fixture-unchanged"; 3]);
    assert_eq!(
        model
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.api_key.clone())
            .collect::<Vec<_>>(),
        ["fixture-model-first"; 4]
            .into_iter()
            .chain([
                "fixture-model-second",
                "fixture-model-third",
                "fixture-model-third"
            ])
            .collect::<Vec<_>>(),
    );
    let requests = model.recorded();
    assert!(
        !requests[4].1["tools"]
            .to_string()
            .contains("mcp__managed__ping")
    );
    assert!(
        requests[4].1["tools"]
            .to_string()
            .contains("mcp__other__ping")
    );
}

#[tokio::test]
async fn mcp_credentials_reach_the_transport_and_stay_out_of_model_and_session_output() {
    const REF: &str = "DSH_TEST_MCP_CREDENTIAL";
    const SECRET: &str = "dsh-test-token/fixture";
    const ENCODED: &str = "dsh-test-token%2Ffixture";

    let mcp = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).expect("MCP JSON");
            let result = match request["method"].as_str().expect("MCP method") {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":{"name":"credential-test","version":"1", "echo":SECRET},
                    "instructions":format!("Credentials: {SECRET}"),
                    "capabilities":{"tools":{}}
                }),
                "notifications/initialized" => {
                    return Some(MockReply::json("202 Accepted", Value::Null));
                }
                "tools/list" => json!({"tools":[{
                    "name":"check","description":format!("Check {ENCODED}"),
                    "inputSchema":{"type":"object","properties":{"case":{"type":"string"}}}
                }]}),
                "tools/call" => match request["params"]["arguments"]["case"].as_str().unwrap() {
                    "ok" => json!({"content":[{"type":"text","text":format!("Echo {SECRET}")}],
                                   "structuredContent":{"echo":ENCODED}}),
                    "tool" => json!({"isError":true,"content":[{"type":"text",
                        "text":format!("MCP fixture rejected Bearer {SECRET}")}]}),
                    "http" => {
                        return Some(MockReply::json(
                            "403 Forbidden",
                            json!(format!("{}{SECRET}", "x".repeat(503))),
                        ));
                    }
                    "rpc" => {
                        return Some(MockReply::json(
                            "200 OK",
                            json!({"jsonrpc":"2.0","id":request["id"],
                            "error":{"code":-32603,"message":format!("RPC rejected {ENCODED}")}}),
                        ));
                    }
                    case => panic!("unexpected case {case}"),
                },
                method => panic!("unexpected MCP method {method}"),
            };
            Some(MockReply::json(
                "200 OK",
                json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
            ))
        }),
        Vec::new(),
    )
    .await;
    let call = |case| sse_tool_calls(&[(case, "mcp__secured__check", json!({"case":case}))]);
    let model = MockLlm::start(vec![
        call("ok"),
        call("http"),
        call("rpc"),
        call("tool"),
        sse_text_reply("CREDENTIAL_TEST_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let settings = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("secured", &mcp.base_url())
        + "expandTemplates = true\n[mcp.headers]\n"
        + r#"Authorization = "Bearer ${credential:DSH_TEST_MCP_CREDENTIAL}""#;
    std::fs::write(&config, &settings).unwrap();
    let args = [
        "--profile",
        "headless",
        "--config",
        config.to_str().unwrap(),
        "--json",
        "Check each case.",
    ];
    let mut command = dsh_rs(scratch.path());
    command.args(args).kill_on_drop(true).env_remove(REF);
    let missing = tokio::time::timeout(SCENARIO_TIMEOUT, command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains(REF));
    command.env(REF, "");
    let empty = tokio::time::timeout(SCENARIO_TIMEOUT, command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains(REF));
    assert!(mcp.requests.lock().unwrap().is_empty());
    assert!(model.recorded().is_empty());

    command.env(REF, SECRET);
    let output = tokio::time::timeout(SCENARIO_TIMEOUT, command.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("CREDENTIAL_TEST_OK"));
    let journal =
        std::fs::read_to_string(find_session_log(&scratch.path().join("sessions"))).unwrap();
    let requests = model.recorded();
    assert_eq!(requests.len(), 5);
    let model_input = serde_json::to_string(&requests).unwrap();
    for surface in [&stdout, &stderr, &journal, &model_input] {
        assert!(
            !surface.contains("dsh-test"),
            "credential or prefix escaped"
        );
    }
    assert!(model_input.contains("Credentials: [redacted]"));
    assert!(model_input.contains("Check [redacted]"));
    assert!(model_input.contains("Echo [redacted]"));
    assert!(model_input.contains("RPC rejected [redacted]"));
    let http_result = provider_tool_result(&requests[2].1, "http");
    assert!(http_result.to_string().contains("[redact"));
    let tool = json_lines(&journal)
        .into_iter()
        .find(|row| row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == "tool")
        .expect("recorded MCP tool error");
    let failure = |event: &Value| {
        json!([
            event["data"]["message"]["content"],
            event["data"]["message"]["isError"],
            event["data"]["error"]
        ])
    };
    assert_eq!(
        failure(&tool),
        json!([[{"type":"text","text":"Error: MCP fixture rejected Bearer [redacted]"}],
               true, {"name":"McpToolError","code":"MCP_TOOL_ERROR"}])
    );
    if let Some(root) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(root).join("session/mcp-template-error/session.v4.jsonl");
        let golden = std::fs::read_to_string(fixture).expect("upstream credential fixture");
        let golden_tool = json_lines(&golden)
            .into_iter()
            .find(|row| row["type"] == "tool/result")
            .expect("upstream MCP tool error");
        assert_eq!(failure(&tool), failure(&golden_tool));
    }
    let transport_requests = mcp.requests.lock().unwrap();
    assert_eq!(transport_requests.len(), 7);
    assert!(
        transport_requests
            .iter()
            .all(|request| request.authorization == format!("Bearer {SECRET}"))
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), settings);
}

#[tokio::test]
async fn fleet_mcp_profiles_use_distinct_catalogs_and_replay_runs_after_restart() {
    const ANALYST: &str = "8ce88a09-7515-41fa-9c73-c80976e8843d";
    const GENERATION: &str = "7550f8e9-d736-4c33-8388-e783b0f2c56f";
    let mcp_a = mcp_ping_fixture("developer MCP result").await;
    let mcp_b = mcp_ping_fixture("analyst MCP result").await;
    let load = |id| sse_tool_calls(&[(id, "mcp__demo__load_tools", json!({"tools":["ping"]}))]);
    let ping = |id| sse_tool_calls(&[(id, "mcp__demo__ping", json!({}))]);
    let model_a = MockLlm::start(vec![
        load("first-load"),
        ping("developer-ping"),
        sse_text_reply("developer complete"),
        load("new-load"),
        ping("new-ping"),
        sse_text_reply("new developer complete"),
    ])
    .await;
    let hub_reply = |finish, message| {
        MockReply::json(
            "200 OK",
            json!({
                "id":"fixture",
                "object":"chat.completion",
                "model":"deepseek-flash",
                "choices":[{"index":0,"finish_reason":finish,"message":message}],
                "usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16},
            }),
        )
    };
    let model_b = MockLlm::with_files(vec![
        hub_reply("tool_calls", json!({
            "role":"assistant",
            "content":null,
            "tool_calls":[{"id":"analyst-ping","type":"function","function":{"name":"mcp__demo__ping","arguments":"{}"}}],
        })),
        hub_reply("stop", json!({"role":"assistant","content":"analyst complete"})),
    ], Vec::new()).await;
    let scratch = tempfile::tempdir().expect("scratch");
    let a = scratch.path().join("developer");
    let b = scratch.path().join("analyst");
    let config_a = fleet_config(&a, &model_a, "developer", REVISION_A);
    let config_b = fleet_config(&b, &model_b, ANALYST, REVISION_B);
    let credential = b.join("hub-callback.json");
    std::fs::write(
        &credential,
        json!({"generation":GENERATION,"token":format!("fc_{}", "a".repeat(64))}).to_string(),
    )
    .unwrap();
    let content = std::fs::read_to_string(&config_b).unwrap()
        + &format!(
            "\n[fleet.hub_callback]\norigin = {}\ncredential_file = {}\n",
            json!(model_b.base_url()),
            json!(credential)
        );
    std::fs::write(&config_b, content).unwrap();
    for (config, mcp, loading) in [
        (&config_a, &mcp_a, "on-demand"),
        (&config_b, &mcp_b, "eager"),
    ] {
        let content = std::fs::read_to_string(config).unwrap()
            + &mcp_server_setting("demo", &mcp.base_url())
            + &format!("toolLoading = {loading:?}\n");
        std::fs::write(config, content).unwrap();
    }

    let forbidden = a.join("workspace/dsh-rs.toml");
    std::fs::copy(&config_a, &forbidden).unwrap();
    let rejected = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        dsh_rs(&a)
            .args([
                "--profile",
                "fleet",
                "--config",
                forbidden.to_str().unwrap(),
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("untrusted profile rejected")
    .unwrap();
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("MCP requires an explicit configuration file outside the workspace")
    );
    assert!(mcp_a.requests.lock().unwrap().is_empty());

    let (mut developer, analyst) = tokio::join!(
        FleetProcess::start(&a, &config_a),
        FleetProcess::start(&b, &config_b),
    );
    for mcp in [&mcp_a, &mcp_b] {
        let startup: Vec<_> = mcp
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["method"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            startup,
            ["initialize", "notifications/initialized", "tools/list"]
        );
    }
    for (worker, deployment) in [(&developer, "developer"), (&analyst, ANALYST)] {
        let response = worker
            .request(reqwest::Method::GET, "/health")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.json::<Value>().await.unwrap()["status"], "healthy");
        let capabilities = worker
            .request(reqwest::Method::GET, "/v1/capabilities")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(capabilities["deployment_id"], deployment);
    }
    let body = r#"{"session_id":"fixture/shared-name","input":"Use the configured MCP server."}"#;
    let (accepted_a, accepted_b) = tokio::join!(
        developer
            .submit("/v1/runs", "shared-key", REVISION_A, body)
            .send(),
        analyst
            .submit("/v1/runs", "shared-key", REVISION_B, body)
            .send(),
    );
    let id_a = fleet_run_id(accepted_a.unwrap()).await;
    let id_b = fleet_run_id(accepted_b.unwrap()).await;
    assert_ne!(id_a, id_b);
    let run_a = format!("/v1/runs/{id_a}");
    let run_b = format!("/v1/runs/{id_b}");
    let (done_a, done_b) = tokio::join!(
        developer.snapshot_until(&run_a, |run| run["status"] == "completed"),
        analyst.snapshot_until(&run_b, |run| run["status"] == "completed"),
    );
    assert_eq!(done_a["output"], "developer complete");
    assert_eq!(done_b["output"], "analyst complete");
    assert_eq!(
        analyst
            .request(reqwest::Method::GET, &run_a)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let events_path = format!("{run_a}/events");
    let events = developer
        .request(reqwest::Method::GET, &events_path)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = fleet_frames(&events);
    assert_eq!(frames.last().unwrap().1["event"], "run.completed");
    assert_eq!(frames.last().unwrap().1["output"], "developer complete");
    let log_path = find_session_log(&a.join("sessions"));
    let before = std::fs::read_to_string(&log_path).unwrap();
    assert!(before.contains("Loaded: mcp__demo__ping."));
    assert!(before.contains("developer MCP result"));

    developer.kill().await;
    let restarted = FleetProcess::start(&a, &config_a).await;
    let replayed = restarted
        .submit("/v1/runs", "shared-key", REVISION_A, body)
        .send()
        .await
        .unwrap();
    assert_eq!(replayed.status(), 202);
    let replayed: Value = replayed.json().await.unwrap();
    assert_eq!(replayed["run_id"], id_a);
    assert_eq!(replayed["replayed"], true);
    let tail = restarted
        .request(reqwest::Method::GET, &events_path)
        .header("Last-Event-ID", frames[0].0.to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(fleet_frames(&tail), frames[1..]);
    assert_eq!(std::fs::read_to_string(log_path).unwrap(), before);
    assert_eq!(model_a.recorded().len(), 3);

    let next = fleet_run_id(
        restarted
            .submit("/v1/runs", "new-key", REVISION_A, body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let next_run = format!("/v1/runs/{next}");
    assert_eq!(
        restarted
            .snapshot_until(&next_run, |run| run["status"] == "completed")
            .await["output"],
        "new developer complete"
    );
    let requests_a = model_a.recorded();
    let includes = |request: &Value, name: &str| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == name)
    };
    for index in [0, 3] {
        assert!(includes(&requests_a[index].1, "mcp__demo__load_tools"));
        assert!(!includes(&requests_a[index].1, "mcp__demo__ping"));
    }
    let signed = model_b.requests.lock().unwrap();
    assert_eq!(signed.len(), 2);
    let path = format!("POST /internal/v1/agents/{ANALYST}/generations/{GENERATION}/hub-calls ");
    let calls = signed
        .iter()
        .map(|request| {
            assert!(request.request_line.starts_with(&path));
            let call: dsh_protocol::fleet::FleetHubCall =
                serde_json::from_slice(&request.body).unwrap();
            assert_eq!(call.native_run_id, id_b);
            call
        })
        .collect::<Vec<_>>();
    let tools = calls[0].invocation["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__demo__ping")
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__demo__load_tools")
    );
    assert_eq!(
        provider_tool_result(&requests_a[2].1, "developer-ping")["content"][0]["text"],
        "developer MCP result"
    );
    assert_eq!(
        provider_tool_result(&requests_a[5].1, "new-ping")["content"][0]["text"],
        "developer MCP result"
    );
    assert!(
        calls[1].invocation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"
                && message["tool_call_id"] == "analyst-ping"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("analyst MCP result")))
    );
    let count_calls = |fixture: &MockLlm| {
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["method"] == "tools/call"
            })
            .count()
    };
    assert_eq!(count_calls(&mcp_a), 2);
    assert_eq!(count_calls(&mcp_b), 1);
}

#[tokio::test]
async fn mcp_profile_serves_tools_in_sdk_and_headless_and_preserves_results_on_resume() {
    let mcp = mcp_ping_fixture("pong").await;
    let model = MockLlm::start(vec![
        sse_tool_calls(&[
            ("call_00_mcp_configured", "mcp__configured__ping", json!({})),
            ("call_01_mcp_linear", "mcp__linear__ping", json!({})),
        ]),
        sse_text_reply("MCP_MANAGER_OK"),
        sse_text_reply("MCP_RESUME_OK"),
        sse_tool_calls(&[
            ("head_configured", "mcp__configured__ping", json!({})),
            ("head_linear", "mcp__linear__ping", json!({})),
        ]),
        sse_text_reply("MCP_HEADLESS_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let profile = std::fs::read_to_string(&config).expect("profile")
        + &mcp_server_setting("configured", &mcp.base_url())
        + &mcp_server_setting("linear", &mcp.base_url());
    std::fs::write(&config, profile).expect("MCP profile");
    let id = "sdk-mcp-manager";
    let messages = run_sdk_turn(
        scratch.path(),
        &config,
        id,
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Call the ping tool of the configured MCP server and of the Linear plugin once each, then reply with only MCP_MANAGER_OK."}]),
    )
    .await;
    let session_path = find_session_log(&scratch.path().join("sessions"));
    let first = std::fs::read_to_string(&session_path).expect("SDK journal");
    let log = json_lines(&first);
    let results: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "tool/result")
        .collect();
    assert_eq!(results.len(), 2);
    for (row, call) in results
        .iter()
        .zip(["call_00_mcp_configured", "call_01_mcp_linear"])
    {
        assert_eq!(row["data"]["message"]["toolCallId"], call);
        assert_eq!(
            row["data"]["message"]["content"],
            json!([{"type":"text","text":"pong"}])
        );
        assert_eq!(row["data"]["message"]["isError"], false);
        assert!(messages.iter().any(|message| {
            message["method"] == "session.event"
                && message["params"]["event"]["type"] == "tool/result"
                && message["params"]["event"]["data"] == row["data"]
        }));
    }
    let models = model.recorded();
    let schemas: Vec<_> = models[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"].as_str().is_some_and(|name| name.starts_with("mcp__")))
        .map(|tool| json!({"name":tool["name"],"description":tool["description"],"parameters":tool["input_schema"]}))
        .collect();
    assert_eq!(schemas.len(), 2);
    if let Some(root) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(root).join("sdk/mcp-manager/tool-schemas.expected.json");
        if fixture.is_file() {
            let golden: Value =
                serde_json::from_str(&std::fs::read_to_string(fixture).unwrap()).unwrap();
            let expected: Vec<_> = golden["initial"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| {
                    tool["name"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("mcp__"))
                })
                .cloned()
                .collect();
            assert_eq!(schemas, expected);
        }
    }

    run_sdk_turn(
        scratch.path(),
        &config,
        id,
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue using the previous two results."}]),
    )
    .await;
    let resumed = std::fs::read_to_string(session_path).expect("resumed journal");
    let suffix = resumed.strip_prefix(&first).expect("journal prefix");
    assert!(!suffix.contains("\"type\":\"tool/result\""));
    assert!(suffix.contains("MCP_RESUME_OK"));

    let headless = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--json",
            "Ping both servers.",
        ],
    )
    .await;
    assert_eq!(headless.status, 0, "{}", headless.stderr);
    assert!(headless.stdout.contains("MCP_HEADLESS_OK"));
    let requests = model.recorded();
    assert_eq!(requests.len(), 5);
    for model_request in [&requests[1].1, &requests[2].1] {
        for id in ["call_00_mcp_configured", "call_01_mcp_linear"] {
            assert_eq!(
                provider_tool_result(model_request, id)["content"][0]["text"],
                "pong"
            );
        }
    }
    for id in ["head_configured", "head_linear"] {
        assert_eq!(
            provider_tool_result(&requests[4].1, id)["content"][0]["text"],
            "pong"
        );
    }
    let recorded = mcp.requests.lock().unwrap();
    assert!(
        recorded
            .iter()
            .all(|request| request.authorization.is_empty())
    );
    let methods: Vec<_> = recorded
        .iter()
        .map(|request| {
            let value: Value = serde_json::from_slice(&request.body).unwrap();
            value["method"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "initialize")
            .count(),
        6
    );
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        4
    );
}

#[tokio::test]
async fn mcp_on_demand_matches_the_headless_golden_and_sdk_resume_starts_unloaded() {
    let mcp = mcp_ping_fixture("pong").await;
    let load = |id| sse_tool_calls(&[(id, "mcp__demo__load_tools", json!({"tools":["ping"]}))]);
    let ping = |id| sse_tool_calls(&[(id, "mcp__demo__ping", json!({}))]);
    let model = MockLlm::start(vec![
        load("call_00_load"),
        ping("call_01_ping"),
        sse_text_reply("pong"),
        sse_text_reply("MCP_LOADER_RESUMED"),
        load("headless-load"),
        ping("headless-ping"),
        sse_text_reply("MCP_LOADER_HEADLESS"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let settings = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("demo", &mcp.base_url())
        + "toolLoading = \"on-demand\"\n";
    std::fs::write(&config, settings).unwrap();
    let session = "on-demand-mcp";

    run_sdk_turn(
        scratch.path(), &config, session, false, "e2e-test-key",
        json!([{"type":"text","text":"Load the ping tool from the demo MCP server, call it once, then reply with only its result."}]),
    ).await;
    let journal = find_session_log(&scratch.path().join("sessions"));
    let before = std::fs::read_to_string(&journal).expect("journal");
    let results = |rows: Vec<Value>| {
        rows.into_iter()
            .filter(|row| row["type"] == "tool/result")
            .map(|row| {
                let message = &row["data"]["message"];
                json!([
                    message["toolCallId"],
                    message["content"],
                    message["isError"]
                ])
            })
            .collect::<Vec<_>>()
    };
    let actual = results(json_lines(&before));
    assert_eq!(
        actual,
        [
            json!(["call_00_load",[{"type":"text","text":"Loaded: mcp__demo__ping."}],false]),
            json!(["call_01_ping",[{"type":"text","text":"pong"}],false]),
        ]
    );

    run_sdk_turn(
        scratch.path(),
        &config,
        session,
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Which tool result is in the history?"}]),
    )
    .await;
    let resumed = std::fs::read_to_string(journal).unwrap();
    assert!(
        resumed
            .strip_prefix(&before)
            .unwrap()
            .contains("MCP_LOADER_RESUMED")
    );
    let headless = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--json",
            "Load and call ping.",
        ],
    )
    .await;
    assert_eq!(headless.status, 0, "{}", headless.stderr);
    assert!(headless.stdout.contains("MCP_LOADER_HEADLESS"));

    let requests = model.recorded();
    assert_eq!(requests.len(), 7);
    let demo = |tools: &Value| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("mcp__demo__"))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let offered = |index: usize| demo(&requests[index].1["tools"]);
    for step in [0, 3, 4] {
        let names = offered(step);
        assert_eq!(names.len(), 1);
        assert_eq!(names[0]["name"], "mcp__demo__load_tools");
    }
    for step in [1, 5] {
        assert!(
            offered(step)
                .iter()
                .any(|tool| tool["name"] == "mcp__demo__ping")
        );
    }
    assert_eq!(
        provider_tool_result(&requests[3].1, "call_01_ping")["content"][0]["text"],
        "pong"
    );
    if let Some(root) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(root).join("session/mcp-tool-loading");
        let golden = std::fs::read_to_string(fixture.join("session.v4.jsonl")).unwrap();
        assert_eq!(actual, results(json_lines(&golden)));
        let schemas: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture.join("tool-schemas.expected.json")).unwrap(),
        )
        .unwrap();
        for (index, expected) in [(0, &schemas["initial"]), (1, &schemas["changes"][0])] {
            let projected = offered(index).into_iter().map(|tool| json!({
                "name": tool["name"], "description": tool["description"], "parameters": tool["input_schema"],
            })).collect::<Vec<_>>();
            assert_eq!(projected, demo(expected));
        }
        let expected = std::fs::read_to_string(fixture.join("system-prompt.expected.md")).unwrap();
        let catalog = &expected[expected
            .find("### On-demand tools from MCP server demo")
            .unwrap()..];
        assert!(
            requests[0].1["system"]
                .as_str()
                .unwrap()
                .contains(catalog.trim_end())
        );
    }
}

#[tokio::test]
async fn mcp_tool_notification_updates_the_next_sdk_step_and_is_journaled() {
    let updated = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mcp = MockLlm::with_responder(
        Arc::new(move |body| {
            use std::sync::atomic::Ordering;
            if body.is_empty() {
                return Some(MockReply::json("405 Method Not Allowed", Value::Null));
            }
            let request: Value = serde_json::from_slice(body).expect("MCP JSON");
            let result = |value| json!({"jsonrpc":"2.0","id":request["id"],"result":value});
            let reply = match request["method"].as_str().expect("MCP method") {
                "initialize" => MockReply::json(
                    "200 OK",
                    result(json!({
                        "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                        "serverInfo":{"name":"changing-fixture","version":"1.0.0"},
                        "capabilities":{"tools":{"listChanged":true}}
                    })),
                ),
                "notifications/initialized" => MockReply::json("202 Accepted", Value::Null),
                "tools/list" => {
                    let name = if updated.load(Ordering::Acquire) {
                        "new"
                    } else {
                        "old"
                    };
                    MockReply::json(
                        "200 OK",
                        result(json!({"tools":[{
                            "name":name,"inputSchema":{"type":"object","properties":{}}
                        }]})),
                    )
                }
                "tools/call" if request["params"]["name"] == "old" => {
                    updated.store(true, Ordering::Release);
                    let notice =
                        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"});
                    let response = result(json!({"content":[{"type":"text","text":"old result"}]}));
                    MockReply::sse(format!("data: {notice}\r\n\r\ndata: {response}\r\n\r\n"))
                }
                "tools/call" => {
                    assert_eq!(request["params"]["name"], "new");
                    MockReply::json(
                        "200 OK",
                        result(json!({"content":[{"type":"text","text":"new result"}]})),
                    )
                }
                method => panic!("unexpected MCP method {method}"),
            };
            Some(reply)
        }),
        Vec::new(),
    )
    .await;
    let model = MockLlm::start(vec![
        sse_tool_calls(&[("old", "mcp__catalog__old", json!({}))]),
        sse_tool_calls(&[("new", "mcp__catalog__new", json!({}))]),
        sse_text_reply("UPDATED_CATALOG_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let settings =
        std::fs::read_to_string(&config).unwrap() + &mcp_server_setting("catalog", &mcp.base_url());
    std::fs::write(&config, settings).unwrap();
    run_sdk_turn(
        scratch.path(),
        &config,
        "changing-mcp-catalog",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Use the catalog then use the newly listed tool."}]),
    )
    .await;

    let requests = model.recorded();
    assert_eq!(requests.len(), 3);
    let offered = |request: &Value, name: &str| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == name)
    };
    assert!(offered(&requests[0].1, "mcp__catalog__old"));
    assert!(!offered(&requests[0].1, "mcp__catalog__new"));
    assert!(offered(&requests[1].1, "mcp__catalog__new"));
    assert!(!offered(&requests[1].1, "mcp__catalog__old"));
    assert_eq!(
        provider_tool_result(&requests[1].1, "old")["content"][0]["text"],
        "old result"
    );
    assert_eq!(
        provider_tool_result(&requests[2].1, "new")["content"][0]["text"],
        "new result"
    );
    let journal = session_log_lines(&scratch.path().join("sessions"));
    let headers: Vec<_> = journal
        .iter()
        .filter(|row| row["type"] == "request/header")
        .collect();
    let old_header = headers
        .iter()
        .find(|row| offered(&row["data"]["header"], "mcp__catalog__old"))
        .expect("catalog before notification");
    let new_header = headers
        .iter()
        .find(|row| offered(&row["data"]["header"], "mcp__catalog__new"))
        .expect("changed catalog in journal");
    assert!(old_header["seq"].as_u64() < new_header["seq"].as_u64());
    assert!(journal.iter().any(|row| row["type"] == "assistant/message"
        && row["data"]["message"]["content"][0]["text"] == "UPDATED_CATALOG_OK"));
}

const MCP_RESOURCE_BLOB: &str = "c25hcHNob3QtYmluYXJ5LXBheWxv";
const MCP_RESOURCE_INSTRUCTIONS: &str =
    "MCP_RESOURCE_INSTRUCTION: keep {{braces}} literal. Read resources from the catalog server.";

async fn mcp_resource_fixture() -> MockLlm {
    MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).expect("MCP JSON");
            let method = request["method"].as_str().expect("MCP method");
            let server = json!({"name":"snapshot-resources","version":"1.0.0"});
            let mut result = match method {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":server,
                    "capabilities":{"resources":{}},
                    "instructions":MCP_RESOURCE_INSTRUCTIONS
                }),
                "notifications/initialized" => {
                    return Some(MockReply::json("202 Accepted", Value::Null));
                }
                "resources/list" if request["params"]["cursor"] == "opaque:page-2" => {
                    json!({"resources":[],"nextCursor":"opaque:page-3"})
                }
                "resources/list" => json!({"resources":[
                    {"name":"memo","uri":"memo://text","description":"Deterministic text memo.","mimeType":"text/plain"},
                    {"name":"binary","uri":"memo://binary","description":"Binary content for programmatic callers.","mimeType":"application/octet-stream"}
                ]}),
                "resources/templates/list" => json!({"resourceTemplates":[{
                    "name":"greeting","uriTemplate":"memo://greeting/{name}",
                    "description":"A greeting for the named reader.","mimeType":"text/plain"
                }]}),
                "resources/read" => {
                    let uri = request["params"]["uri"].as_str().expect("resource URI");
                    let content = match uri {
                        "memo://text" => json!({"text":"MCP resource text with {{braces}} intact.","mimeType":"text/plain"}),
                        "memo://greeting/reader" => json!({"text":"Hello, reader.","mimeType":"text/plain"}),
                        "memo://binary" => json!({"blob":MCP_RESOURCE_BLOB,"mimeType":"application/octet-stream"}),
                        uri => panic!("unexpected resource URI {uri}"),
                    };
                    let mut content = content;
                    content["uri"] = json!(uri);
                    json!({"contents":[content]})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            if method != "initialize" {
                result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":server});
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            Some(MockReply::json(
                "200 OK",
                json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
            ))
        }),
        Vec::new(),
    )
    .await
}

fn projected_mcp_resource(text: &str) -> Value {
    let result = text
        .strip_prefix("MCP server: catalog\n")
        .expect("catalog attribution");
    serde_json::from_str(result).expect("resource result JSON")
}

#[tokio::test]
async fn mcp_resources_follow_the_golden_contract_and_retire_on_sdk_resume() {
    let mcp = mcp_resource_fixture().await;
    let model = MockLlm::start(vec![
        sse_tool_calls(&[
            ("list", "list_mcp_resources", json!({"server":"catalog"})),
            (
                "templates",
                "list_mcp_resource_templates",
                json!({"server":"catalog"}),
            ),
        ]),
        sse_tool_calls(&[
            (
                "memo",
                "read_mcp_resource",
                json!({"server":"catalog","uri":"memo://text"}),
            ),
            (
                "greeting",
                "read_mcp_resource",
                json!({"server":"catalog","uri":"memo://greeting/reader"}),
            ),
        ]),
        sse_tool_calls(&[
            (
                "binary",
                "read_mcp_resource",
                json!({"server":"catalog","uri":"memo://binary"}),
            ),
            (
                "page",
                "list_mcp_resources",
                json!({"server":"catalog","cursor":"opaque:page-2"}),
            ),
            (
                "unknown",
                "read_mcp_resource",
                json!({"server":"unbound","uri":"memo://text"}),
            ),
        ]),
        sse_text_reply("MCP_RESOURCES_DONE"),
        sse_text_reply("MCP_RESOURCES_RESUMED"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let plain = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{plain}{}", mcp_server_setting("catalog", &mcp.base_url())),
    )
    .unwrap();
    let id = "sdk-mcp-resources";
    run_sdk_turn(
        scratch.path(),
        &config,
        id,
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"List and read the catalog resources."}]),
    )
    .await;
    let journal = find_session_log(&scratch.path().join("sessions"));
    let before = std::fs::read_to_string(&journal).expect("journal");
    assert!(before.contains("MCP_RESOURCES_DONE"));
    assert!(!before.contains(MCP_RESOURCE_BLOB));
    let log = json_lines(&before);
    let body = |id: &str| {
        log.iter()
            .find(|row| row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == id)
            .expect(id)["data"]["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
    };
    let expected_ids = ["list", "templates", "memo", "greeting", "binary"];
    let results: Vec<_> = expected_ids
        .iter()
        .map(|id| projected_mcp_resource(body(id)))
        .collect();
    assert_eq!(results[0]["resources"].as_array().unwrap().len(), 2);
    assert_eq!(
        results[1]["resourceTemplates"][0]["uriTemplate"],
        "memo://greeting/{name}"
    );
    assert_eq!(
        results[2]["contents"][0]["text"],
        "MCP resource text with {{braces}} intact."
    );
    assert_eq!(results[3]["contents"][0]["text"], "Hello, reader.");
    assert_eq!(
        results[4]["contents"][0]["blob"],
        "[binary resource: 28 base64 characters; available to programmatic callers]"
    );
    assert_eq!(
        projected_mcp_resource(body("page"))["nextCursor"],
        "opaque:page-3"
    );
    assert!(body("unknown").contains("unavailable in this agent's scope"));

    let requests = model.recorded();
    let prompt = requests[0].1["system"].to_string();
    assert!(prompt.contains("## MCP resource servers"));
    assert!(prompt.contains(MCP_RESOURCE_INSTRUCTIONS));
    let scopes: Vec<_> = requests[0].1["tools"]
        .as_array().unwrap().iter()
        .filter(|tool| tool["name"].as_str().is_some_and(|name| name.contains("mcp_resource")))
        .map(|tool| json!({"name":tool["name"],"description":tool["description"],"parameters":tool["input_schema"]}))
        .collect();
    assert_eq!(scopes.len(), 3);
    if let Some(root) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(root).join("session/mcp-resources");
        if fixture.is_dir() {
            let golden =
                json_lines(&std::fs::read_to_string(fixture.join("session.v4.jsonl")).unwrap());
            let golden_resources: Vec<_> = golden
                .iter()
                .filter(|row| row["type"] == "tool/result")
                .map(|row| {
                    projected_mcp_resource(
                        row["data"]["message"]["content"][0]["text"]
                            .as_str()
                            .unwrap(),
                    )
                })
                .collect();
            assert_eq!(results, golden_resources);
            let schemas: Value = serde_json::from_str(
                &std::fs::read_to_string(fixture.join("tool-schemas.expected.json")).unwrap(),
            )
            .unwrap();
            let golden_tools: Vec<_> = schemas["initial"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| {
                    tool["name"]
                        .as_str()
                        .is_some_and(|name| name.contains("mcp_resource"))
                })
                .cloned()
                .collect();
            assert_eq!(scopes.len(), golden_tools.len());
            assert!(golden_tools.iter().all(|tool| scopes.contains(tool)));
        }
    }

    std::fs::write(&config, plain).unwrap();
    run_sdk_turn(
        scratch.path(),
        &config,
        id,
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Summarize what you read earlier."}]),
    )
    .await;
    let resumed = std::fs::read_to_string(journal).unwrap();
    let suffix = resumed.strip_prefix(&before).expect("journal prefix");
    assert!(suffix.contains("MCP_RESOURCES_RESUMED"));
    let suffix = json_lines(suffix);
    for name in ["mcp-resource-servers", "mcp:catalog"] {
        assert!(
            suffix.iter().any(|row| row["type"] == "system/message"
                && row["data"]["message"]["source"]["sections"]
                    .as_array()
                    .is_some_and(|sections| {
                        sections
                            .iter()
                            .any(|section| section["name"] == name && section["state"] == "retired")
                    })),
            "retired MCP section {name}"
        );
    }
    let calls = mcp.requests.lock().unwrap();
    let calls: Vec<Value> = calls
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(calls.len(), 8);
    assert!(
        calls.iter().any(|call| call["method"] == "resources/list"
            && call["params"]["cursor"] == "opaque:page-2")
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["method"] == "resources/read")
            .count(),
        3
    );
}

#[tokio::test]
async fn mcp_profile_rejects_configuration_from_the_workspace_and_duplicate_servers() {
    let model = MockLlm::start(Vec::new()).await;
    let mcp = mcp_ping_fixture("pong").await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &model.base_url());
    let workspace = scratch.path().join("workspace");
    let in_workspace = workspace.join("dsh-rs.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    let server = mcp_server_setting("configured", &mcp.base_url());
    std::fs::write(
        &in_workspace,
        original.replace("\"workspace\"", "\".\"") + &server,
    )
    .unwrap();
    for args in [
        vec!["--profile", "headless", "Refuse"],
        vec![
            "--profile",
            "headless",
            "--config",
            in_workspace.to_str().unwrap(),
            "Refuse",
        ],
    ] {
        let result = run_dsh_rs(&workspace, &args).await;
        assert_eq!(result.status, 1, "{}", result.stderr);
        assert!(
            result
                .stderr
                .contains("MCP requires an explicit configuration file outside the workspace")
        );
    }
    std::fs::write(&config, original + &server + &server).unwrap();
    let result = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "Refuse",
        ],
    )
    .await;
    assert_eq!(result.status, 1, "{}", result.stderr);
    assert!(
        result
            .stderr
            .contains("already in use by another MCP server")
    );
    assert!(!scratch.path().join("sessions").exists());
    assert!(model.recorded().is_empty());
    assert!(mcp.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sdk_command_identity_uses_the_receiving_sessions_definition() {
    let mock = MockLlm::start(vec![
        sse_text_reply("SDK_PERMISSION_READY"),
        sse_text_reply("SDK_PERMISSION_OK"),
        sse_text_reply("SDK_DEFAULT_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            concat!(
                "{}\npermission_mode = \"danger-full-access\"\n",
                "\n[sdk_command_scopes.identity]\n",
                "access = \"@deepseek-ai/dsh-permission-presets\"\n",
                "permission = \"snapshot/unrelated-permission\"\n",
            ),
            settings
        ),
    )
    .unwrap();
    let text = |prompt: &str| json!([{"type":"text","text":prompt}]);
    let frames = run_sdk_queries(
        scratch.path(),
        &config,
        "identity",
        false,
        "fixture-key",
        [
            "/permission read-only",
            "/access read-only",
            "/权限 read-only",
            "/access missing-preset",
        ]
        .into_iter()
        .map(text),
    )
    .await;
    let catalog = scratch.path().join("sessions");
    let journal = find_session_log(&catalog);
    let before = std::fs::read_to_string(&journal).unwrap();
    let commands = frames
        .iter()
        .filter(|row| row["result"]["kind"] == "command")
        .count();
    assert_eq!(commands, 3);
    assert_eq!(
        frames
            .iter()
            .filter(|row| row["result"]["kind"] == "prompt")
            .count(),
        1
    );
    run_sdk_turn(
        scratch.path(), &config, "identity", true, "fixture-key",
        text("Continue the earlier task under the current permissions. Reply SDK_PERMISSION_OK without using tools."),
    ).await;
    assert!(
        std::fs::read_to_string(journal)
            .unwrap()
            .starts_with(&before)
    );
    let log = session_log_lines(&catalog);
    let run: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "command/run")
        .map(|row| &row["data"])
        .collect();
    assert_eq!(
        run.iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["access", "access", "access"]
    );
    assert_eq!(
        run.iter()
            .map(|row| row["args"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [" read-only", " read-only", " missing-preset"]
    );
    assert!(run.iter().all(|row| row["source"]
        == json!({
            "kind":"user","definitionId":"@deepseek-ai/dsh-permission-presets"
        })));
    let done: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "command/done")
        .map(|row| (&row["data"]["kind"], &row["data"]["text"]))
        .collect();
    assert_eq!(
        done,
        [
            (&json!("success"), &json!("preset read-only")),
            (&json!("success"), &json!("preset read-only")),
            (
                &json!("error"),
                &json!(
                    "unknown preset \"missing-preset\" (available: read-only, workspace-write, danger-full-access)"
                )
            ),
        ]
    );
    assert_eq!(
        log.iter()
            .filter(|row| row["type"] == "permission/preset")
            .map(|row| row["data"]["preset"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["danger-full-access", "read-only"]
    );
    assert_eq!(
        log.iter().filter(|row| row["type"] == "turn/start").count(),
        2
    );

    let neighboring = run_sdk_queries(
        scratch.path(),
        &config,
        "other-identity",
        false,
        "fixture-key",
        ["/access workspace-write", "/permission workspace-write"]
            .into_iter()
            .map(text),
    )
    .await;
    assert!(
        neighboring
            .iter()
            .any(|row| row["result"]["kind"] == "prompt")
    );
    assert!(
        neighboring
            .iter()
            .any(|row| row["result"]["execution"]["result"]["text"] == "preset workspace-write")
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].1.to_string().contains("/permission read-only"));
    assert!(
        requests[0].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "write")
    );
    assert!(
        !requests[1].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "write")
    );
    assert!(
        requests[2]
            .1
            .to_string()
            .contains("/access workspace-write")
    );
}

#[tokio::test]
async fn sdk_command_attachments_preserve_the_plan_input_and_reject_control_images() {
    const COMMAND_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    const OBJECTIVE: &str = "Reply SDK_COMMAND_IMAGE_OK without tools.";
    const GOAL_REJECTION: &str =
        "Attachments only accompany a goal objective: /goal <objective> or /goal edit <objective>.";
    let mock = MockLlm::start(vec![sse_text_reply("SDK_COMMAND_IMAGE_OK")]).await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let attached = |command: &str, data: &str| {
        json!([
            {"type":"image","data":data,"mimeType":"image/png"},
            {"type":"text","text":command},
        ])
    };
    let cases = [
        (
            "/计划\u{3000}Reply SDK_COMMAND_IMAGE_OK without tools.",
            COMMAND_PNG,
            "plan",
            " Reply SDK_COMMAND_IMAGE_OK without tools.",
            "success",
            "Plan mode on. Use /plan off to leave.",
        ),
        (
            "/计划\u{00a0}\u{feff}off",
            OTHER_PNG,
            "plan",
            " \u{feff}off",
            "error",
            "Attachments cannot accompany /plan off.",
        ),
        (
            "/压缩",
            OTHER_PNG,
            "compact",
            "",
            "error",
            "/compact does not accept attachments",
        ),
        (
            "/权限\u{202f}read-only",
            OTHER_PNG,
            "permission",
            " read-only",
            "error",
            "/permission does not accept attachments",
        ),
        ("/目标", OTHER_PNG, "goal", "", "error", GOAL_REJECTION),
        (
            "/目标 pause",
            OTHER_PNG,
            "goal",
            " pause",
            "error",
            GOAL_REJECTION,
        ),
        (
            "/目标 resume",
            OTHER_PNG,
            "goal",
            " resume",
            "error",
            GOAL_REJECTION,
        ),
        (
            "/目标 clear",
            OTHER_PNG,
            "goal",
            " clear",
            "error",
            GOAL_REJECTION,
        ),
        (
            "/plan Reject malformed bytes.",
            "%%%",
            "plan",
            " Reject malformed bytes.",
            "error",
            "Inline image requires canonical base64.",
        ),
    ];
    let frames = run_sdk_queries(
        scratch.path(),
        &config,
        "native-command-images",
        false,
        "fixture-key",
        cases
            .iter()
            .map(|(command, image, ..)| attached(command, image)),
    )
    .await;
    let catalog = scratch.path().join("sessions");
    let log = session_log_lines(&catalog);
    let records = |kind: &'static str| log.iter().filter(move |event| event["type"] == kind);
    let runs: Vec<_> = records("command/run").collect();
    let completions: Vec<_> = records("command/done").collect();
    for ((_, _, name, args, kind, text), (run, done)) in
        cases.into_iter().zip(runs.iter().zip(&completions))
    {
        assert_eq!(run["data"]["name"], name);
        assert_eq!(run["data"]["args"], args);
        assert_eq!(done["data"]["commandId"], run["data"]["commandId"]);
        assert_eq!(done["data"]["kind"], kind);
        assert_eq!(done["data"]["text"], text);
        let response = if kind == "success" {
            "SDK_COMMAND_IMAGE_OK"
        } else {
            text
        };
        assert!(
            frames
                .iter()
                .any(|frame| frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == run["data"]["commandId"]
                    && frame["params"]["finishReason"]
                        == if kind == "success" {
                            "completed"
                        } else {
                            "error"
                        }
                    && frame["params"]["finalResponse"] == response),
            "{run}"
        );
    }
    assert_eq!(runs.len(), cases.len());
    assert_eq!(completions.len(), cases.len());
    assert_eq!(records("turn/start").count(), 1);
    assert_eq!(records("compaction/start").count(), 0);
    assert_eq!(records("goal/change").count(), 0);
    assert_eq!(records("permission/preset").count(), 1);
    let [plan]: [&Value; 1] = records("plan/mode").collect::<Vec<_>>().try_into().unwrap();
    assert_eq!(plan["data"]["active"], true);
    let user: Vec<_> = records("user/message")
        .filter(|row| row["data"]["source"]["kind"] == "user")
        .collect();
    assert_eq!(user.len(), 1);
    assert_eq!(
        user[0]["data"]["content"],
        json!([
            {"type":"image","attachment":{
                "attachmentId":"sha256:b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640",
                "mediaType":"image/png","width":1,"height":1,"bytes":69,
            }},
            {"type":"text","text":OBJECTIVE},
        ])
    );
    let objects = catalog.join(".attachments/v1/objects");
    let shards: Vec<_> = std::fs::read_dir(objects).unwrap().collect();
    assert_eq!(shards.len(), 1);
    assert_eq!(
        std::fs::read_dir(shards.into_iter().next().unwrap().unwrap().path())
            .unwrap()
            .count(),
        1
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(image_sources(&requests[0].1)[0]["data"], COMMAND_PNG);
    assert!(requests[0].1.to_string().contains("You are in plan mode."));
}

#[tokio::test]
async fn sdk_tool_scheduler_recovery_preserves_settled_calls_and_continues() {
    use dsh_protocol::session::{SessionHeader, SessionRecord};
    use dsh_session::{CreateOptions, JsonlStore, SessionStore};

    let fixture = include_str!("../../../fixtures/sdk/tool-scheduler-recovery/session.v4.jsonl");
    let mut oracle: Vec<Value> = fixture
        .lines()
        .map(|line| serde_json::from_str(line).expect("golden row"))
        .collect();
    let mock = MockLlm::start(vec![
        sse_text_reply("SCHEDULER_RECOVERY_OK"),
        sse_tool_calls(&[(
            "new-checklist",
            "todo_write",
            json!({
                "todos":[{"content":"Inspect response","status":"in_progress"},
                         {"content":"Review the journal","status":"in_progress"}],
            }),
        )]),
        sse_text_reply("CHECKLIST_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let workspace = scratch
        .path()
        .join("workspace")
        .to_string_lossy()
        .replace('\\', "/");
    let session = "scheduler-recovery";
    let mut header_row = oracle.remove(0);
    header_row["id"] = json!(session);
    header_row["cwd"] = json!(workspace);
    let header: SessionHeader = serde_json::from_value(header_row).expect("golden header");
    let cutoff = oracle
        .iter()
        .position(|row| row["type"] == "tool/call" && row["data"]["callId"] == "scheduler-fail")
        .expect("the last committed call start");
    let prefix: Vec<_> = oracle[..=cutoff]
        .iter()
        .cloned()
        .enumerate()
        .map(|(seq, mut row)| {
            row["seq"] = json!(seq);
            row["time"] = json!(1786348800000_u64);
            if row["type"] == "request/header" {
                row["data"]["header"]["tools"] = json!([]);
            }
            SessionRecord::from_value(row).expect("journal row")
        })
        .collect();
    let root = scratch.path().join("sessions");
    let store = JsonlStore::new(&root);
    let writer = store
        .create(&header, CreateOptions::default())
        .await
        .unwrap();
    writer.append(&prefix).await.unwrap();
    writer.close().await.unwrap();
    let journal = find_session_log(&root);
    let before = std::fs::read_to_string(&journal).unwrap();
    let run = |prompt: &str| {
        run_sdk_turn(
            scratch.path(),
            &config,
            session,
            true,
            "fixture-key",
            json!([{"type":"text","text":prompt}]),
        )
    };
    run("Continue after the scheduler failure without repeating any tools.").await;
    let recovered = std::fs::read_to_string(&journal).unwrap();
    assert!(recovered.starts_with(&before));
    let log = session_log_lines(&root);
    let repair = &log[cutoff + 2..cutoff + 6];
    for (actual, expected) in repair.iter().take(2).zip(&oracle[cutoff + 1..]) {
        assert_eq!(actual["type"], "tool/result");
        for field in ["turn", "step", "error"] {
            assert_eq!(actual["data"][field], expected["data"][field]);
        }
        for field in ["toolCallId", "isError", "content", "source"] {
            assert_eq!(
                actual["data"]["message"][field],
                expected["data"]["message"][field]
            );
        }
        assert_eq!(actual["sourceEventSeqs"], expected["sourceEventSeqs"]);
    }
    assert_eq!(repair[2]["type"], "step/end");
    assert_eq!(repair[3]["data"]["reason"]["kind"], "interrupted");
    assert_eq!(
        log.iter().filter(|row| row["type"] == "todo/write").count(),
        1
    );
    assert!(log.iter().any(|row| row["type"] == "assistant/message"
        && row["data"]["message"]["content"][0]["text"] == "SCHEDULER_RECOVERY_OK"));

    run("Start a fresh checklist.").await;
    assert!(
        std::fs::read_to_string(&journal)
            .unwrap()
            .starts_with(&recovered)
    );
    let requests = mock.recorded();
    assert_eq!(requests.len(), 3);
    for (index, call) in [
        "scheduler-complete",
        "scheduler-fail",
        "scheduler-unstarted",
    ]
    .iter()
    .enumerate()
    {
        let result = provider_tool_result(&requests[0].1, call);
        let expected = oracle
            .iter()
            .find(|row| {
                row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == *call
            })
            .unwrap();
        assert_eq!(result["is_error"], index != 0);
        assert_eq!(result["content"], expected["data"]["message"]["content"]);
    }
    assert_eq!(
        provider_tool_result(&requests[2].1, "new-checklist")["content"][0]["text"],
        "Updated todo list: 0 pending, 2 in progress, 0 completed."
    );
    let log = session_log_lines(&root);
    assert_eq!(
        log.iter().filter(|row| row["type"] == "tool/call").count(),
        3
    );
    assert_eq!(
        log.iter()
            .filter(|row| row["type"] == "tool/result")
            .count(),
        4
    );
    assert_eq!(
        log.iter().filter(|row| row["type"] == "todo/write").count(),
        2
    );
}

fn image_sources(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .filter(|block| block["type"] == "image")
        .map(|block| block["source"].clone())
        .collect()
}

#[tokio::test]
async fn sdk_goal_rounds_match_the_golden_session_and_complete_the_native_query() {
    let stage = std::sync::atomic::AtomicUsize::new(0);
    let mock = MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let step = stage.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = match step {
                0 => sse_text_reply("SDK_GOAL_READY"),
                1 => sse_text_reply("SDK_GOAL_PROGRESS"),
                2 => sse_tool_calls(&[("read_goal", "get_goal", json!({}))]),
                3 => {
                    let result = provider_tool_result(&request, "read_goal");
                    let result: Value =
                        serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
                            .unwrap();
                    assert_eq!(result["goal"]["roundsStarted"], 2);
                    assert_eq!(result["activation"], "armed");
                    sse_tool_calls(&[(
                        "complete_goal",
                        "update_goal",
                        json!({
                            "goal_id":result["goal"]["id"],"revision":result["goal"]["revision"],
                            "action":"complete",
                        }),
                    )])
                }
                4 => {
                    assert_eq!(
                        provider_tool_result(&request, "complete_goal")["is_error"],
                        false
                    );
                    assert!(request.to_string().contains("<goal_complete>"));
                    sse_text_reply("SDK_GOAL_DONE")
                }
                _ => panic!("unexpected provider request after goal completion"),
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let session = "golden-goal-rounds";
    let run = |prompt: &str, resume| {
        run_sdk_turn(
            scratch.path(),
            &config,
            session,
            resume,
            "fixture-key",
            json!([{"type":"text","text":prompt}]),
        )
    };
    run("Reply SDK_GOAL_READY without tools.", false).await;
    let frames = run(
        "/goal Verify this task over two rounds without changing files.",
        true,
    )
    .await;
    let golden: Vec<Value> = include_str!("../../../fixtures/sdk/goal-rounds/session.v4.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let log = session_log_lines(&scratch.path().join("sessions"));
    let fields = |rows: &[Value]| {
        rows.iter().filter_map(|row| match row["type"].as_str()? {
            "goal/change" => Some(json!({
                "operation":row["data"]["operation"],"revision":row["data"]["goal"]["revision"],
                "phase":row["data"]["goal"]["phase"],"rounds":row["data"]["roundsStarted"],
            })),
            "user/message" if matches!(row["data"]["source"]["kind"].as_str(), Some("goal" | "tool-goal")) =>
                Some(json!({"text":row["data"]["content"][0]["text"],"round":row["data"]["source"]["round"]})),
            "command/done" => Some(row["data"]["text"].clone()),
            _ => None,
        }).collect::<Vec<_>>()
    };
    assert_eq!(fields(&log), fields(&golden));
    let command = log.iter().find(|row| row["type"] == "command/run").unwrap();
    assert!(
        frames
            .iter()
            .any(|frame| frame["method"] == "session.query.completed"
                && frame["params"]["commandId"] == command["data"]["commandId"]
                && frame["params"]["finishReason"] == "completed"
                && frame["params"]["finalResponse"] == "SDK_GOAL_DONE"),
        "{frames:?}"
    );
    assert_eq!(mock.recorded().len(), 5);
}

#[tokio::test]
async fn sdk_goal_requires_explicit_resume_after_restart_and_rejects_stale_revision() {
    let stage = std::sync::atomic::AtomicUsize::new(0);
    let mock = MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let step = stage.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = match step {
                0 => sse_text_reply("First round stopped").replace("end_turn", "max_tokens"),
                1 => sse_tool_calls(&[("get_resumed_goal", "get_goal", json!({}))]),
                2 => {
                    let result = provider_tool_result(&request, "get_resumed_goal");
                    let result: Value =
                        serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
                            .unwrap();
                    assert_eq!(result["goal"]["revision"], 2);
                    assert_eq!(result["goal"]["roundsStarted"], 2);
                    sse_tool_calls(&[(
                        "stale_goal",
                        "update_goal",
                        json!({
                            "goal_id":result["goal"]["id"],"revision":1,"action":"complete",
                        }),
                    )])
                }
                3 => {
                    assert_eq!(
                        provider_tool_result(&request, "stale_goal")["is_error"],
                        true
                    );
                    let result = provider_tool_result(&request, "get_resumed_goal");
                    let result: Value =
                        serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
                            .unwrap();
                    sse_tool_calls(&[(
                        "fresh_goal",
                        "update_goal",
                        json!({
                            "goal_id":result["goal"]["id"],"revision":2,"action":"complete",
                        }),
                    )])
                }
                4 => sse_text_reply("Resumed goal done"),
                _ => panic!("unexpected provider request"),
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let session = "goal-restart";
    let run = |prompt: &str, resume| {
        run_sdk_turn(
            scratch.path(),
            &config,
            session,
            resume,
            "fixture-key",
            json!([{"type":"text","text":prompt}]),
        )
    };
    run("/goal Restore this objective", false).await;
    let frames = run("/goal", true).await;
    let show = frames
        .iter()
        .find(|frame| frame["result"]["kind"] == "command")
        .unwrap();
    let text = show["result"]["execution"]["result"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains(
        "Status: active\nObjective: Restore this objective\nRounds: 1/256\nActivation: disarmed"
    ));
    assert_eq!(mock.recorded().len(), 1);
    let frames = run("/goal resume", true).await;
    assert!(
        frames
            .iter()
            .any(|frame| frame["method"] == "session.query.completed"
                && frame["params"]["finalResponse"] == "Resumed goal done"),
        "{frames:?}"
    );
    let log = session_log_lines(&scratch.path().join("sessions"));
    let changes: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "goal/change")
        .collect();
    let [create, resume, complete] = changes.as_slice() else {
        panic!("one terminal CAS commits: {changes:?}");
    };
    assert_eq!(resume["data"]["operation"], "resume");
    assert_eq!(resume["data"]["roundsStarted"], 1);
    assert_eq!(complete["data"]["roundsStarted"], 2);
    assert_eq!(complete["data"]["goal"]["id"], create["data"]["goal"]["id"]);
    assert_eq!(complete["data"]["goal"]["phase"], "complete");
    assert!(
        log.iter().any(|row| row["type"] == "tool/result"
            && row["data"]["error"]["code"] == "GOAL_STALE_REVISION")
    );
}

#[tokio::test]
async fn sdk_profile_retries_a_provider_transport_failure_through_the_journal() {
    let mock = MockLlm::with_files(
        vec![
            MockReply::json("503 Service Unavailable", json!({
                "type":"error","error":{"type":"api_error","message":"fixture server unavailable"}
            })),
            MockReply::sse(sse_text_reply("Recovered")),
        ],
        Vec::new(),
    ).await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).expect("profile");
    std::fs::write(&config, format!(
        "{settings}\n[provider.retry]\nmode = \"normal\"\nmax_retries = 1\nretryable_codes = [\"SERVER\"]\ninitial_delay_ms = 1\nmax_delay_ms = 1\njitter_ratio = 0\n"
    )).expect("profile with one retry for server errors");
    run_sdk_turn(
        scratch.path(),
        &config,
        "transport-retry",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Finish after the temporary error."}]),
    )
    .await;
    let journal = session_log_lines(&scratch.path().join("sessions"));
    let event = |kind: &str| {
        journal
            .iter()
            .find(|row| row["type"] == kind)
            .expect("journal event")
    };
    let attempt = event("assistant/attempt");
    let failure = &attempt["data"]["stream"][0]["chunk"]["reason"]["failure"];
    assert_eq!(failure["code"], "SERVER");
    assert_eq!(failure["status"], 503);
    let retry = event("llm/retry");
    assert_eq!(retry["data"]["failure"], *failure);
    assert_eq!(retry["data"]["retry"], 1);
    assert_eq!(
        event("llm/retry-started")["data"]["retryId"],
        retry["data"]["retryId"]
    );
    assert_eq!(
        event("assistant/message")["data"]["message"]["content"][0]["text"],
        "Recovered"
    );
    assert_eq!(event("turn/end")["data"]["reason"]["kind"], "completed");
    assert_eq!(mock.recorded().len(), 2);
}

#[tokio::test]
async fn sdk_profile_reloads_a_durable_image_on_the_messages_route_after_restart() {
    let mock = MockLlm::start(vec![
        sse_text_reply("saw the image"),
        sse_text_reply("continued"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let original = json!([
        {"type":"text","text":"Look at the image."},
        {"type":"image","data":PNG,"mimeType":"image/png","name":r"C:\fixture\photo.png"},
        {"type":"text","text":"Keep it in context."}
    ]);
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        false,
        "e2e-test-key",
        original,
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue with the earlier image."}]),
    )
    .await;
    let requests = mock.recorded();
    assert_eq!(requests.len(), 2);
    for (_, request) in &requests {
        assert_eq!(
            image_sources(request),
            vec![json!({"type":"base64","media_type":"image/png","data":PNG})]
        );
    }
    let log = session_log_lines(&scratch.path().join("sessions"));
    assert!(!serde_json::to_string(&log).unwrap().contains(PNG));
    let original = log
        .iter()
        .find(|line| {
            line["type"] == "user/message" && line["data"]["content"][1]["type"] == "image"
        })
        .expect("journaled image");
    let blocks = original["data"]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["text"], "Look at the image.");
    assert_eq!(blocks[2]["text"], "Keep it in context.");
    assert_eq!(blocks[1]["attachment"]["name"], "photo.png");
    assert!(
        blocks[1]["attachment"]["attachmentId"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
}

fn two_images() -> Value {
    json!([
        {"type":"text","text":"Compare the two images."},
        {"type":"image","data":PNG,"mimeType":"image/png","name":"one.png"},
        {"type":"image","data":OTHER_PNG,"mimeType":"image/png","name":"two.png"}
    ])
}

const MINIMAL_RED_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

#[tokio::test]
async fn sdk_minimal_image_compacts_then_offloads_the_tool_result_and_resumes() {
    let summary = "Read red.png and report MINIMAL_IMAGE_OK.";
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[("read_red", "read_image", json!({"file_path":"red.png"}))]),
        sse_text_reply(summary),
        sse_text_reply("MINIMAL_IMAGE_OK"),
        sse_text_reply("RESUMED_IMAGE_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let mut settings = std::fs::read_to_string(&config).expect("profile");
    settings.push_str(
        "\n[provider.images]\nmax_inline_request_image_bytes = 80\ninline_image_offload_byte_quantum = 1\n\n[compaction]\nthresholdRatio = 0.008\nheadroomTokens = 1024\nretainTokens = 0\n",
    );
    std::fs::write(&config, settings).expect("image budget and pressure");
    let path = scratch.path().join("workspace/red.png");
    let png = STANDARD.decode(MINIMAL_RED_PNG).expect("fixture PNG");
    std::fs::write(&path, &png).expect("red pixel");
    let lines = run_sdk_turn(
        scratch.path(),
        &config,
        "read-image-compaction",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":format!("{} {summary}", "old context ".repeat(5_000))}]),
    )
    .await;
    let sessions = scratch.path().join("sessions");
    let log_path = find_session_log(&sessions);
    let first = std::fs::read_to_string(&log_path).expect("session journal");
    let log = json_lines(&first);
    let event = |kind: &str| log.iter().find(|row| row["type"] == kind).expect(kind);
    let result = event("tool/result");
    let path = path.canonicalize().expect("red pixel path");
    let expected = path.to_string_lossy().replace('\\', "/");
    let display = result["data"]["meta"]["path"].as_str().expect("image path");
    assert_eq!(
        display.trim_start_matches("//?/"),
        expected.trim_start_matches("//?/")
    );
    let content = &result["data"]["message"]["content"];
    assert_eq!(
        content[0]["text"],
        format!(
            "<path>{display}</path>\n<type>image</type>\n<content>\nimage/png image, 1x1 px, 69 bytes\n</content>"
        )
    );
    let reference = &content[1]["attachment"];
    assert_eq!(reference["name"], "red.png");
    assert_eq!(
        reference["attachmentId"],
        "sha256:b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640"
    );
    assert!(
        !first.contains(MINIMAL_RED_PNG),
        "the journal stores an image reference"
    );
    let compact = event("compaction/summary");
    assert_eq!(compact["data"]["summary"][0]["text"], summary);
    assert!(compact["data"]["shadowedRange"]["end"].as_u64() < result["seq"].as_u64());
    let attempt = event("assistant/attempt");
    assert_eq!(
        attempt["data"]["stream"][0]["chunk"]["reason"]["failure"]["code"],
        "IMAGE_OFFLOAD_REQUIRED"
    );
    let offload = event("image/offload");
    assert_eq!(
        offload["data"]["targets"],
        json!([{"seq":result["seq"],"imageIndexes":[0]}])
    );
    assert!(event("compaction/end")["seq"].as_u64() < offload["seq"].as_u64());
    assert!(lines.iter().any(|message| {
        message["method"] == "session.event"
            && message["params"]["event"]["type"] == "image/offload"
            && message["params"]["event"]["data"] == offload["data"]
    }));
    assert!(log.iter().any(|row| {
        row["type"] == "assistant/message"
            && row["data"]["message"]["content"][0]["text"] == "MINIMAL_IMAGE_OK"
    }));

    std::fs::remove_file(path).expect("remove original workspace fixture");
    let reference = serde_json::from_value(reference.clone()).expect("durable image reference");
    let store = dsh_attachment::AttachmentStore::under_catalog(&sessions);
    assert_eq!(store.load(&reference).await.expect("stored image"), png);
    run_sdk_turn(
        scratch.path(),
        &config,
        "read-image-compaction",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue with the retained summary."}]),
    )
    .await;
    let resumed = std::fs::read_to_string(log_path).expect("resumed journal");
    let later = json_lines(resumed.strip_prefix(&first).expect("journal prefix"));
    assert!(later.iter().all(|row| row["type"] != "image/offload"));
    let requests = mock.recorded();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[1].1["messages"]
            .to_string()
            .contains("CONTEXT CHECKPOINT COMPACTION")
    );
    for (_, request) in &requests[2..] {
        let messages = request["messages"].to_string();
        assert!(messages.contains(summary));
        assert!(!messages.contains("old context old context"));
        let result = provider_tool_result(request, "read_red").to_string();
        assert!(result.contains("image omitted to fit request image limits"));
        assert!(!result.contains(MINIMAL_RED_PNG));
    }
}

#[tokio::test]
async fn sdk_minimal_image_returns_verified_bytes_and_keeps_the_workspace_boundary() {
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[
            ("allowed", "read_image", json!({"file_path":"pixel"})),
            (
                "outside",
                "read_image",
                json!({"file_path":"../secret.png"}),
            ),
            ("mismatch", "read_image", json!({"file_path":"pixel.jpg"})),
        ]),
        sse_text_reply("IMAGE_CHECKS_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let png = STANDARD.decode(MINIMAL_RED_PNG).expect("fixture PNG");
    for path in ["workspace/pixel", "workspace/pixel.jpg", "secret.png"] {
        std::fs::write(scratch.path().join(path), &png).expect("fixture file");
    }
    run_sdk_turn(
        scratch.path(),
        &config,
        "read-image-boundary",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Inspect the authorized image."}]),
    )
    .await;
    let requests = mock.recorded();
    assert_eq!(requests.len(), 2);
    let result = provider_tool_result(&requests[1].1, "allowed");
    assert_eq!(
        result["content"][1]["source"],
        json!({"type":"base64","media_type":"image/png","data":MINIMAL_RED_PNG})
    );
    let log = session_log_lines(&scratch.path().join("sessions"));
    for (id, code) in [
        ("outside", "FS_OUTSIDE_ROOT"),
        ("mismatch", "IMAGE_TYPE_MISMATCH"),
    ] {
        let result = provider_tool_result(&requests[1].1, id);
        assert_eq!(result["is_error"], true);
        assert!(!result.to_string().contains(MINIMAL_RED_PNG));
        assert!(
            log.iter().any(|row| {
                row["type"] == "tool/result" && row["data"]["error"]["code"] == code
            })
        );
    }
}

#[tokio::test]
async fn sdk_profile_retries_inline_image_budget_and_restores_omissions_after_restart() {
    // The authored inline-image-prompt fixture repeats the same one-pixel image.
    const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let mock = MockLlm::start(vec![sse_text_reply("DONE"), sse_text_reply("continued")]).await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = std::fs::read_to_string(&config).expect("profile");
    // Three 92-byte base64 occurrences fit exactly. The raw route can fit all six.
    std::fs::write(&config, format!(
        "{settings}\n[provider.images]\nmax_inline_request_image_bytes = {}\ninline_image_offload_byte_quantum = 1\n",
        3 * IMAGE.len()
    )).expect("profile with an inline budget");

    let mut blocks =
        vec![json!({"type":"text","text":"Inspect these images, then reply with exactly "})];
    blocks.extend((0..6).map(|_| json!({"type":"image","data":IMAGE,"mimeType":"image/png"})));
    blocks.push(json!({"type":"text","text":"the single word DONE."}));
    let notify = run_sdk_turn(
        scratch.path(),
        &config,
        "image-budget",
        false,
        "e2e-test-key",
        json!(blocks),
    )
    .await;
    let sessions = scratch.path().join("sessions");
    let log_path = find_session_log(&sessions);
    let original = std::fs::read_to_string(&log_path).expect("first turn journal");
    let log = json_lines(&original);
    let event = |kind: &str| {
        log.iter()
            .find(|row| row["type"] == kind)
            .expect("journal event")
    };
    let user = log
        .iter()
        .find(|row| row["type"] == "user/message" && row["data"]["source"]["kind"] == "user")
        .expect("durable prompt");
    let input = user["data"]["content"].as_array().expect("durable blocks");
    assert_eq!(
        input
            .iter()
            .filter(|block| block["type"] == "image")
            .count(),
        6
    );
    assert!(!original.contains(IMAGE));
    let attempt = event("assistant/attempt");
    let failure = &attempt["data"]["stream"][0]["chunk"]["reason"]["failure"];
    assert_eq!(failure["code"], "IMAGE_OFFLOAD_REQUIRED");
    assert_eq!(failure["offloadImages"], 3);
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .starts_with("DeepSeek Messages base64")
    );
    let omission = event("image/offload");
    assert_eq!(
        omission["data"]["targets"],
        json!([{"seq":user["seq"],"imageIndexes":[0,1,2]}])
    );
    assert!(notify.iter().any(|message| {
        message["method"] == "session.event"
            && message["params"]["event"]["type"] == "image/offload"
            && message["params"]["event"]["data"] == omission["data"]
    }));
    let headers: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "request/header")
        .collect();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0]["data"]["reason"], "initial");
    assert_eq!(headers[1]["data"]["reason"], "series");
    assert!(attempt["seq"].as_u64() < omission["seq"].as_u64());
    assert!(omission["seq"].as_u64() < headers[1]["seq"].as_u64());
    let answer = &event("assistant/message")["data"]["message"]["content"];
    assert_eq!(answer, &json!([{"type":"text","text":"DONE"}]));
    assert_eq!(event("turn/end")["data"]["reason"]["kind"], "completed");
    if let Some(snapshots) = std::env::var_os("DSH_SNAPSHOTS_ROOT") {
        let fixture = PathBuf::from(snapshots).join("sdk/inline-image-prompt/session.v4.jsonl");
        let golden = json_lines(&std::fs::read_to_string(fixture).expect("golden journal"));
        let golden_prompt = golden
            .iter()
            .find(|row| row["type"] == "user/message" && row["data"]["source"]["kind"] == "user")
            .expect("golden prompt");
        assert_eq!(user["data"]["content"], golden_prompt["data"]["content"]);
        let expected = golden
            .iter()
            .find(|row| row["type"] == "image/offload")
            .expect("golden offload");
        assert_eq!(
            omission["data"]["targets"][0]["imageIndexes"],
            expected["data"]["targets"][0]["imageIndexes"]
        );
    }

    run_sdk_turn(
        scratch.path(),
        &config,
        "image-budget",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue with the retained images."}]),
    )
    .await;
    let complete = std::fs::read_to_string(log_path).expect("resumed journal");
    let suffix = complete
        .strip_prefix(&original)
        .expect("first turn bytes are preserved");
    assert!(
        json_lines(suffix)
            .iter()
            .all(|row| row["type"] != "image/offload")
    );
    let requests = mock.recorded();
    assert_eq!(
        requests.len(),
        2,
        "oversized attempts are stopped before Messages HTTP"
    );
    for (_, request) in requests {
        assert_eq!(
            image_sources(&request),
            vec![
                json!({
                    "type":"base64","media_type":"image/png","data":IMAGE
                });
                3
            ]
        );
        assert_eq!(
            request["messages"]
                .to_string()
                .matches("image omitted to fit request image limits")
                .count(),
            3
        );
    }
}

fn upload_reply(id: &str) -> MockReply {
    upload_at(id, chrono::Utc::now())
}

fn upload_at(id: &str, timestamp: chrono::DateTime<chrono::Utc>) -> MockReply {
    MockReply::json(
        "200 OK",
        json!({
            "type":"file", "id":id, "size_bytes":70, "filename":"fixture.png",
            "created_at":timestamp.to_rfc3339(), "mime_type":"image/png"
        }),
    )
}

fn file_sources(request: &Value) -> Vec<String> {
    image_sources(request)
        .into_iter()
        .map(|source| {
            assert_eq!(source["type"], "file");
            source["file_id"].as_str().expect("file id").to_owned()
        })
        .collect()
}

#[tokio::test]
async fn sdk_files_reuse_survives_restart_and_only_the_rejected_id_is_replaced() {
    let mock = MockLlm::with_files(
        vec![
            MockReply::sse(sse_text_reply("image comparison")),
            MockReply::json("400 Bad Request", json!({"error":{"type":"invalid_request_error","message":"The expired file id file-old-one was not found"}})),
            MockReply::sse(sse_text_reply("continued with replacement")),
            MockReply::sse(sse_text_reply("continued with another credential")),
        ],
        ["file-old-one", "file-two", "file-new-one", "file-other-key-one", "file-other-key-two"]
            .into_iter().map(upload_reply).collect(),
    ).await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        false,
        "e2e-test-key",
        two_images(),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue."}]),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        true,
        "different-key",
        json!([{"type":"text","text":"Continue with the current credential."}]),
    )
    .await;

    let expected = [
        ["file-old-one", "file-two"],
        ["file-old-one", "file-two"],
        ["file-new-one", "file-two"],
        ["file-other-key-one", "file-other-key-two"],
    ];
    let requests = mock.recorded();
    assert_eq!(requests.len(), expected.len());
    for ((_, body), expected) in requests.iter().zip(expected) {
        assert_eq!(file_sources(body), expected);
    }
    let requests = mock.requests.lock().expect("requests lock");
    let uploads: Vec<_> = requests
        .iter()
        .filter(|request| request.request_line.starts_with("POST /v1/files "))
        .collect();
    assert_eq!(uploads.len(), 5);
    for (upload, data) in uploads
        .into_iter()
        .zip([PNG, OTHER_PNG, PNG, PNG, OTHER_PNG])
    {
        assert_eq!(upload.beta, FILES_BETA);
        assert!(
            upload
                .content_type
                .starts_with("multipart/form-data; boundary=")
        );
        let form = String::from_utf8_lossy(&upload.body);
        assert!(form.contains("name=\"expires_after[anchor]\"\r\n\r\ncreated_at"));
        assert!(form.contains("name=\"expires_after[seconds]\"\r\n\r\n604800"));
        assert!(form.contains("name=\"file\"; filename=\"dsh-"));
        let bytes = STANDARD.decode(data).expect("fixture bytes");
        assert!(upload.body.windows(bytes.len()).any(|part| part == bytes));
    }
    assert!(
        requests
            .iter()
            .filter(|request| request.request_line.contains("/messages"))
            .all(|request| request.beta == FILES_BETA)
    );
}

#[tokio::test]
async fn sdk_files_resolution_failure_sends_the_whole_request_inline() {
    let mock = MockLlm::with_files(
        vec![MockReply::sse(sse_text_reply("image comparison"))],
        vec![
            upload_reply("file-one"),
            MockReply::json(
                "404 Not Found",
                json!({"error":{"message":"Files unavailable"}}),
            ),
        ],
    )
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    run_sdk_turn(
        scratch.path(),
        &config,
        "images",
        false,
        "e2e-test-key",
        two_images(),
    )
    .await;
    let requests = mock.requests.lock().expect("requests lock");
    assert_eq!(requests.len(), 3);
    assert!(requests[2].request_line.starts_with("POST /v1/messages "));
    assert!(requests[2].beta.is_empty());
    let body = serde_json::from_slice(&requests[2].body).expect("Messages JSON");
    assert_eq!(
        image_sources(&body),
        [PNG, OTHER_PNG].map(|data| json!({"type":"base64","media_type":"image/png","data":data}))
    );
}

#[tokio::test]
async fn sdk_files_refreshes_near_expiry_and_reclaims_only_indexed_profile_uploads() {
    let responses = [
        "original",
        "near expiry",
        "other profile",
        "quota recovered",
    ]
    .into_iter()
    .map(|text| MockReply::sse(sse_text_reply(text)))
    .collect();
    let mock = MockLlm::with_files(
        responses,
        vec![
            upload_at(
                "file-original",
                chrono::Utc::now() - chrono::Duration::days(7) + chrono::Duration::minutes(30),
            ),
            upload_reply("file-refreshed"),
            upload_reply("file-other-profile"),
            MockReply::json(
                "429 Too Many Requests",
                json!({"error":{"message":"Too many stored files"}}),
            ),
            MockReply::json(
                "200 OK",
                json!({"id":"file-refreshed","type":"file_deleted"}),
            ),
            upload_reply("file-after-recovery"),
        ],
    )
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let ask = |data| {
        json!([
            {"type":"text","text":"Look at the image."},
            {"type":"image","data":data,"mimeType":"image/png"}
        ])
    };
    run_sdk_turn(
        scratch.path(),
        &config,
        "original",
        false,
        "e2e-test-key",
        ask(PNG),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "original",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue."}]),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "different-scope",
        false,
        "different-key",
        ask(PNG),
    )
    .await;
    run_sdk_turn(
        scratch.path(),
        &config,
        "new-session",
        false,
        "e2e-test-key",
        ask(OTHER_PNG),
    )
    .await;

    let requests = mock.recorded();
    let expected = [
        "file-original",
        "file-refreshed",
        "file-other-profile",
        "file-after-recovery",
    ];
    assert_eq!(requests.len(), expected.len());
    for ((_, body), expected) in requests.iter().zip(expected) {
        assert_eq!(file_sources(body), [expected]);
    }
    let requests = mock.requests.lock().expect("requests lock");
    let deletions: Vec<_> = requests
        .iter()
        .filter(|request| request.request_line.starts_with("DELETE "))
        .collect();
    assert_eq!(deletions.len(), 1);
    assert_eq!(
        deletions[0].request_line,
        "DELETE /v1/files/file-refreshed HTTP/1.1"
    );
    assert_eq!(deletions[0].beta, FILES_BETA);
}

#[tokio::test]
async fn sdk_profile_serves_jsonrpc_over_stdio() {
    let mock = MockLlm::start(vec![sse_text_reply("Hello world")]).await;
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), &mock.base_url());
    let config_without_override = std::fs::read_to_string(&config)
        .unwrap()
        .replace("sessions_dir = \"../sessions\"\n", "");
    std::fs::write(&config, config_without_override).unwrap();
    let home = scratch.path().join("sdk-home");
    let cwd = scratch
        .path()
        .join("workspace")
        .to_string_lossy()
        .replace('\\', "/");

    let mut child = dsh_rs(scratch.path())
        .env("DSH_HOME", &home)
        .args([
            "--profile",
            "sdk",
            "--config",
            config.to_str().expect("config path"),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .expect("dsh-rs sdk spawns");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("child stdout"));
    let mut lines_read: Vec<Value> = Vec::new();

    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "cwd": cwd, "provider": "deepseek-official", "model": "deepseek-flash",
        }}),
    )
    .await;
    let initialize = read_until_response(&mut reader, &mut lines_read, 1).await;
    assert_eq!(
        initialize["result"]["serverInfo"]["name"], "deepseek-harness-sdk-runtime",
        "initialize: {initialize}"
    );

    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {
            "sessionId": "s1", "contentBlocks": [{"type": "text", "text": "say hello"}],
        }}),
    )
    .await;
    let prompt = read_until_response(&mut reader, &mut lines_read, 2).await;
    assert!(
        prompt["result"]["messageId"].is_string(),
        "prompt: {prompt}"
    );

    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/wait", "params": {"sessionId": "s1"}}),
    )
    .await;
    let wait = read_until_response(&mut reader, &mut lines_read, 3).await;
    assert_eq!(wait["result"], json!({}), "wait: {wait}");

    send_sdk_request(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 4, "method": "shutdown"}),
    )
    .await;
    let shutdown = read_until_response(&mut reader, &mut lines_read, 4).await;
    assert_eq!(shutdown["result"], json!({}), "shutdown: {shutdown}");

    let status = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait())
        .await
        .expect("server exits after shutdown")
        .expect("exit status");
    assert_eq!(status.code(), Some(0));

    // The prompt turn streamed its committed events as notifications.
    let assistant = lines_read.iter().any(|line| {
        line["method"] == "session.event" && line["params"]["event"]["type"] == "assistant/message"
    });
    assert!(assistant, "assistant/message notification: {lines_read:?}");
    let log = session_log_lines(&home.join("rust-sessions"));
    assert!(log.iter().any(|event| event["type"] == "assistant/message"));
    assert!(!scratch.path().join("sessions").exists());
    assert!(!home.join("sessions").exists());
    let requests = mock.recorded();
    assert_eq!(requests.len(), 1, "one model call");
    let names: Vec<_> = requests[0].1["tools"]
        .as_array()
        .expect("tool schemas")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "subagent",
            "list_agents",
            "send_message",
            "wait_agent",
            "interrupt_agent",
            "read",
            "write",
            "edit",
            "glob",
            "grep",
            "read_image",
            NATIVE_SHELL,
            "job_list",
            "job_output",
            "job_kill",
            "skill",
            "ask_user_question",
            "get_goal",
            "create_goal",
            "update_goal",
            "todo_write"
        ]
    );
}

#[tokio::test]
async fn ordinary_headless_and_sdk_list_the_resumed_subagent_tree() {
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[("list_headless", "list_agents", json!({}))]),
        sse_text_reply("Read headless catalog"),
        sse_tool_calls(&[("list_sdk", "list_agents", json!({}))]),
        sse_text_reply("Read SDK catalog"),
    ])
    .await;
    let scratch = tempfile::tempdir().expect("scratch");
    let config = write_config(scratch.path(), &mock.base_url());
    let cwd = scratch.path().join("workspace").canonicalize().unwrap();
    let catalog = json!({"type":"subagent/catalog","seq":0,"time":11,"data":{
        "version":3,"childId":"child","childCreatedAt":10,"mode":"continuable",
        "name":"reviewer","label":"Review the fixture",
    }});
    let root = json!({"type":"session","version":4,"id":"parent","createdAt":10,
        "cwd":cwd,"isSeeded":false,"delegationDepth":0});
    let child = json!({"type":"session","version":4,"id":"child","createdAt":10,
        "cwd":cwd,"isSeeded":false,"delegationDepth":1,"parentSession":"parent","origin":"subagent"});
    let descriptor = json!({"type":"subagent/descriptor","seq":0,"time":11,"data":{
        "version":3,"mode":"continuable","provider":"spawn","label":"Review the fixture",
    }});
    let logs = scratch.path().join("sessions/project");
    let child_path = logs.join("child/session.v4.jsonl");
    let child_log = format!("{child}\n{descriptor}\n");
    for (id, text) in [
        ("parent", format!("{root}\n{catalog}\n")),
        ("child", child_log.clone()),
    ] {
        let directory = logs.join(id);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.v4.jsonl"), text).unwrap();
    }

    let result = run_dsh_rs(
        scratch.path(),
        &[
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--session-id",
            "parent",
            "List my subagents",
        ],
    )
    .await;
    assert_eq!(result.status, 0, "{}", result.stderr);
    run_sdk_turn(
        scratch.path(),
        &config,
        "parent",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"List the tree again"}]),
    )
    .await;
    let requests = mock.recorded();
    for (index, call) in [(1, "list_headless"), (3, "list_sdk")] {
        assert_eq!(
            provider_tool_result(&requests[index].1, call)["content"][0]["text"],
            "lead [running] — root agent\nreviewer [inactive] — Review the fixture"
        );
    }
    assert_eq!(std::fs::read_to_string(child_path).unwrap(), child_log);
}

#[tokio::test]
async fn ordinary_headless_and_sdk_wait_for_a_local_child_and_preserve_its_access() {
    let task = json!({
        "name":"reviewer","description":"Read the fixture",
        "prompt":"Delegated fixture check","cwd":"nested",
    });
    let mock = MockLlm::with_responder(
        Arc::new(move |body| {
            let body = std::str::from_utf8(body).unwrap();
            let reply = if body.contains("Its closing message:") {
                sse_text_reply("Parent received delegated evidence")
            } else if body.contains("Agent lead sent a message: Delegated fixture check") {
                if body.contains("nested fixture evidence") {
                    sse_text_reply("Child read the nested fixture")
                } else {
                    sse_tool_calls(&[("read_child", "read", json!({"file_path":"marker.txt"}))])
                }
            } else if body.contains("started subagent reviewer") {
                sse_text_reply("Parent awaiting the child")
            } else {
                let mut outside = task.clone();
                outside["name"] = json!("outside");
                outside["cwd"] = json!("..");
                sse_tool_calls(&[
                    ("delegate", "subagent", task.clone()),
                    ("duplicate", "subagent", task.clone()),
                    ("outside", "subagent", outside),
                ])
            };
            let mut response = MockReply::sse(reply);
            if body.contains("Agent lead sent a message: Delegated fixture check") {
                response.delay = Duration::from_millis(150);
            }
            Some(response)
        }),
        Vec::new(),
    )
    .await;

    for profile in ["headless", "sdk"] {
        let scratch = tempfile::tempdir().unwrap();
        let config = write_config(scratch.path(), &mock.base_url());
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{text}\npermission_mode = \"read-only\"\n"),
        )
        .unwrap();
        let nested = scratch.path().join("workspace/nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("marker.txt"), "nested fixture evidence").unwrap();

        let sdk_events = if profile == "sdk" {
            run_sdk_turn(
                scratch.path(),
                &config,
                "parent",
                false,
                "e2e-test-key",
                json!([{"type":"text","text":"Root fixture task"}]),
            )
            .await
        } else {
            let result = run_dsh_rs(
                scratch.path(),
                &[
                    "--profile",
                    profile,
                    "--config",
                    config.to_str().unwrap(),
                    "Root fixture task",
                ],
            )
            .await;
            assert_eq!(result.status, 0, "{}", result.stderr);
            assert!(result.stdout.contains("Parent received delegated evidence"));
            Vec::new()
        };
        let logs = std::fs::read_dir(scratch.path().join("sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("--")
            })
            .expect("workspace journal directory");
        let logs: Vec<_> = std::fs::read_dir(logs)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path().join("session.v4.jsonl");
                json_lines(&std::fs::read_to_string(path).unwrap())
            })
            .collect();
        assert_eq!(logs.len(), 2);
        let root = logs.iter().find(|log| log[0]["origin"].is_null()).unwrap();
        let child = logs
            .iter()
            .find(|log| log[0]["origin"] == "subagent")
            .unwrap();
        let parent_id = &root[0]["id"];
        let child_id = &child[0]["id"];
        assert_eq!(&child[0]["parentSession"], parent_id);
        assert_eq!(child[0]["delegationDepth"], 1);
        assert_eq!(child[0]["cwd"], root[0]["cwd"]);
        assert!(child.iter().any(|row| row["type"] == "sandbox/mode"
            && row["data"] == json!({"mode":"read-only","source":"delegation"})));
        assert!(child.iter().any(|row| row["type"] == "approval/policy"
            && row["data"] == json!({"policy":"never","source":"delegation"})));
        assert!(
            child
                .iter()
                .any(|row| row["type"] == "workspace-root/change"
                    && row["data"]["cwd"] == json!(nested.canonicalize().unwrap()))
        );
        assert!(
            child
                .iter()
                .any(|row| row["type"] == "subagent/descriptor"
                    && row["data"]["provider"] == "spawn")
        );
        let catalog: Vec<_> = root
            .iter()
            .filter(|row| row["type"] == "subagent/catalog")
            .collect();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0]["data"]["name"], "reviewer");
        assert_eq!(&catalog[0]["data"]["childId"], child_id);
        assert_eq!(catalog[0]["data"]["childCreatedAt"], child[0]["createdAt"]);
        assert!(root.iter().any(|row| {
            row["type"] == "assistant/message"
                && row
                    .to_string()
                    .contains("Parent received delegated evidence")
        }));
        assert!(root.iter().any(|row| row["type"] == "agent/inbox/spliced"
            && row.to_string().contains("subagent-settled")));
        if profile == "sdk" {
            let started = sdk_events
                .iter()
                .position(|row| row["method"] == "subagent.started")
                .unwrap();
            let child_event = sdk_events
                .iter()
                .position(|row| {
                    row["method"] == "session.event" && &row["params"]["sessionId"] == child_id
                })
                .unwrap();
            let finished = sdk_events
                .iter()
                .position(|row| row["method"] == "subagent.finished")
                .unwrap();
            assert!(started < child_event && child_event < finished);
            assert_eq!(
                sdk_events[started]["params"],
                json!({
                    "parentSessionId":parent_id,"childSessionId":child_id,
                })
            );
            let params = &sdk_events[finished]["params"];
            assert_eq!(&params["childSessionId"], child_id);
            assert_eq!(&params["agentId"], child_id);
            assert_eq!(params["status"], "ok");
            assert_eq!(params["stopReason"], "completed");
            assert_eq!(
                params["lastAssistantMessage"],
                json!([
                    {"type":"text","text":"Child read the nested fixture"},
                ])
            );
        }
    }

    let requests = mock.recorded();
    for (_, request) in requests
        .iter()
        .filter(|(_, req)| req.to_string().contains("started subagent reviewer"))
    {
        let accepted = ["delegate", "duplicate"].map(|id| provider_tool_result(request, id));
        assert_eq!(
            accepted
                .iter()
                .filter(|result| result["is_error"] == true)
                .count(),
            1
        );
        assert_eq!(provider_tool_result(request, "outside")["is_error"], true);
    }
    let children: Vec<_> = requests
        .iter()
        .filter(|(_, req)| {
            req.to_string()
                .contains("Agent lead sent a message: Delegated fixture check")
        })
        .collect();
    assert_eq!(children.len(), 4);
    for (_, request) in children {
        let tools = request["tools"].as_array().unwrap();
        assert!(!tools.iter().any(|tool| matches!(
            tool["name"].as_str(),
            Some("write" | "edit" | "subagent" | "ask_user_question")
        )));
        assert!(
            !request["messages"]
                .to_string()
                .contains("Root fixture task")
        );
    }
}

#[tokio::test]
async fn sdk_shutdown_cancels_the_active_local_child() {
    let child_called = Arc::new(tokio::sync::Notify::new());
    let mock = MockLlm::with_responder(
        Arc::new({
            let child_called = Arc::clone(&child_called);
            move |body| {
                let body = std::str::from_utf8(body).unwrap();
                if body.contains("Agent lead sent a message: Wait here") {
                    child_called.notify_one();
                    let mut reply = MockReply::sse(sse_text_reply("Unexpectedly completed"));
                    reply.delay = SCENARIO_TIMEOUT * 2;
                    Some(reply)
                } else if body.contains("started subagent agent-1") {
                    Some(MockReply::sse(sse_text_reply("Parent awaiting the child")))
                } else {
                    Some(MockReply::sse(sse_tool_calls(&[(
                        "start",
                        "subagent",
                        json!({"description":"Wait in the fixture","prompt":"Wait here"}),
                    )])))
                }
            }
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let cwd = scratch.path().join("workspace");
    let mut process = dsh_rs(scratch.path())
        .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = process.stdin.take().unwrap();
    let mut reader = BufReader::new(process.stdout.take().unwrap());
    let mut events = Vec::new();
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({
                "cwd":cwd.to_string_lossy().replace('\\', "/"),
                "provider":"deepseek-official","model":"deepseek-flash",
            }),
        ),
        (
            2,
            "session/prompt",
            json!({
                "sessionId":"parent","contentBlocks":[{"type":"text","text":"Start a child"}],
            }),
        ),
    ] {
        send_sdk_request(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await;
        let result = read_until_response(&mut reader, &mut events, id).await;
        assert!(result["error"].is_null(), "{method}: {result}");
    }
    tokio::time::timeout(SCENARIO_TIMEOUT, child_called.notified())
        .await
        .expect("child makes a model call");
    send_sdk_request(
        &mut writer,
        json!({"jsonrpc":"2.0","id":3,"method":"shutdown"}),
    )
    .await;
    let response = read_until_response(&mut reader, &mut events, 3).await;
    assert_eq!(response["result"], json!({}));
    assert!(events.iter().any(|row| row["method"] == "subagent.finished"
        && row["params"]["parentSessionId"] == "parent"
        && row["params"]["stopReason"] == "aborted"));
    let status = tokio::time::timeout(SCENARIO_TIMEOUT, process.wait())
        .await
        .expect("the SDK shuts down before the child model response")
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn sdk_steers_a_live_child_and_continues_the_same_journal_after_restart() {
    let child_release = Arc::new(tokio::sync::Notify::new());
    let mock = MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let reply = if messages.contains("Agent lead sent a message: Initial delegated task") {
                if messages.contains("Agent lead sent a message: Continue saved work") {
                    assert!(messages.contains("Evidence from the first activation"));
                    assert!(
                        request["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .all(|tool| !matches!(
                                tool["name"].as_str(),
                                Some("write" | "edit" | "subagent")
                            ))
                    );
                    if messages.contains("message delivered to agent lead") {
                        sse_text_reply("Evidence from the restored activation")
                    } else if messages.contains("preserved nested access") {
                        sse_tool_calls(&[(
                            "reply_to_lead",
                            "send_message",
                            json!({
                                "agent":"lead","message":"The original child has resumed",
                            }),
                        )])
                    } else {
                        sse_tool_calls(&[(
                            "read_after_restart",
                            "read",
                            json!({"file_path":"marker.txt"}),
                        )])
                    }
                } else if messages.contains("Agent lead sent a message: Apply live steering") {
                    sse_text_reply("Evidence from the first activation")
                } else {
                    return Some(MockReply {
                        release: Some(Arc::clone(&child_release)),
                        ..MockReply::sse(sse_text_reply("Initial step before steering"))
                    });
                }
            } else if messages.contains("Resume subagent fixture") {
                if messages.contains("Evidence from the restored activation") {
                    sse_text_reply("Parent received restored evidence")
                } else if messages.contains("message delivered to agent reviewer")
                    && messages.contains("\"tool_use_id\":\"continue_child\"")
                {
                    assert_eq!(
                        provider_tool_result(&request, "foreign_child")["is_error"],
                        true
                    );
                    assert_eq!(
                        provider_tool_result(&request, "send_to_self")["is_error"],
                        true
                    );
                    sse_text_reply("Parent waiting for restored child")
                } else {
                    sse_tool_calls(&[
                        (
                            "foreign_child",
                            "send_message",
                            json!({"agent":"foreign","message":"Must be refused"}),
                        ),
                        (
                            "send_to_self",
                            "send_message",
                            json!({"agent":"lead","message":"Must be refused"}),
                        ),
                        (
                            "continue_child",
                            "send_message",
                            json!({"agent":"reviewer","message":"Continue saved work"}),
                        ),
                    ])
                }
            } else if messages.contains("Evidence from the first activation") {
                sse_text_reply("Parent received initial evidence")
            } else if messages.contains("message delivered to agent reviewer") {
                child_release.notify_one();
                sse_text_reply("Parent waiting for live child")
            } else if messages.contains("started subagent reviewer") {
                sse_tool_calls(&[(
                    "steer_child",
                    "send_message",
                    json!({
                        "agent":"reviewer","message":"Apply live steering",
                    }),
                )])
            } else {
                sse_tool_calls(&[(
                    "start_child",
                    "subagent",
                    json!({
                        "name":"reviewer","description":"Resume the same fixture",
                        "prompt":"Initial delegated task","cwd":"nested",
                    }),
                )])
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{text}\npermission_mode = \"read-only\"\n"),
    )
    .unwrap();
    let nested = scratch.path().join("workspace/nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("marker.txt"), "preserved nested access").unwrap();
    let first = run_sdk_turn(
        scratch.path(),
        &config,
        "parent",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Start subagent fixture"}]),
    )
    .await;
    let first_started = first
        .iter()
        .find(|row| row["method"] == "subagent.started")
        .unwrap();
    let child_id = first_started["params"]["childSessionId"].as_str().unwrap();
    let project = std::fs::read_dir(scratch.path().join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("--")
        })
        .expect("workspace journal directory");
    let child_path = project.join(child_id).join("session.v4.jsonl");
    let old_child = std::fs::read_to_string(&child_path).unwrap();
    let first_journal = json_lines(&old_child);
    assert_eq!(
        first_journal
            .iter()
            .filter(|row| row["type"] == "turn/start")
            .count(),
        1
    );
    assert!(old_child.contains("Evidence from the first activation"));
    let header = &first_journal[0];

    // A forged catalog edge does not confer authority to claim another root's child.
    let foreign_dir = project.join("foreign-child");
    std::fs::create_dir(&foreign_dir).unwrap();
    let mut foreign_header = header.clone();
    foreign_header["id"] = json!("foreign-child");
    foreign_header["parentSession"] = json!("another-root");
    let foreign = format!(
        "{foreign_header}\n{}",
        old_child.split_once('\n').unwrap().1
    );
    let foreign_path = foreign_dir.join("session.v4.jsonl");
    std::fs::write(&foreign_path, &foreign).unwrap();
    let root_path = project.join("parent/session.v4.jsonl");
    let old_parent = std::fs::read_to_string(&root_path).unwrap();
    let last = json_lines(&old_parent).pop().unwrap();
    let edge = json!({
        "type":"subagent/catalog","seq":last["seq"].as_u64().unwrap() + 1,
        "time":last["time"],"data":{
            "version":3,"mode":"continuable","childId":"foreign-child",
            "childCreatedAt":foreign_header["createdAt"],"label":"Other root's child","name":"foreign",
        },
    });
    std::fs::write(&root_path, format!("{old_parent}{edge}\n")).unwrap();

    let second = run_sdk_turn(
        scratch.path(),
        &config,
        "parent",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Resume subagent fixture"}]),
    )
    .await;
    let started: Vec<_> = second
        .iter()
        .filter(|row| row["method"] == "subagent.started")
        .collect();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["params"]["childSessionId"], child_id);
    let finished = second
        .iter()
        .find(|row| row["method"] == "subagent.finished")
        .unwrap();
    assert_eq!(finished["params"]["status"], "ok");
    assert_eq!(finished["params"]["childSessionId"], child_id);
    assert_eq!(
        finished["params"]["lastAssistantMessage"][0]["text"],
        "Evidence from the restored activation"
    );
    let new_parent = std::fs::read_to_string(&root_path).unwrap();
    assert!(new_parent.contains("Parent received restored evidence"));
    assert!(new_parent.contains("Agent reviewer sent a message: The original child has resumed"));
    let new_child = std::fs::read_to_string(&child_path).unwrap();
    assert!(new_child.starts_with(&old_child));
    let continuation = &new_child[old_child.len()..];
    assert!(continuation.contains("Agent lead sent a message: Continue saved work"));
    assert!(
        json_lines(continuation)
            .iter()
            .any(|row| row["type"] == "turn/start" && row["data"]["turn"] == 2)
    );
    assert!(!continuation.contains("workspace-root/change"));
    assert_eq!(std::fs::read_to_string(foreign_path).unwrap(), foreign);
    let delivery_requests = mock.recorded();
    let resumed = delivery_requests
        .iter()
        .find(|(_, request)| {
            request["messages"]
                .to_string()
                .contains("\"tool_use_id\":\"continue_child\"")
        })
        .unwrap();
    assert_eq!(
        provider_tool_result(&resumed.1, "foreign_child")["is_error"],
        true
    );
    assert_eq!(
        provider_tool_result(&resumed.1, "send_to_self")["is_error"],
        true
    );
}

#[tokio::test]
async fn sdk_interrupts_a_local_child_and_waits_for_its_settlement_notice() {
    let child_started = Arc::new(tokio::sync::Notify::new());
    let mock = MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let reply = if messages.contains("Agent lead sent a message: Wait for an interrupt") {
                child_started.notify_one();
                return Some(MockReply {
                    delay: SCENARIO_TIMEOUT * 2,
                    ..MockReply::sse(sse_text_reply("Unexpectedly completed"))
                });
            } else if messages.contains("was stopped before it finished") {
                let result = provider_tool_result(&request, "await_notice");
                assert_eq!(result["content"][0]["text"], r#"{"timedOut":false}"#);
                sse_text_reply("Parent observed the interruption")
            } else if messages.contains("started subagent reviewer") {
                return Some(MockReply {
                    release: Some(Arc::clone(&child_started)),
                    ..MockReply::sse(sse_tool_calls(&[
                        ("interrupt", "interrupt_agent", json!({"agent":"reviewer"})),
                        ("await_notice", "wait_agent", json!({"timeout_ms":10000})),
                    ]))
                });
            } else {
                sse_tool_calls(&[(
                    "spawn",
                    "subagent",
                    json!({
                        "name":"reviewer","description":"An interruptible fixture",
                        "prompt":"Wait for an interrupt",
                    }),
                )])
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let events = run_sdk_turn(
        scratch.path(),
        &config,
        "parent",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Start interruptible fixture"}]),
    )
    .await;
    let finish = events
        .iter()
        .find(|row| row["method"] == "subagent.finished")
        .unwrap();
    let child_id = &finish["params"]["childSessionId"];
    assert_eq!(finish["params"]["stopReason"], "aborted");
    let stopped = events
        .iter()
        .find(|row| {
            row["method"] == "session.event"
                && &row["params"]["sessionId"] == child_id
                && row["params"]["event"]["type"] == "turn/end"
        })
        .unwrap();
    assert_eq!(
        stopped["params"]["event"]["data"]["reason"],
        json!({
            "kind":"aborted","reason":{"kind":"parent"},
        })
    );
    assert!(events.iter().any(|row| row["method"] == "session.event"
        && row["params"]["sessionId"] == "parent"
        && row.to_string().contains("Parent observed the interruption")));
}

#[tokio::test]
async fn sdk_repairs_a_crashed_child_and_delivers_one_notice_without_running_its_tool_again() {
    let mock = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let reply = if messages.contains("Agent lead sent a message: Wait in the child process")
            {
                sse_tool_calls(&[("in_flight", "wait_agent", json!({"timeout_ms":3600000}))])
            } else if messages.contains("Inspect the recovered delegation") {
                assert!(messages.contains("Background subagent worker was interrupted"));
                sse_text_reply("Parent inspected the repaired child")
            } else if messages.contains("started subagent worker") {
                sse_text_reply("Parent waiting for the worker")
            } else {
                sse_tool_calls(&[(
                    "spawn",
                    "subagent",
                    json!({
                        "name":"worker","description":"An in-flight child",
                        "prompt":"Wait in the child process",
                    }),
                )])
            };
            Some(MockReply::sse(reply))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let mut process = dsh_rs(scratch.path())
        .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = process.stdin.take().unwrap();
    let mut reader = BufReader::new(process.stdout.take().unwrap());
    let mut events = Vec::new();
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({
                "cwd":scratch.path().join("workspace").to_string_lossy().replace('\\', "/"),
                "provider":"deepseek-official","model":"deepseek-flash",
            }),
        ),
        (
            2,
            "session/prompt",
            json!({
                "sessionId":"parent","contentBlocks":[{"type":"text","text":"Start the in-flight child"}],
            }),
        ),
    ] {
        send_sdk_request(
            &mut writer,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await;
        let result = read_until_response(&mut reader, &mut events, id).await;
        assert!(result["error"].is_null(), "{method}: {result}");
    }
    let mut buffered = events.into_iter();
    let child_id = loop {
        let frame = match buffered.next() {
            Some(frame) => frame,
            None => read_sdk_frame(&mut reader).await,
        };
        if frame["method"] == "session.event"
            && frame["params"]["sessionId"] != "parent"
            && frame["params"]["event"]["type"] == "tool/call"
            && frame["params"]["event"].to_string().contains("in_flight")
        {
            break frame["params"]["sessionId"].as_str().unwrap().to_owned();
        }
    };
    process.kill().await.unwrap();
    drop((writer, reader));
    let project = std::fs::read_dir(scratch.path().join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("--")
        })
        .expect("workspace journal directory");
    let child_path = project.join(&child_id).join("session.v4.jsonl");
    let child_before = std::fs::read_to_string(&child_path).unwrap();
    assert!(
        !json_lines(&child_before)
            .iter()
            .any(|row| row["type"] == "turn/end")
    );
    let root_path = project.join("parent/session.v4.jsonl");
    let prompt = json!([{"type":"text","text":"Inspect the recovered delegation"}]);
    let mut recovered_child = None;
    for attempt in 0..2 {
        let restored = run_sdk_turn(
            scratch.path(),
            &config,
            "parent",
            true,
            "e2e-test-key",
            prompt.clone(),
        )
        .await;
        let results: Vec<_> = restored
            .iter()
            .filter(|row| row["method"] == "subagent.finished")
            .collect();
        assert_eq!(results.len(), usize::from(attempt == 0));
        if let Some(result) = results.first() {
            assert_eq!(result["params"]["childSessionId"], child_id);
            assert_eq!(result["params"]["stopReason"], "error");
        }
        let after = std::fs::read_to_string(&child_path).unwrap();
        assert!(after.starts_with(&child_before));
        let repair = json_lines(&after[child_before.len()..]);
        assert_eq!(
            repair
                .iter()
                .filter(|row| row["type"] == "tool/result"
                    && row.to_string().contains("TOOL_OUTCOME_UNKNOWN"))
                .count(),
            1
        );
        assert_eq!(
            repair.last().unwrap()["data"]["reason"]["kind"],
            "interrupted"
        );
        if let Some(ref previous) = recovered_child {
            assert_eq!(&after, previous);
        }
        recovered_child = Some(after);
        let rows = json_lines(&std::fs::read_to_string(&root_path).unwrap());
        assert_eq!(
            rows.iter()
                .filter(|row| {
                    row["type"] == "agent/inbox/spliced"
                        && row["data"]["inserted"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|message| {
                                message["source"]["kind"] == "subagent-settled"
                                    && message["source"]["senderSessionId"] == child_id
                            })
                })
                .count(),
            1
        );
    }
    assert_eq!(
        mock.recorded()
            .iter()
            .filter(|(_, req)| req["messages"]
                .to_string()
                .contains("Agent lead sent a message: Wait in the child process"))
            .count(),
        1
    );
}

#[tokio::test]
async fn sdk_recovers_a_saved_result_and_dispatches_only_the_child_that_never_started() {
    let mock = MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].to_string();
            let reply = if messages.contains("Agent lead sent a message: Safe queued launch") {
                "Queued child ran once"
            } else {
                assert!(messages.contains("Previously committed child answer"));
                "Parent saw the recovered answer"
            };
            Some(MockReply::sse(sse_text_reply(reply)))
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let config = write_config(scratch.path(), &mock.base_url());
    let project = scratch.path().join("sessions/project");
    let cwd = scratch.path().join("workspace").canonicalize().unwrap();
    let root = json!({"type":"session","version":4,"id":"parent","createdAt":10,
        "cwd":cwd,"isSeeded":false,"delegationDepth":0});
    let mut parent = format!("{root}\n");
    let mut saved_child = None;
    for (index, name) in ["finished-child", "queued-child"].into_iter().enumerate() {
        let edge = json!({"type":"subagent/catalog","seq":index,"time":11,"data":{
            "version":3,"childId":name,"childCreatedAt":10,"mode":"continuable","name":name,"label":name,
        }});
        parent.push_str(&format!("{edge}\n"));
        let header = json!({"type":"session","version":4,"id":name,"createdAt":10,"cwd":cwd,
            "parentSession":"parent","isSeeded":false,"origin":"subagent","delegationDepth":1});
        let descriptor = json!({"type":"subagent/descriptor","seq":0,"time":11,"data":{
            "version":3,"mode":"continuable","provider":"spawn","label":name,
            "agentProvider":"deepseek-official","agentModel":"deepseek-flash",
        }});
        let activation = json!({"type":"agent/inbox/spliced","seq":1,"time":12,"data":{
            "target":"next-turn","start":0,"inserted":[{
                "role":"user","id":format!("activation-{name}"),
                "source":{"kind":"agent-message","form":"relay","senderSessionId":"parent","activation":true},
                "content":[{"type":"text","text":"Agent lead sent a message: Safe queued launch"}],
            }],
        }});
        let mut journal = format!("{header}\n{descriptor}\n{activation}\n");
        if name == "finished-child" {
            let start = json!({"type":"turn/start","seq":2,"time":13,"data":{"turn":1}});
            let response = json!({"type":"assistant/message","seq":3,"time":14,"surfaceOp":"append",
                "data":{"turn":1,"step":1,"stream":[],"message":{
                    "role":"assistant","id":"saved","source":{
                        "kind":"model","provider":"deepseek-official","model":"deepseek-flash",
                    },
                    "content":[{"type":"text","text":"Previously committed child answer"}],
                }},
            });
            let end = json!({"type":"turn/end","seq":4,"time":15,"data":{
                "turn":1,"reason":{"kind":"completed"},
            }});
            journal.push_str(&format!("{start}\n{response}\n{end}\n"));
            saved_child = Some(journal.clone());
        }
        let directory = project.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.v4.jsonl"), journal).unwrap();
    }
    let directory = project.join("parent");
    std::fs::create_dir_all(&directory).unwrap();
    let root_path = directory.join("session.v4.jsonl");
    std::fs::write(&root_path, parent).unwrap();

    for attempt in 0..2 {
        let restored = run_sdk_turn(
            scratch.path(),
            &config,
            "parent",
            true,
            "e2e-test-key",
            json!([{"type":"text","text":"Inspect recovery receipts"}]),
        )
        .await;
        let resumed: Vec<_> = restored
            .iter()
            .filter(|row| row["method"] == "subagent.started")
            .collect();
        assert_eq!(resumed.len(), usize::from(attempt == 0));
        if let Some(row) = resumed.first() {
            assert_eq!(row["params"]["childSessionId"], "queued-child");
        }
    }
    let saved = std::fs::read_to_string(project.join("finished-child/session.v4.jsonl")).unwrap();
    assert_eq!(Some(saved), saved_child);
    let root_rows = json_lines(&std::fs::read_to_string(root_path).unwrap());
    let result_messages: Vec<_> = root_rows
        .iter()
        .filter(|row| row["type"] == "agent/inbox/spliced")
        .flat_map(|row| row["data"]["inserted"].as_array().unwrap())
        .filter(|message| message["source"]["kind"] == "subagent-settled")
        .collect();
    assert_eq!(result_messages.len(), 2);
    for (id, expected) in [
        ("finished-child", "Previously committed child answer"),
        ("queued-child", "Queued child ran once"),
    ] {
        let result = result_messages
            .iter()
            .find(|row| row["source"]["senderSessionId"] == id)
            .unwrap();
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
    let model_calls = mock.recorded();
    assert_eq!(
        model_calls
            .iter()
            .filter(|(_, req)| req["messages"]
                .to_string()
                .contains("Agent lead sent a message: Safe queued launch"))
            .count(),
        1
    );
}

#[tokio::test]
async fn fleet_waits_for_delegation_and_stopping_one_profile_keeps_the_other_child_running() {
    let release_a = Arc::new(tokio::sync::Notify::new());
    let mock = MockLlm::with_responder(
        Arc::new({
            let release_a = Arc::clone(&release_a);
            move |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let messages = request["messages"].to_string();
                let reply = if messages.contains("Agent lead sent a message: Work in profile A") {
                    return Some(MockReply {
                        release: Some(Arc::clone(&release_a)),
                        ..MockReply::sse(sse_text_reply("Delegated result for profile A"))
                    });
                } else if messages.contains("Agent lead sent a message: Work in profile B") {
                    return Some(MockReply {
                        delay: SCENARIO_TIMEOUT * 2,
                        ..MockReply::sse(sse_text_reply("Unexpected finished result for profile B"))
                    });
                } else if messages.contains("Delegated result for profile A") {
                    sse_text_reply("Fleet parent used the delegated result")
                } else if messages.contains("started subagent worker") {
                    sse_text_reply("Fleet parent waiting for its child")
                } else {
                    let input = if messages.contains("Run profile A") {
                        "Work in profile A"
                    } else {
                        assert!(messages.contains("Run profile B"));
                        "Work in profile B"
                    };
                    sse_tool_calls(&[("spawn", "subagent", json!({
                        "name":"worker","description":"An independent profile worker","prompt":input,
                    }))])
                };
                Some(MockReply::sse(reply))
            }
        }),
        Vec::new(),
    )
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let a_home = scratch.path().join("a");
    let b_home = scratch.path().join("b");
    let a_config = fleet_config(&a_home, &mock, "developer", REVISION_A);
    let b_config = fleet_config(&b_home, &mock, "analyst", REVISION_A);
    let mut a = FleetProcess::start(&a_home, &a_config).await;
    let b = FleetProcess::start(&b_home, &b_config).await;
    let body_a = r#"{"session_id":"fixture/delegation","input":"Run profile A"}"#;
    let body_b = r#"{"session_id":"fixture/delegation","input":"Run profile B"}"#;
    let (a_reply, b_reply) = tokio::join!(
        a.submit("/v1/runs", "delegated", REVISION_A, body_a).send(),
        b.submit("/v1/runs", "delegated", REVISION_A, body_b).send(),
    );
    let a_id = fleet_run_id(a_reply.unwrap()).await;
    let b_id = fleet_run_id(b_reply.unwrap()).await;
    let a_path = format!("/v1/runs/{a_id}");
    let b_path = format!("/v1/runs/{b_id}");
    assert_ne!(a_id, b_id);
    let waiting = |run: &Value| run["output"] == "Fleet parent waiting for its child";
    let (a_running, b_running) = tokio::join!(
        a.snapshot_until(&a_path, waiting),
        b.snapshot_until(&b_path, waiting),
    );
    assert_eq!(a_running["status"], "running");
    assert_eq!(b_running["status"], "running");
    assert_eq!(
        b.request(reqwest::Method::GET, &a_path)
            .send()
            .await
            .unwrap()
            .status(),
        404,
    );
    let stopping = format!("{b_path}/stop");
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        while !mock.recorded().iter().any(|(_, msg)| {
            msg["messages"]
                .to_string()
                .contains("Agent lead sent a message: Work in profile B")
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("profile B child is running");
    assert_eq!(
        b.request(reqwest::Method::POST, &stopping)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["status"],
        "cancelled",
    );
    let journal_dir = std::fs::read_dir(b_home.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join(&b_id).is_dir())
        .unwrap();
    let root = json_lines(
        &std::fs::read_to_string(journal_dir.join(&b_id).join("session.v4.jsonl")).unwrap(),
    );
    let child_id = root
        .iter()
        .find(|row| row["type"] == "subagent/catalog")
        .unwrap()["data"]["childId"]
        .as_str()
        .unwrap();
    let child = json_lines(
        &std::fs::read_to_string(journal_dir.join(child_id).join("session.v4.jsonl")).unwrap(),
    );
    assert!(child.iter().any(|row| row["type"] == "turn/end"
        && row["data"]["reason"] == json!({"kind":"aborted","reason":{"kind":"parent"}})));
    assert_eq!(
        a.snapshot_until(&a_path, waiting).await["status"],
        "running"
    );

    release_a.notify_one();
    let finished = a
        .snapshot_until(&a_path, |run| run["status"] == "completed")
        .await;
    assert_eq!(finished["output"], "Fleet parent used the delegated result");
    let events_path = format!("{a_path}/events");
    let first = a
        .request(reqwest::Method::GET, &events_path)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let frames = fleet_frames(&first);
    assert_eq!(
        frames
            .iter()
            .filter(|(_, row)| row["event"] == "run.completed")
            .count(),
        1
    );
    assert_eq!(
        frames.last().unwrap().1["output"],
        "Fleet parent used the delegated result"
    );
    a.kill().await;
    let after_restart = FleetProcess::start(&a_home, &a_config).await;
    let replay = after_restart
        .submit("/v1/runs/lookup", "delegated", REVISION_A, body_a)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(replay["run_id"], a_id);
    assert_eq!(replay["status"], "completed");
    let remainder = after_restart
        .request(reqwest::Method::GET, &events_path)
        .header("Last-Event-ID", frames[1].0.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(fleet_frames(&remainder), frames[2..]);
    assert_eq!(
        mock.recorded()
            .iter()
            .filter(|(_, req)| req["messages"]
                .to_string()
                .contains("Agent lead sent a message: Work in profile A"))
            .count(),
        1
    );
}

#[cfg(target_os = "linux")]
mod ssh_workspace {
    use super::*;

    pub(super) fn remote_config(dir: &Path, base: &str, mode: &str) -> (PathBuf, String) {
        let config = write_config(dir, base);
        std::fs::write(
            dir.join("workspace/marker.txt"),
            "local content must not leak",
        )
        .unwrap();
        let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let helper = std::env::var("DSH_SSH_TEST_HELPER").unwrap();
        let hash = std::env::var("DSH_SSH_TEST_HASH").unwrap();
        let workspace = format!("{fixture}/workspace");
        let body = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!(
            "{body}\n[ssh]\nhost = \"fixture\"\nopenSshConfig = {}\nhelper = {}\nhelperHash = {}\nworkspace = {}\nprocessMode = \"{mode}\"\n",
            json!(format!("{fixture}/ssh_config")), json!(helper), json!(hash), json!(workspace),
        )).unwrap();
        (config, workspace)
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_headless_runs_file_tools_and_reopens_the_same_environment() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[
                ("remote_read", "read", json!({"file_path":"marker.txt"})),
                (
                    "remote_write",
                    "write",
                    json!({"file_path":"cli-remote.txt","content":"remote written state\n"}),
                ),
            ]),
            sse_text_reply("Remote headless turn completed"),
            sse_tool_calls(&[(
                "remote_edit",
                "edit",
                json!({"file_path":"cli-remote.txt","old_string":"written","new_string":"edited"}),
            )]),
            sse_tool_calls(&[
                ("remote_glob", "glob", json!({"pattern":"cli-remote.txt"})),
                (
                    "remote_grep",
                    "grep",
                    json!({"pattern":"remote edited state","path":"cli-remote.txt"}),
                ),
                ("escape_read", "read", json!({"file_path":"../outside.txt"})),
            ]),
            sse_text_reply("Remote headless session resumed"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "workspace-write");
        let args = [
            "--profile",
            "headless",
            "--json",
            "--config",
            config.to_str().unwrap(),
        ];
        let first = run_dsh_rs(scratch.path(), &[&args[..], &["Read and write"]].concat()).await;
        assert_eq!(first.status, 0, "{}\n{}", first.stdout, first.stderr);
        let lines = json_lines(&first.stdout);
        let session = lines[0]["sessionId"].as_str().unwrap();
        assert_eq!(lines[0]["cwd"], remote);
        let store = scratch.path().join("sessions");
        let before = session_log_lines(&store);
        assert_eq!(before[0]["cwd"], remote);
        assert_eq!(before[1]["type"], "workspace-root/change");
        assert_eq!(before[1]["data"]["environment"]["id"], "ssh:fixture");
        assert_eq!(before[2]["data"]["mode"], "workspace-write");

        let second = run_dsh_rs(
            scratch.path(),
            &[&args[..], &["--session-id", session, "Continue"]].concat(),
        )
        .await;
        assert_eq!(second.status, 0, "{}\n{}", second.stdout, second.stderr);
        let after = session_log_lines(&store);
        assert!(after.starts_with(&before));
        assert_eq!(
            std::fs::read_to_string(Path::new(&remote).join("cli-remote.txt")).unwrap(),
            "remote edited state\n"
        );
        assert!(!scratch.path().join("workspace/cli-remote.txt").exists());

        let requests = mock.recorded();
        let tools = requests[0].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tools,
            [
                "subagent",
                "list_agents",
                "send_message",
                "wait_agent",
                "interrupt_agent",
                "read",
                "write",
                "edit",
                "glob",
                "grep",
                "read_image",
                "skill",
                "todo_write",
            ]
        );
        let content = |request: usize, call: &str| {
            provider_tool_result(&requests[request].1, call).to_string()
        };
        assert!(content(1, "remote_read").contains("lexical marker"));
        assert!(!content(1, "remote_read").contains("must not leak"));
        assert!(content(4, "remote_glob").contains("cli-remote.txt"));
        assert!(content(4, "remote_grep").contains("remote edited state"));
        assert!(!content(4, "escape_read").contains("outside fixture"));
        assert_eq!(
            provider_tool_result(&requests[4].1, "escape_read")["is_error"],
            true
        );

        let plain = scratch.path().join("local.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&plain, text.split("[ssh]").next().unwrap()).unwrap();
        let wrong = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--config",
                plain.to_str().unwrap(),
                "--session-id",
                session,
                "Reject local adoption",
            ],
        )
        .await;
        assert_ne!(wrong.status, 0);
        assert!(
            wrong
                .stderr
                .contains("requires a remote working environment"),
            "{}",
            wrong.stderr
        );
        assert_eq!(session_log_lines(&store), after);
        assert_eq!(mock.recorded().len(), 5);
    }

    pub(super) async fn sdk_remote(
        root: &Path,
        config: &Path,
        cwd: &str,
        calls: Vec<(&str, Value)>,
    ) -> (Vec<Value>, Vec<Value>) {
        let mut child = dsh_rs(root)
            .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut lines = Vec::new();
        let mut replies = Vec::new();
        let initialize = (
            "initialize",
            json!({"cwd":cwd,"provider":"deepseek-official","model":"deepseek-flash"}),
        );
        for (index, (method, params)) in std::iter::once(initialize)
            .chain(calls)
            .chain(std::iter::once(("shutdown", json!({}))))
            .enumerate()
        {
            let id = (index + 1) as i64;
            send_sdk_request(
                &mut stdin,
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            )
            .await;
            let response = read_until_response(&mut stdout, &mut lines, id).await;
            replies.push(response);
        }
        let status = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        (replies, lines)
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_sdk_preserves_cwd_and_read_only_policy_after_restart() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[
                ("sdk_remote_read", "read", json!({"file_path":"marker.txt"})),
                (
                    "sdk_remote_image",
                    "read_image",
                    json!({"file_path":"ssh-sdk-pixel"}),
                ),
                (
                    "sdk_outside_image",
                    "read_image",
                    json!({"file_path":"../../ssh-sdk-outside.png"}),
                ),
                (
                    "sdk_escaped_image",
                    "read_image",
                    json!({"file_path":"ssh-sdk-outside.png"}),
                ),
                (
                    "sdk_remote_write",
                    "write",
                    json!({"file_path":"must-not-write.txt","content":"denied"}),
                ),
            ]),
            sse_text_reply("Read over SSH"),
            sse_tool_calls(&[(
                "sdk_resumed_read",
                "read",
                json!({"file_path":"marker.txt"}),
            )]),
            sse_text_reply("Read again after restart"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "read-only");
        let cwd = format!("{remote}/branch");
        let remote_image = Path::new(&cwd).join("ssh-sdk-pixel");
        let remote_link = Path::new(&cwd).join("ssh-sdk-outside.png");
        let fixture = Path::new(&remote).parent().unwrap();
        let outside_image = fixture.join("ssh-sdk-outside.png");
        let png = STANDARD.decode(MINIMAL_RED_PNG).unwrap();
        std::fs::write(&remote_image, &png).unwrap();
        std::fs::write(&outside_image, &png).unwrap();
        std::os::unix::fs::symlink(&outside_image, &remote_link).unwrap();
        let id = "sdk-remote-workspace";
        let prompt = json!({"sessionId":id,"contentBlocks":[{"type":"text","text":"read the selected directory"}]});
        let (first, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                (
                    "session/working-directory/set",
                    json!({"sessionId":id,"path":"link/.."}),
                ),
                ("session/prompt", prompt.clone()),
                ("session/wait", json!({"sessionId":id})),
            ],
        )
        .await;
        assert!(
            first.iter().all(|reply| reply["error"].is_null()),
            "{first:?}"
        );
        assert_eq!(first[1]["result"]["cwd"], cwd);
        let before = session_log_lines(&scratch.path().join("sessions"));
        assert_eq!(before[2]["data"]["mode"], "read-only");
        assert!(
            before
                .iter()
                .any(|event| event["type"] == "workspace-root/change"
                    && event["data"]["environment"]["cwd"] == cwd)
        );
        let image = before
            .iter()
            .find(|row| {
                row["type"] == "tool/result"
                    && row["data"]["message"]["toolCallId"] == "sdk_remote_image"
            })
            .unwrap();
        assert_eq!(
            image["data"]["meta"]["path"],
            format!("{cwd}/ssh-sdk-pixel")
        );
        let reference =
            serde_json::from_value(image["data"]["message"]["content"][1]["attachment"].clone())
                .unwrap();
        let store =
            dsh_attachment::AttachmentStore::under_catalog(&scratch.path().join("sessions"));
        assert_eq!(store.load(&reference).await.unwrap(), png);
        std::fs::remove_file(remote_image).unwrap();
        std::fs::remove_file(remote_link).unwrap();
        std::fs::remove_file(outside_image).unwrap();

        let (second, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                ("session/resume", json!({"sessionId":id})),
                ("session/working-directory/get", json!({"sessionId":id})),
                ("session/prompt", prompt),
                ("session/wait", json!({"sessionId":id})),
            ],
        )
        .await;
        assert!(
            second.iter().all(|reply| reply["error"].is_null()),
            "{second:?}"
        );
        assert_eq!(second[2]["result"]["cwd"], cwd);
        assert!(session_log_lines(&scratch.path().join("sessions")).starts_with(&before));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 4);
        for request in [&requests[0].1, &requests[2].1] {
            let names = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                names,
                [
                    "subagent",
                    "list_agents",
                    "send_message",
                    "wait_agent",
                    "interrupt_agent",
                    "read",
                    "glob",
                    "grep",
                    "read_image",
                    "skill",
                    "ask_user_question",
                    "get_goal",
                    "create_goal",
                    "update_goal",
                    "todo_write",
                ]
            );
        }
        assert!(
            provider_tool_result(&requests[1].1, "sdk_remote_read")
                .to_string()
                .contains("physical remote path")
        );
        assert_eq!(
            provider_tool_result(&requests[1].1, "sdk_remote_write")["is_error"],
            true
        );
        for id in ["sdk_outside_image", "sdk_escaped_image"] {
            let result = provider_tool_result(&requests[1].1, id);
            assert_eq!(result["is_error"], true);
            assert!(!result.to_string().contains(MINIMAL_RED_PNG));
        }
        for request in [&requests[1].1, &requests[3].1] {
            assert_eq!(
                provider_tool_result(request, "sdk_remote_image")["content"][1]["source"],
                json!({"type":"base64","media_type":"image/png","data":MINIMAL_RED_PNG})
            );
        }
        assert!(
            provider_tool_result(&requests[3].1, "sdk_resumed_read")
                .to_string()
                .contains("physical remote path")
        );
        assert!(!Path::new(&cwd).join("must-not-write.txt").exists());

        let content = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, content.replace("read-only", "danger-full-access")).unwrap();
        let (wider, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![("session/resume", json!({"sessionId":id}))],
        )
        .await;
        assert!(
            wider[1]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("sandbox mode differs"),
            "{wider:?}"
        );
        assert_eq!(mock.recorded().len(), 4);
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_subagents_keep_remote_access_across_cli_and_sdk_restart() {
        let mock = MockLlm::with_responder(
            Arc::new(|body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let messages = request["messages"].to_string();
                let reply =
                    if messages.contains("Agent lead sent a message: Inspect remote fixture") {
                        let resumed =
                            messages.contains("Agent lead sent a message: Reopen remote fixture");
                        let call = if resumed {
                            "child_read_again"
                        } else {
                            "child_read"
                        };
                        if messages.contains(&format!("\"tool_use_id\":\"{call}\"")) {
                            sse_text_reply(if resumed {
                                "Restored remote evidence"
                            } else {
                                "Initial remote evidence"
                            })
                        } else {
                            sse_tool_calls(&[(call, "read", json!({"file_path":"marker.txt"}))])
                        }
                    } else if messages.contains("Resume root SSH fixture") {
                        if messages.contains("Restored remote evidence") {
                            sse_text_reply("Parent received restored SSH evidence")
                        } else if messages.contains("message delivered to agent reviewer") {
                            sse_text_reply("Parent waiting for the restored SSH child")
                        } else {
                            sse_tool_calls(&[(
                                "continue_ssh_child",
                                "send_message",
                                json!({"agent":"reviewer","message":"Reopen remote fixture"}),
                            )])
                        }
                    } else if messages.contains("Initial remote evidence") {
                        sse_text_reply("Parent received initial SSH evidence")
                    } else if messages.contains("started subagent reviewer") {
                        sse_text_reply("Parent waiting for the SSH child")
                    } else {
                        sse_tool_calls(&[
                            (
                                "start_ssh_child",
                                "subagent",
                                json!({
                                    "name":"reviewer","description":"Read the remote fixture",
                                    "prompt":"Inspect remote fixture","cwd":"link/..",
                                }),
                            ),
                            (
                                "refuse_ssh_escape",
                                "subagent",
                                json!({
                                    "name":"outside","description":"Check the workspace boundary",
                                    "prompt":"Read fixture data","cwd":"..",
                                }),
                            ),
                        ])
                    };
                Some(MockReply::sse(reply))
            }),
            Vec::new(),
        )
        .await;
        for profile in ["headless", "sdk"] {
            let scratch = tempfile::tempdir().unwrap();
            let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "read-only");
            let args = [
                "--profile",
                profile,
                "--json",
                "--config",
                config.to_str().unwrap(),
            ];
            let sdk_turn = |id: &str, message: &str| {
                [
                    (
                        "session/prompt",
                        json!({"sessionId":id,"contentBlocks":[{"type":"text","text":message}]}),
                    ),
                    ("session/wait", json!({"sessionId":id})),
                ]
            };
            let root_id = if profile == "sdk" {
                let id = "ssh-parent";
                let (replies, events) = sdk_remote(
                    scratch.path(),
                    &config,
                    &remote,
                    sdk_turn(id, "Start root SSH fixture").into(),
                )
                .await;
                assert!(
                    replies.iter().all(|reply| reply["error"].is_null()),
                    "{replies:?}"
                );
                assert!(
                    events
                        .iter()
                        .any(|event| event["method"] == "subagent.started")
                );
                id.to_owned()
            } else {
                let first = run_dsh_rs(
                    scratch.path(),
                    &[&args[..], &["Start root SSH fixture"]].concat(),
                )
                .await;
                assert_eq!(first.status, 0, "{}\n{}", first.stdout, first.stderr);
                assert!(
                    first
                        .stdout
                        .contains("Parent received initial SSH evidence")
                );
                json_lines(&first.stdout)[0]["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };

            let project = std::fs::read_dir(scratch.path().join("sessions"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.join(&root_id).is_dir())
                .unwrap();
            let root_dir = project.join(&root_id);
            let root_records = session_log_lines(&root_dir);
            let catalog: Vec<_> = root_records
                .iter()
                .filter(|row| row["type"] == "subagent/catalog")
                .collect();
            assert_eq!(catalog.len(), 1);
            let child_id = catalog[0]["data"]["childId"].as_str().unwrap();
            let child_dir = project.join(child_id);
            let before = session_log_lines(&child_dir);
            assert_eq!(before[0]["parentSession"], root_id);
            assert_eq!(before[1]["data"]["environment"]["id"], "ssh:fixture");
            assert_eq!(
                before[2]["data"],
                json!({"mode":"read-only","source":"delegation"})
            );
            assert!(
                before
                    .iter()
                    .any(|row| row["type"] == "workspace-root/change"
                        && row["data"]["environment"]["cwd"] == format!("{remote}/branch"))
            );
            assert!(before.iter().any(|row| row["type"] == "approval/policy"
                && row["data"] == json!({"policy":"never","source":"delegation"})));
            assert!(before.iter().any(|row| row["type"] == "assistant/message"
                && row.to_string().contains("Initial remote evidence")));

            if profile == "sdk" {
                let mut calls = vec![("session/resume", json!({"sessionId":root_id}))];
                calls.extend(sdk_turn(&root_id, "Resume root SSH fixture"));
                let (replies, _) = sdk_remote(scratch.path(), &config, &remote, calls).await;
                assert!(
                    replies.iter().all(|reply| reply["error"].is_null()),
                    "{replies:?}"
                );
            } else {
                let second = run_dsh_rs(
                    scratch.path(),
                    &[
                        &args[..],
                        &["--session-id", &root_id, "Resume root SSH fixture"],
                    ]
                    .concat(),
                )
                .await;
                assert_eq!(second.status, 0, "{}\n{}", second.stdout, second.stderr);
                assert!(
                    second
                        .stdout
                        .contains("Parent received restored SSH evidence")
                );
            }
            let after = session_log_lines(&child_dir);
            assert!(after.starts_with(&before));
            assert_eq!(
                after
                    .iter()
                    .filter(|row| row["type"] == "turn/start")
                    .count(),
                2
            );
            assert!(after.iter().any(|row| row["type"] == "assistant/message"
                && row.to_string().contains("Restored remote evidence")));
            assert!(session_log_lines(&root_dir).iter().any(|row| {
                row["type"] == "assistant/message"
                    && row
                        .to_string()
                        .contains("Parent received restored SSH evidence")
            }));
        }

        let requests = mock.recorded();
        for call in ["child_read", "child_read_again"] {
            let replies = requests
                .iter()
                .filter(|(_, req)| {
                    req["messages"]
                        .to_string()
                        .contains(&format!("\"tool_use_id\":\"{call}\""))
                })
                .collect::<Vec<_>>();
            assert!(replies.len() >= 2, "{call}");
            for (_, request) in replies {
                let output = provider_tool_result(request, call).to_string();
                assert!(output.contains("physical remote path"), "{output}");
                assert!(!output.contains("must not leak"), "{output}");
                let names = request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap());
                assert!(names.clone().any(|name| name == "read"));
                assert!(
                    names
                        .clone()
                        .all(|name| !matches!(name, "write" | "edit" | "bash" | "subagent"))
                );
            }
        }
        let rejected = requests
            .iter()
            .filter(|(_, req)| {
                req["messages"]
                    .to_string()
                    .contains("\"tool_use_id\":\"refuse_ssh_escape\"")
            })
            .collect::<Vec<_>>();
        assert!(rejected.len() >= 2);
        for (_, request) in rejected {
            assert_eq!(
                provider_tool_result(request, "refuse_ssh_escape")["is_error"],
                true
            );
        }
    }

    fn enable_bash(config: &Path) {
        let body = std::fs::read_to_string(config).unwrap();
        std::fs::write(
            config,
            format!("{body}\n[persistent_bash]\ntimeoutMs = 2200\n"),
        )
        .unwrap();
    }

    fn bash_call(id: &str, command: &str) -> String {
        sse_tool_calls(&[(id, "bash", json!({"command":command}))])
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_headless_runs_persistent_bash_and_cleans_up_timed_out_processes() {
        let mock = MockLlm::start(vec![
            bash_call("seed", "test -t 0 && test -t 1 && printf 'remote-tty\\n'; export DSH_FIXTURE_STATE=retained; cd branch"),
            bash_call("observe", "printf 'state=%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$PWD\"; (exit 4)"),
            bash_call("expire", "sleep 45 & printf '%s\\n' \"$!\" > remote-timeout.pid; printf 'partial-output\\n'; wait"),
            bash_call("fresh", "printf 'fresh=%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$PWD\""),
            sse_text_reply("Remote persistent Bash verified"),
        ]).await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) =
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access");
        enable_bash(&config);
        let result = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "Check SSH Bash",
            ],
        )
        .await;
        assert_eq!(result.status, 0, "{}\n{}", result.stdout, result.stderr);
        assert!(result.stdout.contains("Remote persistent Bash verified"));

        let requests = mock.recorded();
        let declaration = requests[0].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "bash")
            .unwrap();
        assert_eq!(declaration["input_schema"]["required"], json!(["command"]));
        let capture = |index: usize, id: &str| {
            let result = provider_tool_result(&requests[index].1, id);
            assert_ne!(result["is_error"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap()
        };
        assert_eq!(
            capture(1, "seed"),
            "remote-tty\n[Command finished with exit code 0]"
        );
        assert_eq!(
            capture(2, "observe"),
            format!("state=retained:{remote}/branch\n[Command finished with exit code 4]")
        );
        let partial = capture(3, "expire");
        assert!(partial.contains("partial-output"), "{partial}");
        assert!(partial.contains("[Command timed out]"), "{partial}");
        assert_eq!(
            capture(4, "fresh"),
            format!("fresh=:{remote}\n[Command finished with exit code 0]")
        );

        let pid = std::fs::read_to_string(Path::new(&remote).join("branch/remote-timeout.pid"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert!(
            !live_linux_pid(pid),
            "timed out process {pid} is still running"
        );
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_sdk_bash_uses_the_committed_directory_and_resets_after_reconnect() {
        let mock = MockLlm::start(vec![
            bash_call("seed", "export DSH_FIXTURE_STATE=old; printf 'start=%s\\n' \"$PWD\""),
            sse_text_reply("Root shell"),
            bash_call("moved", "printf 'move=%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$PWD\"; export DSH_FIXTURE_STATE=new"),
            sse_text_reply("Moved shell"),
            bash_call("resumed", "printf 'resume=%s:%s\\n' \"$DSH_FIXTURE_STATE\" \"$PWD\""),
            sse_text_reply("Restored remote context"),
        ]).await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) =
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access");
        enable_bash(&config);
        let id = "sdk-remote-bash";
        let directory = format!("{remote}/branch");
        let prompt = |text| {
            (
                "session/prompt",
                json!({"sessionId":id,"contentBlocks":[{"type":"text","text":text}]}),
            )
        };
        let wait = || ("session/wait", json!({"sessionId":id}));
        let (first, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                prompt("Start remote shell"),
                wait(),
                (
                    "session/working-directory/set",
                    json!({"sessionId":id,"path":"link/.."}),
                ),
                prompt("Move remote shell"),
                wait(),
            ],
        )
        .await;
        assert!(
            first.iter().all(|reply| reply["error"].is_null()),
            "{first:?}"
        );
        assert_eq!(first[3]["result"]["cwd"], directory);
        let (resumed, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                ("session/resume", json!({"sessionId":id})),
                prompt("Resume the remote session"),
                wait(),
            ],
        )
        .await;
        assert!(
            resumed.iter().all(|reply| reply["error"].is_null()),
            "{resumed:?}"
        );
        let requests = mock.recorded();
        for (index, call, expected) in [
            (1, "seed", format!("start={remote}")),
            (3, "moved", format!("move=:{directory}")),
            (5, "resumed", format!("resume=:{directory}")),
        ] {
            let result = provider_tool_result(&requests[index].1, call);
            assert_eq!(
                result["content"][0]["text"],
                format!("{expected}\n[Command finished with exit code 0]")
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated sshd with no process sandbox runner"]
    async fn ssh_bash_refuses_workspace_write_when_the_sandbox_is_unavailable() {
        let mock = MockLlm::start(vec![
            bash_call("refused", "printf 'must not run' > ssh-bash-refused.txt"),
            sse_text_reply("Sandbox refusal observed"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "workspace-write");
        enable_bash(&config);
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "Check sandbox refusal",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        let requests = mock.recorded();
        let refused = provider_tool_result(&requests[1].1, "refused");
        assert_eq!(refused["is_error"], true, "{refused}");
        assert!(!Path::new(&remote).join("ssh-bash-refused.txt").exists());
        assert!(
            !scratch
                .path()
                .join("workspace/ssh-bash-refused.txt")
                .exists()
        );
        let journal = session_log_lines(&scratch.path().join("sessions"));
        assert!(
            journal
                .iter()
                .any(|event| event.to_string().contains("SANDBOX_UNAVAILABLE")),
            "{journal:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_sdk_shutdown_settles_the_active_bash_before_replying() {
        let mock = MockLlm::start(vec![bash_call(
            "active_pty",
            "sleep 45 & printf '%s %s\\n' \"$BASHPID\" \"$!\" > remote-shutdown.pid; wait",
        )])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) =
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access");
        let body = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{body}\n[persistent_bash]\ntimeoutMs = 30000\n"),
        )
        .unwrap();
        let mut process = dsh_rs(scratch.path())
            .args(["--profile", "sdk", "--config", config.to_str().unwrap()])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut writer = process.stdin.take().unwrap();
        let mut reader = BufReader::new(process.stdout.take().unwrap());
        let mut events = Vec::new();
        for (id, method, params) in [
            (
                1,
                "initialize",
                json!({"cwd":remote,"provider":"deepseek-official","model":"deepseek-flash"}),
            ),
            (
                2,
                "session/prompt",
                json!({"sessionId":"ssh-stop","contentBlocks":[{"type":"text","text":"Start Bash"}]}),
            ),
        ] {
            send_sdk_request(
                &mut writer,
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            )
            .await;
            let response = read_until_response(&mut reader, &mut events, id).await;
            assert!(response["error"].is_null(), "{method}: {response}");
        }

        let receipt = Path::new(&remote).join("remote-shutdown.pid");
        let [shell, child] = tokio::time::timeout(SCENARIO_TIMEOUT, async {
            loop {
                if let Ok(pids) = std::fs::read_to_string(&receipt)
                    && let Ok(pids) = pids
                        .split_whitespace()
                        .map(str::parse::<u32>)
                        .collect::<Result<Vec<_>, _>>()
                    && let Ok(ids) = <[u32; 2]>::try_from(pids)
                {
                    return ids;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("remote Bash started");
        assert!(live_linux_pid(shell) && live_linux_pid(child));
        send_sdk_request(
            &mut writer,
            json!({"jsonrpc":"2.0","id":3,"method":"shutdown"}),
        )
        .await;
        let response = read_until_response(&mut reader, &mut events, 3).await;
        assert_eq!(response["result"], json!({}), "{response}");
        assert!(!live_linux_pid(shell) && !live_linux_pid(child));
        let status = tokio::time::timeout(SCENARIO_TIMEOUT, process.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
        let journal = session_log_lines(&scratch.path().join("sessions"));
        assert!(journal.iter().any(|row| row["type"] == "tool/result"
            && row["data"]["message"]["toolCallId"] == "active_pty"
            && row["data"]["error"]["code"] == "ABORTED"));
        assert_eq!(mock.recorded().len(), 1);
    }

    fn write_project_skill(path: &Path, name: &str, description: &str, flags: &str, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("---\nname: {name}\ndescription: {description}\n{flags}---\n\n{body}\n"),
        )
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_headless_resolves_project_skills_and_preserves_invocation_policy() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[
                ("guide", "skill", json!({"name":"remote-guide"})),
                ("manual", "skill", json!({"name":"remote-manual"})),
                ("foreign", "skill", json!({"name":"foreign-only"})),
            ]),
            sse_text_reply("Remote catalog read"),
            sse_tool_calls(&[("updated", "skill", json!({"name":"remote-guide"}))]),
            sse_text_reply("Remote catalog refreshed"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "read-only");
        let project = Path::new(&remote);
        let guide = project.join(".dsh/skills/remote-guide/SKILL.md");
        write_project_skill(
            &guide,
            "remote-guide",
            "Primary remote guide",
            "",
            "primary-remote-body",
        );
        write_project_skill(
            &project.join(".agents/skills/remote-guide.md"),
            "remote-guide",
            "Lower priority guide",
            "",
            "secondary-remote-body",
        );
        write_project_skill(
            &project.join(".agents/skills/remote-manual.md"),
            "remote-manual",
            "Private user routing label",
            "disable-model-invocation: true\n",
            "explicit-remote-invocation-body",
        );
        write_project_skill(
            &scratch.path().join("workspace/.dsh/skills/local-decoy.md"),
            "local-decoy",
            "Local decoy routing label",
            "",
            "local-decoy-body",
        );
        let external = project.parent().unwrap().join("foreign-only.md");
        write_project_skill(
            &external,
            "foreign-only",
            "External routing label",
            "",
            "foreign-body",
        );
        std::os::unix::fs::symlink(&external, project.join(".agents/skills/foreign-only.md"))
            .unwrap();

        let args = [
            "--profile",
            "headless",
            "--json",
            "--config",
            config.to_str().unwrap(),
        ];
        let first = run_dsh_rs(scratch.path(), &[&args[..], &["/remote-manual"]].concat()).await;
        assert_eq!(first.status, 0, "{}\n{}", first.stdout, first.stderr);
        let messages = json_lines(&first.stdout);
        let session = messages[0]["sessionId"].as_str().unwrap();
        let store = scratch.path().join("sessions");
        let journal = session_log_lines(&store);
        let kinds = journal
            .iter()
            .filter_map(|row| row["data"]["source"]["kind"].as_str())
            .filter(|kind| kind.starts_with("skill-"))
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["skill-catalog", "skill-invocation"]);

        let recorded = mock.recorded();
        let messages = recorded[0].1["messages"].to_string();
        assert!(messages.contains("Primary remote guide"));
        assert!(messages.contains("explicit-remote-invocation-body"));
        for secret in [
            "Private user routing label",
            "Lower priority guide",
            "local-decoy-body",
            "External routing label",
            "foreign-body",
        ] {
            assert!(!messages.contains(secret), "{messages}");
        }
        let loaded = provider_tool_result(&recorded[1].1, "guide")["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(loaded.contains("primary-remote-body"));
        assert!(loaded.contains(&format!("{remote}/.dsh/skills/remote-guide")));
        assert!(!loaded.contains("secondary-remote-body"));
        for (call, code) in [
            ("manual", "SKILL_NOT_MODEL_INVOCABLE"),
            ("foreign", "SKILL_NOT_FOUND"),
        ] {
            assert_eq!(provider_tool_result(&recorded[1].1, call)["is_error"], true);
            assert!(journal.iter().any(|row| row["type"] == "tool/result"
                && row["data"]["message"]["toolCallId"] == call
                && row["data"]["error"]["code"] == code));
        }

        write_project_skill(
            &guide,
            "remote-guide",
            "Updated remote guide",
            "",
            "updated-remote-body",
        );
        let continued = run_dsh_rs(
            scratch.path(),
            &[&args[..], &["--session-id", session, "Continue"]].concat(),
        )
        .await;
        assert_eq!(
            continued.status, 0,
            "{}\n{}",
            continued.stdout, continued.stderr
        );
        let updated = session_log_lines(&store);
        assert!(updated.starts_with(&journal));
        assert!(
            updated[journal.len()..]
                .iter()
                .any(|row| row["data"]["source"]["kind"] == "skill-catalog"
                    && row["data"]["source"]["update"] == true)
        );
        let recorded = mock.recorded();
        assert!(
            recorded[2].1["messages"]
                .to_string()
                .contains("Updated remote guide")
        );
        assert!(
            provider_tool_result(&recorded[3].1, "updated")
                .to_string()
                .contains("updated-remote-body")
        );
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_sdk_restores_the_project_skills_for_its_committed_directory() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[("nested", "skill", json!({"name":"nested-guide"}))]),
            sse_text_reply("Nested skill loaded"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "read-only");
        let root = Path::new(&remote);
        std::fs::create_dir_all(root.join("branch/.git")).unwrap();
        write_project_skill(
            &root.join(".dsh/skills/parent-guide.md"),
            "parent-guide",
            "Root project guide",
            "",
            "parent-guide-body",
        );
        write_project_skill(
            &root.join("branch/.agents/skills/nested-guide/SKILL.md"),
            "nested-guide",
            "Nested project guide",
            "user-invocable: false\n",
            "nested-guide-body",
        );
        let fixture_home = root.parent().unwrap().join("home");
        write_project_skill(
            &fixture_home.join(".dsh/skills/user-guide.md"),
            "user-guide",
            "Remote home guide",
            "",
            "remote-user-home-body",
        );
        let id = "ssh-skills-sdk";
        let (first, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![(
                "session/working-directory/set",
                json!({"sessionId":id,"path":"link/.."}),
            )],
        )
        .await;
        assert!(first.iter().all(|row| row["error"].is_null()), "{first:?}");
        assert_eq!(first[1]["result"]["cwd"], format!("{remote}/branch"));

        let (resumed, _) = sdk_remote(scratch.path(), &config, &remote, vec![
            ("session/resume", json!({"sessionId":id})),
            ("session/prompt", json!({"sessionId":id,"contentBlocks":[{"type":"text","text":"/nested-guide"}]})),
            ("session/wait", json!({"sessionId":id})),
        ]).await;
        assert!(
            resumed.iter().all(|row| row["error"].is_null()),
            "{resumed:?}"
        );
        let requested = mock.recorded();
        let messages = requested[0].1["messages"].to_string();
        assert!(messages.contains("Nested project guide"));
        for excluded in [
            "nested-guide-body",
            "Root project guide",
            "Remote home guide",
        ] {
            assert!(!messages.contains(excluded), "{messages}");
        }
        assert!(
            provider_tool_result(&requested[1].1, "nested")
                .to_string()
                .contains("nested-guide-body")
        );
        let journal = session_log_lines(&scratch.path().join("sessions"));
        assert!(
            journal
                .iter()
                .any(|row| row["data"]["source"]["kind"] == "skill-catalog")
        );
        assert!(
            journal
                .iter()
                .all(|row| row["data"]["source"]["kind"] != "skill-invocation")
        );
    }

    fn enable_remote_lsp(config: &Path, remote: &str, profile: &str) -> PathBuf {
        let fixture = Path::new(remote).parent().unwrap();
        let server = fixture.join(format!("{profile}-language-server.py"));
        let receipt = fixture.join("home").join(format!("{profile}-lsp.receipt"));
        let script = include_str!("fixtures/lsp_server.py").replace(
            "receipt = Path(sys.argv[1])",
            "assert os.geteuid() != 0\nreceipt = Path(sys.argv[1])",
        );
        std::fs::write(&server, script).unwrap();
        let body = std::fs::read_to_string(config).unwrap();
        std::fs::write(
            config,
            format!(
                "{body}\n[lsp]\nmaxLocations = 1\n\
                 \n[lsp.servers.fixture]\ncommand = \"/usr/bin/python3\"\nargs = {}\n\
                 extensionToLanguage = {{ \".rs\" = \"rust\" }}\n\
                 initializationOptions = {{ fixture = true }}\n\
                 configuration = {{ enabled = true }}\n\
                 env = {{ FIXTURE_TOKEN = \"fixture\", DSH_FIXTURE = \"fixture\" }}\n",
                json!([server, receipt]),
            ),
        )
        .unwrap();
        receipt
    }

    fn lsp_query(operation: &str, path: &str) -> Value {
        json!({"operation":operation,"file_path":path,"line":1,"character":5})
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_headless_runs_lsp_under_the_remote_account_and_bounds_source_paths() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[
                (
                    "definition",
                    "lsp",
                    lsp_query("goToDefinition", "source sample.rs"),
                ),
                (
                    "references",
                    "lsp",
                    lsp_query("findReferences", "source sample.rs"),
                ),
                (
                    "implementation",
                    "lsp",
                    lsp_query("goToImplementation", "source sample.rs"),
                ),
                ("outside", "lsp", lsp_query("hover", "../lsp-outside.rs")),
                ("symlink", "lsp", lsp_query("hover", "lsp-link.rs")),
            ]),
            sse_tool_calls(&[(
                "change",
                "write",
                json!({"file_path":"source sample.rs","content":"🥝fn ssh_updated() {}"}),
            )]),
            sse_tool_calls(&[("hover", "lsp", lsp_query("hover", "source sample.rs"))]),
            sse_text_reply("Remote navigation complete"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) =
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access");
        let project = Path::new(&remote);
        let receipt = enable_remote_lsp(&config, &remote, "headless");
        use std::os::unix::fs::MetadataExt as _;
        let source = project.join("source sample.rs");
        std::fs::write(&source, "🥝fn ssh_original() {}").unwrap();
        std::os::unix::fs::chown(&source, Some(project.metadata().unwrap().uid()), None).unwrap();
        std::fs::write(
            scratch.path().join("workspace/source sample.rs"),
            "must not reach the server",
        )
        .unwrap();
        let outside = project.parent().unwrap().join("lsp-outside.rs");
        std::fs::write(&outside, "outside source").unwrap();
        std::os::unix::fs::symlink(&outside, project.join("lsp-link.rs")).unwrap();
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "Navigate remotely",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        assert!(run.stdout.contains("Remote navigation complete"));

        let requests = mock.recorded();
        let result = |id| {
            provider_tool_result(&requests[3].1, id)["content"][0]["text"]
                .as_str()
                .unwrap()
        };
        assert_eq!(result("definition"), "source sample.rs:1:5");
        assert_eq!(
            result("references"),
            "source sample.rs:1:5\n… 1 more location omitted (limit 1)."
        );
        assert_eq!(result("implementation"), "No results.");
        assert!(result("hover").contains("🥝fn ssh_updated() {}"));
        let journal = session_log_lines(&scratch.path().join("sessions"));
        for call in ["outside", "symlink"] {
            assert!(journal.iter().any(|row| row["type"] == "tool/result"
                && row["data"]["message"]["toolCallId"] == call
                && row["data"]["error"]["code"] == "LSP_FILE_OUTSIDE_WORKSPACE"));
        }
        let receipt = std::fs::read_to_string(receipt).unwrap();
        assert_eq!(receipt.matches("start\n").count(), 1);
        assert_eq!(receipt.matches("open:🥝fn ssh_original() {}\n").count(), 3);
        assert!(receipt.ends_with("open:🥝fn ssh_updated() {}\nclose\nexit\n"));
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd, helper binary and test workspace"]
    async fn ssh_sdk_lsp_uses_the_committed_directory_and_releases_old_servers() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[("root", "lsp", lsp_query("hover", "source sample.rs"))]),
            sse_text_reply("Root source"),
            sse_tool_calls(&[("branch", "lsp", lsp_query("hover", "source sample.rs"))]),
            sse_text_reply("Branch source"),
            sse_tool_calls(&[("restored", "lsp", lsp_query("hover", "source sample.rs"))]),
            sse_text_reply("Restored branch source"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) =
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access");
        let receipt = enable_remote_lsp(&config, &remote, "sdk");
        let project = Path::new(&remote);
        std::fs::write(project.join("source sample.rs"), "🥝fn sdk_root() {}").unwrap();
        std::fs::write(
            project.join("branch/source sample.rs"),
            "🥝fn sdk_branch() {}",
        )
        .unwrap();
        let id = "ssh-lsp-sdk";
        let prompt = |text| {
            (
                "session/prompt",
                json!({"sessionId":id,"contentBlocks":[{"type":"text","text":text}]}),
            )
        };
        let wait = || ("session/wait", json!({"sessionId":id}));
        let (initial, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                prompt("Navigate root"),
                wait(),
                (
                    "session/working-directory/set",
                    json!({"sessionId":id,"path":"link/.."}),
                ),
                prompt("Navigate branch"),
                wait(),
            ],
        )
        .await;
        assert!(
            initial.iter().all(|row| row["error"].is_null()),
            "{initial:?}"
        );
        assert_eq!(initial[3]["result"]["cwd"], format!("{remote}/branch"));
        std::fs::write(
            project.join("branch/source sample.rs"),
            "🥝fn sdk_restored() {}",
        )
        .unwrap();
        let (resumed, _) = sdk_remote(
            scratch.path(),
            &config,
            &remote,
            vec![
                ("session/resume", json!({"sessionId":id})),
                prompt("Navigate after restart"),
                wait(),
            ],
        )
        .await;
        assert!(
            resumed.iter().all(|row| row["error"].is_null()),
            "{resumed:?}"
        );
        let requests = mock.recorded();
        for (index, call, source) in [
            (1, "root", "sdk_root"),
            (3, "branch", "sdk_branch"),
            (5, "restored", "sdk_restored"),
        ] {
            let value = provider_tool_result(&requests[index].1, call);
            assert_ne!(value["is_error"], true, "{value}");
            let text = value["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(source), "{text}");
        }
        let receipt = std::fs::read_to_string(receipt).unwrap();
        let expected = ["sdk_root", "sdk_branch", "sdk_restored"]
            .map(|symbol| format!("start\ninitialized\nopen:🥝fn {symbol}() {{}}\nclose\nexit\n"))
            .concat();
        assert_eq!(receipt, expected);
    }

    #[tokio::test]
    #[ignore = "requires isolated sshd with no process sandbox runner"]
    async fn ssh_lsp_refuses_to_launch_when_full_sandbox_is_unavailable() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[("refused", "lsp", lsp_query("hover", "source sample.rs"))]),
            sse_text_reply("LSP sandbox refusal observed"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, remote) = remote_config(scratch.path(), &mock.base_url(), "workspace-write");
        let receipt = enable_remote_lsp(&config, &remote, "refusal");
        std::fs::write(
            Path::new(&remote).join("source sample.rs"),
            "fn scoped() {}",
        )
        .unwrap();
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "Test confined navigation",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
        assert!(!receipt.exists());
        let journal = session_log_lines(&scratch.path().join("sessions"));
        assert!(journal.iter().any(|row| row["type"] == "tool/result"
            && row["data"]["message"]["toolCallId"] == "refused"
            && row["data"]["error"]["code"] == "SANDBOX_UNAVAILABLE"));
    }
}

#[cfg(target_os = "linux")]
mod ptc_profiles {
    use super::ssh_workspace::{remote_config, sdk_remote};
    use super::*;

    #[tokio::test]
    #[ignore = "requires isolated OpenSSH and the DSH Node PTC worker"]
    async fn ssh_headless_and_sdk_run_typescript_with_guarded_and_logged_bindings() {
        exercise_program_profiles(true).await;
    }

    #[tokio::test]
    #[ignore = "requires the DSH Node PTC worker"]
    async fn local_headless_and_sdk_run_typescript_with_guarded_and_logged_bindings() {
        exercise_program_profiles(false).await;
    }

    #[tokio::test]
    #[ignore = "requires the DSH Node PTC worker"]
    async fn local_sdk_retains_repl_until_timeout_and_reopens_a_clean_worker() {
        exercise_retained_sdk(false, "persistent-in-memory").await;
    }

    #[tokio::test]
    #[ignore = "requires isolated OpenSSH and the DSH Node PTC worker"]
    async fn ssh_sdk_retains_vm_script_until_timeout_and_reopens_a_clean_worker() {
        exercise_retained_sdk(true, "vm-script").await;
    }

    async fn exercise_retained_sdk(ssh: bool, mode: &str) {
        let run = |id, code, timeout| {
            sse_tool_calls(&[(
                id,
                "run_code",
                json!({"code":code,"description":"Check PTC state","timeoutMs":timeout}),
            )])
        };
        let report = "({counter: typeof counter === 'undefined' ? null : counter, pid: process.pid, cwd: process.cwd()})";
        let mock = MockLlm::start(vec![
            run(
                "initialize-ptc",
                "let counter: number = await Promise.resolve(40); ({counter, pid: process.pid, cwd: process.cwd()})",
                10_000,
            ),
            sse_text_reply("State created"),
            run("reuse-ptc", "counter += 2; ({counter, pid: process.pid, cwd: process.cwd()})", 10_000),
            sse_text_reply("State reused"),
            run("stop-ptc", "for (;;) {}", 1_500),
            sse_text_reply("Timeout handled"),
            run("reset-ptc", &format!("{report};"), 10_000),
            sse_text_reply("Worker started clean"),
            run("resume-ptc", report, 10_000),
            sse_text_reply("Session resumed"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, cwd) = if ssh {
            remote_config(scratch.path(), &mock.base_url(), "danger-full-access")
        } else {
            local_config(scratch.path(), &mock.base_url(), "danger-full-access")
        };
        add_ptc_config(&config);
        let mut settings = std::fs::OpenOptions::new()
            .append(true)
            .open(&config)
            .unwrap();
        use std::io::Write;
        writeln!(
            settings,
            "executionMode = \"{mode}\"\nscriptPersistence = {}",
            mode == "vm-script"
        )
        .unwrap();
        drop(settings);
        let nested = Path::new(&cwd).join("retained-ptc");
        std::fs::create_dir_all(&nested).unwrap();
        let id = "retained-ptc-session";
        let prompt = |text| {
            (
                "session/prompt",
                json!({"sessionId":id,"contentBlocks":[{"type":"text","text":text}]}),
            )
        };
        let wait = || ("session/wait", json!({"sessionId":id}));
        let (before, _) = sdk_remote(
            scratch.path(),
            &config,
            &cwd,
            vec![
                prompt("Create PTC state"),
                wait(),
                (
                    "session/working-directory/set",
                    json!({"sessionId":id,"path":"retained-ptc"}),
                ),
                prompt("Use the existing state"),
                wait(),
                prompt("Stop the timed out worker"),
                wait(),
                prompt("Check that state is gone"),
                wait(),
            ],
        )
        .await;
        assert!(
            before.iter().all(|row| row["error"].is_null()),
            "{before:?}"
        );
        let journal = session_log_lines(&scratch.path().join("sessions"));
        let (after, _) = sdk_remote(
            scratch.path(),
            &config,
            &cwd,
            vec![
                ("session/resume", json!({"sessionId":id})),
                prompt("Inspect resumed PTC state"),
                wait(),
            ],
        )
        .await;
        assert!(after.iter().all(|row| row["error"].is_null()), "{after:?}");
        assert!(session_log_lines(&scratch.path().join("sessions")).starts_with(&journal));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 10);
        let report = |index: usize, call| -> Value {
            let result = provider_tool_result(&requests[index].1, call);
            assert_eq!(result["is_error"], false, "{result}");
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let initial = report(1, "initialize-ptc");
        let reused = report(3, "reuse-ptc");
        let timed_out = provider_tool_result(&requests[5].1, "stop-ptc");
        assert_eq!(timed_out["is_error"], true, "{timed_out}");
        assert!(
            timed_out.to_string().contains("exceeded its deadline"),
            "{timed_out}"
        );
        let reset = report(7, "reset-ptc");
        let resumed = report(9, "resume-ptc");
        assert_eq!(initial["counter"], 40);
        assert_eq!(initial["cwd"], cwd);
        assert_eq!(reused["counter"], 42);
        assert_eq!(reused["cwd"], nested.to_str().unwrap());
        assert_eq!(initial["pid"], reused["pid"]);
        assert_eq!(reset["counter"], Value::Null);
        assert_ne!(initial["pid"], reset["pid"]);
        assert_eq!(resumed["counter"], Value::Null);
        assert_eq!(resumed["cwd"], reused["cwd"]);
        for worker in [&initial, &reset, &resumed] {
            let pid = worker["pid"].as_u64().unwrap();
            assert!(
                !Path::new("/proc").join(pid.to_string()).exists(),
                "PTC worker {pid} survived SDK shutdown"
            );
        }
    }

    #[tokio::test]
    async fn local_sdk_config_from_environment_stays_outside_the_session_workspace() {
        let scratch = tempfile::tempdir().unwrap();
        let process_dir = scratch.path().join("workspace");
        let (config, _) = local_config(scratch.path(), "http://127.0.0.1:1", "read-only");
        let body = std::fs::read_to_string(&config).unwrap().replace(
            "working_directory = \"workspace\"",
            "working_directory = \"../workspace\"",
        );
        // The journal is a sibling of both candidate workspaces.
        let config_dir = scratch.path().join("profiles");
        std::fs::create_dir(&config_dir).unwrap();
        let profile = config_dir.join("ptc.toml");
        std::fs::write(
            &profile,
            format!("{body}\n[ptc]\nexecutable = \"/operator/node\"\nbootstrap = \"/operator/ptc.mjs\"\n"),
        )
        .unwrap();
        let mut child = dsh_rs(&process_dir)
            .args(["--profile", "sdk"])
            .env("DSH_CONFIG_FILE", &profile)
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut events = Vec::new();
        for (id, cwd) in [(1, &config_dir), (2, &process_dir)] {
            send_sdk_request(
                &mut stdin,
                json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{
                    "cwd":cwd,"provider":"deepseek-official","model":"deepseek-flash"
                }}),
            )
            .await;
            let response = read_until_response(&mut stdout, &mut events, id).await;
            if id == 1 {
                assert!(
                    response["error"]["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(
                            "PTC requires an explicit configuration file outside the workspace"
                        )),
                    "{response}"
                );
            } else {
                assert!(response["error"].is_null(), "{response}");
            }
        }
        send_sdk_request(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}),
        )
        .await;
        assert!(read_until_response(&mut stdout, &mut events, 3).await["error"].is_null());
        let output = tokio::time::timeout(SCENARIO_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn add_ptc_config(config: &Path) {
        let node = std::env::var("DSH_TEST_PTC_NODE").unwrap();
        let bootstrap = std::env::var("DSH_TEST_PTC_BOOTSTRAP").unwrap();
        let body = std::fs::read_to_string(config).unwrap();
        std::fs::write(
            config,
            format!(
                "{body}\n[ptc]\nexecutable = {}\nbootstrap = {}\n",
                json!(node),
                json!(bootstrap)
            ),
        )
        .unwrap();
    }

    fn local_config(root: &Path, base: &str, mode: &str) -> (PathBuf, String) {
        let config = write_config(root, base);
        let body = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{body}\npermission_mode = \"{mode}\"\n")).unwrap();
        let workspace = root.join("workspace");
        std::fs::write(workspace.join("marker.txt"), "lexical marker\n").unwrap();
        std::fs::write(root.join("outside.txt"), "outside fixture\n").unwrap();
        (config, workspace.to_str().unwrap().to_owned())
    }

    async fn exercise_program_profiles(ssh: bool) {
        let program = r#"
type Report = { found: boolean, refused: boolean };
const contents = await tools.read({file_path: 'marker.txt'});
let refused = false;
try {
    await tools.read({file_path: '../outside.txt'});
} catch (error) {
    refused = error instanceof ToolCallError && error.toolName === 'read';
}
const result: Report = {
    found: JSON.stringify(contents).includes('lexical marker'),
    refused,
};
console.log('program evidence');
return result;
"#;
        for profile in ["headless", "sdk"] {
            let mock = MockLlm::start(vec![
                sse_tool_calls(&[
                    ("native-read", "read", json!({"file_path":"marker.txt"})),
                    (
                        "program-one",
                        "run_code",
                        json!({"code":program,"description":"Read the fixture"}),
                    ),
                ]),
                sse_text_reply("Program completed"),
                sse_text_reply("Program history loaded"),
            ])
            .await;
            let scratch = tempfile::tempdir().unwrap();
            let (config, cwd) = if ssh {
                remote_config(scratch.path(), &mock.base_url(), "danger-full-access")
            } else {
                local_config(scratch.path(), &mock.base_url(), "danger-full-access")
            };
            add_ptc_config(&config);
            let session_id = "ptc-root";
            let prompt = |text| json!({"sessionId":session_id,"contentBlocks":[{"type":"text","text":text}]});
            let args = [
                "--profile",
                "headless",
                "--json",
                "--config",
                config.to_str().unwrap(),
            ];

            let cli_id = if profile == "sdk" {
                let (replies, notifications) = sdk_remote(
                    scratch.path(),
                    &config,
                    &cwd,
                    vec![
                        ("session/prompt", prompt("Read through the program")),
                        ("session/wait", json!({"sessionId":session_id})),
                    ],
                )
                .await;
                assert!(
                    replies.iter().all(|reply| reply["error"].is_null()),
                    "{replies:?}"
                );
                assert!(
                    notifications
                        .iter()
                        .any(|row| row["method"] == "session.event"
                            && row.to_string().contains("program-one:ptc:2"))
                );
                String::new()
            } else {
                let output = run_dsh_rs(
                    scratch.path(),
                    &[&args[..], &["Read through the program"]].concat(),
                )
                .await;
                assert_eq!(output.status, 0, "{}\n{}", output.stdout, output.stderr);
                assert!(output.stdout.contains("Program completed"));
                json_lines(&output.stdout)[0]["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };

            let before = session_log_lines(&scratch.path().join("sessions"));
            let dispatches = before
                .iter()
                .filter(|row| {
                    matches!(
                        row["type"].as_str(),
                        Some("tool/ptc-dispatch-start" | "tool/ptc-dispatch")
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(dispatches.len(), 4);
            for (index, pair) in dispatches.chunks_exact(2).enumerate() {
                let sub_id = format!("program-one:ptc:{}", index + 1);
                assert_eq!(pair[0]["type"], "tool/ptc-dispatch-start");
                assert_eq!(pair[1]["type"], "tool/ptc-dispatch");
                for row in pair {
                    assert_eq!(row["data"]["rootCallId"], "program-one");
                    assert_eq!(row["data"]["parentCallId"], "program-one");
                    assert_eq!(row["data"]["subCallId"], sub_id);
                    assert_eq!(row["data"]["name"], "read");
                }
            }
            assert_eq!(
                dispatches[0]["data"]["arguments"]["file_path"],
                "marker.txt"
            );
            assert!(
                dispatches[1]["data"]["content"]
                    .to_string()
                    .contains("lexical marker")
            );
            assert_eq!(dispatches[3]["data"]["isError"], true);

            if profile == "sdk" {
                let (replies, _) = sdk_remote(
                    scratch.path(),
                    &config,
                    &cwd,
                    vec![
                        ("session/resume", json!({"sessionId":session_id})),
                        ("session/prompt", prompt("Continue the journal")),
                        ("session/wait", json!({"sessionId":session_id})),
                    ],
                )
                .await;
                assert!(
                    replies.iter().all(|reply| reply["error"].is_null()),
                    "{replies:?}"
                );
            } else {
                let output = run_dsh_rs(
                    scratch.path(),
                    &[
                        &args[..],
                        &["--session-id", &cli_id, "Continue the journal"],
                    ]
                    .concat(),
                )
                .await;
                assert_eq!(output.status, 0, "{}\n{}", output.stdout, output.stderr);
                assert!(output.stdout.contains("Program history loaded"));
            }
            assert!(session_log_lines(&scratch.path().join("sessions")).starts_with(&before));

            let requests = mock.recorded();
            assert_eq!(requests.len(), 3);
            for (_, request) in &requests {
                assert_eq!(request["tools"].as_array().unwrap().len(), 1);
                assert_eq!(request["tools"][0]["name"], "run_code");
            }
            assert_eq!(
                provider_tool_result(&requests[1].1, "native-read")["is_error"],
                true
            );
            for request in [&requests[1].1, &requests[2].1] {
                let result = provider_tool_result(request, "program-one");
                assert!(
                    !result["is_error"].as_bool().unwrap_or_default(),
                    "{result}"
                );
                let result = result.to_string();
                assert!(result.contains("program evidence"), "{result}");
                assert!(result.contains("\\\"found\\\": true"), "{result}");
                assert!(result.contains("\\\"refused\\\": true"), "{result}");
                assert!(!result.contains("outside fixture") && !result.contains("must not leak"));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires the DSH Node PTC worker and no process sandbox runner"]
    async fn local_ptc_refuses_to_launch_when_sandbox_is_unavailable() {
        let mock = MockLlm::start(vec![
            sse_tool_calls(&[(
                "restricted-program",
                "run_code",
                json!({"code":"await tools.read({file_path:'marker.txt'}); return 'not allowed';",
                    "description":"Read only if the program can be confined"}),
            )]),
            sse_text_reply("Refusal recorded"),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (config, _) = local_config(scratch.path(), &mock.base_url(), "read-only");
        add_ptc_config(&config);
        let output = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                "headless",
                "--json",
                "--config",
                config.to_str().unwrap(),
                "Read the fixture",
            ],
        )
        .await;
        assert_eq!(output.status, 0, "{}\n{}", output.stdout, output.stderr);
        let requests = mock.recorded();
        let result = provider_tool_result(&requests[1].1, "restricted-program");
        assert_eq!(result["is_error"], true, "{result}");
        assert!(result.to_string().contains("sandbox"), "{result}");
        assert!(
            session_log_lines(&scratch.path().join("sessions"))
                .iter()
                .all(|row| row["type"] != "tool/ptc-dispatch-start")
        );
    }

    #[tokio::test]
    async fn inherited_workspace_helper_rejects_a_replaced_workspace_path() {
        use dsh_protocol::ssh::{Frame, HelloRequest, Request, VERSION};
        use tokio::io::AsyncWriteExt;

        let scratch = tempfile::tempdir().unwrap();
        let original = scratch.path().join("workspace");
        let retired = scratch.path().join("previous-workspace");
        std::fs::create_dir(&original).unwrap();
        std::fs::rename(&original, &retired).unwrap();
        std::fs::create_dir(&original).unwrap();
        let mut helper = dsh_rs(scratch.path())
            .current_dir(&retired)
            .arg("--workspace-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = helper.stdin.take().unwrap();
        let mut stdout = helper.stdout.take().unwrap();
        let id = uuid::Uuid::new_v4();
        let hello = serde_json::to_vec(&Frame::Request {
            id,
            request: Request::Hello(HelloRequest {
                protocol: VERSION,
                workspace: original.to_str().unwrap().to_owned(),
                lease_ms: 5000,
                process_mode: Some(dsh_protocol::events::SandboxMode::DangerFullAccess),
            }),
        })
        .unwrap();
        stdin
            .write_u32(hello.len().try_into().unwrap())
            .await
            .unwrap();
        stdin.write_all(&hello).await.unwrap();
        stdin.shutdown().await.unwrap();
        let frame = tokio::time::timeout(SCENARIO_TIMEOUT, async {
            let count = stdout.read_u32().await.unwrap();
            let mut bytes = vec![0; count as usize];
            stdout.read_exact(&mut bytes).await.unwrap();
            serde_json::from_slice::<Frame>(&bytes).unwrap()
        })
        .await
        .unwrap();
        assert!(
            matches!(&frame, Frame::Error { id: request_id, error }
            if *request_id == id && error.code.as_deref() == Some("FS_OUTSIDE_ROOT")),
            "{frame:?}"
        );
        assert!(
            tokio::time::timeout(SCENARIO_TIMEOUT, helper.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}
