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

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::task::JoinHandle;

/// The binary under test, built by the same cargo invocation.
const BIN: &str = env!("CARGO_BIN_EXE_dsh-rs");

/// Overall bound of one e2e scenario; a healthy run settles in seconds.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// One HTTP request the mock observed.
#[derive(Debug)]
struct RecordedRequest {
    /// The request line (`POST /v1/messages HTTP/1.1`).
    request_line: String,
    /// The parsed JSON body.
    body: Value,
}

/// A loopback mock of the DeepSeek Messages endpoint: every connection gets
/// the next queued SSE response; the request bodies are recorded.
struct MockLlm {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    server: JoinHandle<()>,
}

impl MockLlm {
    async fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock listener binds");
        let addr = listener.local_addr().expect("listener address");
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn({
            let queue = Arc::clone(&queue);
            let requests = Arc::clone(&requests);
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(serve_connection(
                        stream,
                        Arc::clone(&queue),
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
            .map(|request| (request.request_line.clone(), request.body.clone()))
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
    queue: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.is_err() {
        return;
    }
    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.is_err() {
            return;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    requests
        .lock()
        .expect("requests lock")
        .push(RecordedRequest {
            request_line: request_line.trim().to_string(),
            body,
        });
    let response = queue.lock().expect("queue lock").pop_front();
    let (status, content_type, body) = match response {
        Some(sse) => ("200 OK", "text/event-stream", sse),
        None => (
            "500 Internal Server Error",
            "application/json",
            json!({"error": {"type": "mock_exhausted", "message": "mock llm: no response queued"}})
                .to_string(),
        ),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    let stream = reader.get_mut();
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if stream.write_all(body.as_bytes()).await.is_err() {
        return;
    }
    let _ = stream.shutdown().await;
}

/// A minimal successful text reply as an Anthropic Messages SSE stream.
fn sse_text_reply(text: &str) -> String {
    let events = [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ];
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

/// Write the scenario config into `dir` and return its path.
fn write_config(dir: &Path, base_url: &str) -> PathBuf {
    let path = dir.join("dsh-rs.toml");
    let config = format!(
        "[provider]\nbase_url = \"{base_url}\"\nmodel = \"deepseek-flash\"\n\n[session]\nworking_directory = \".\"\nsessions_dir = \"sessions\"\n"
    );
    std::fs::write(&path, config).expect("config writes");
    path
}

/// The subprocess preface: the binary in `dir`, without ambient provider env.
fn dsh_rs(dir: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .current_dir(dir)
        .env("DEEPSEEK_API_KEY", "e2e-test-key")
        .env_remove("DEEPSEEK_BASE_URL")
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
    let mut line = String::new();
    loop {
        line.clear();
        let read = tokio::time::timeout(SCENARIO_TIMEOUT, reader.read_line(&mut line))
            .await
            .expect("response arrives")
            .expect("stdout reads");
        assert!(read > 0, "stdout closed before response {id}");
        let value: Value = serde_json::from_str(line.trim()).expect("line parses");
        lines_read.push(value.clone());
        if value["id"] == id {
            return value;
        }
    }
}

#[tokio::test]
async fn sdk_profile_serves_jsonrpc_over_stdio() {
    let mock = MockLlm::start(vec![sse_text_reply("Hello world")]).await;
    let scratch = tempfile::tempdir().expect("scratch dir");
    let config = write_config(scratch.path(), &mock.base_url());
    let cwd = scratch.path().to_string_lossy().replace('\\', "/");

    let mut child = dsh_rs(scratch.path())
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

    async fn send(stdin: &mut tokio::process::ChildStdin, request: Value) {
        let line = format!("{request}\n");
        stdin
            .write_all(line.as_bytes())
            .await
            .expect("request writes");
        stdin.flush().await.expect("request flushes");
    }

    send(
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

    send(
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

    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/wait", "params": {"sessionId": "s1"}}),
    )
    .await;
    let wait = read_until_response(&mut reader, &mut lines_read, 3).await;
    assert_eq!(wait["result"], json!({}), "wait: {wait}");

    send(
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
    assert_eq!(mock.recorded().len(), 1, "one model call");
}
