//! Shared harness for the `dsh-sdk-server` integration tests: an in-process
//! JSON-RPC client over a duplex byte stream, the `fixtures/sdk` golden
//! readers, and the SDK comparator with the port's documented normalizations
//! (crate README, deviations D1-D5 and D12).

// Each integration test binary uses its own subset of the helpers.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dsh_llm::assistant_stream::expand_assistant_stream;
use dsh_protocol::llm::{AssistantStreamRecord, StreamChunk};
use dsh_sdk_server::composition::SdkComposition;
use dsh_sdk_server::replay::ReplayProvider;
use dsh_sdk_server::server::SdkServer;
use dsh_sdk_server::transport::{JsonRpcPeer, PeerError, RequestHandler, spawn_line_writer};
use dsh_session::JsonlStore;
use dsh_tools::ToolRegistry;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::task::JoinHandle;

/// Upper bound for one request/notification wait; a healthy in-process run
/// answers in milliseconds.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Root of the golden SDK fixtures.
pub fn sdk_fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("sdk")
}

pub fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("golden line parses"))
        .collect()
}

/// The golden writer log of one SDK scenario (v4 generation).
pub fn golden_lines(scenario: &str) -> Vec<Value> {
    read_jsonl(&sdk_fixtures_root().join(scenario).join("session.v4.jsonl"))
}

/// The recorded assistant streams of a golden log, expanded to raw chunks in
/// emission order (one entry per model call).
pub fn golden_streams(golden: &[Value]) -> Vec<Vec<StreamChunk>> {
    let mut streams = Vec::new();
    for line in golden {
        if line["type"].as_str() != Some("assistant/message") {
            continue;
        }
        let records: Vec<AssistantStreamRecord> =
            serde_json::from_value(line["data"]["stream"].clone()).expect("stream records parse");
        let chunks = expand_assistant_stream(&records).expect("golden stream expands");
        streams.push(chunks.into_iter().map(|timed| timed.chunk).collect());
    }
    streams
}

/// The first (only) `session.v4.jsonl` under `root`.
pub fn find_log(root: &Path) -> PathBuf {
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

/// A server over a scratch store with a replay provider, ready for a client.
pub struct TestRig {
    pub server: SdkServer,
    /// The shared registry (server-level hooks already installed).
    pub registry: ToolRegistry,
    /// Scratch lifetime guard.
    #[allow(dead_code)]
    pub scratch: tempfile::TempDir,
    /// The scenario workspace (`initialize` cwd).
    pub workspace: String,
    /// The session store root.
    pub sessions_dir: PathBuf,
}

/// A rig with the given replay streams and an empty workspace directory.
pub fn rig(streams: Vec<Vec<StreamChunk>>) -> TestRig {
    rig_with_mode(streams, dsh_protocol::events::SandboxMode::DangerFullAccess)
}

/// A replay rig with explicit standing sandbox permissions.
pub fn rig_with_mode(
    streams: Vec<Vec<StreamChunk>>,
    mode: dsh_protocol::events::SandboxMode,
) -> TestRig {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    rig_at(scratch, workspace, streams, mode)
}

/// A rig over explicit scratch/workspace paths.
pub fn rig_at(
    scratch: tempfile::TempDir,
    workspace: PathBuf,
    streams: Vec<Vec<StreamChunk>>,
    sandbox_mode: dsh_protocol::events::SandboxMode,
) -> TestRig {
    let cwd = workspace.to_string_lossy().replace('\\', "/");
    let sessions_dir = scratch.path().join("sessions");
    let composition = SdkComposition::new(JsonlStore::new(&sessions_dir))
        .with_sandbox_mode(sandbox_mode)
        .with_provider(Arc::new(ReplayProvider::new(streams)));
    let registry = composition.registry.clone();
    TestRig {
        server: SdkServer::new(composition),
        registry,
        scratch,
        workspace: cwd,
        sessions_dir,
    }
}

/// The valid `initialize` params of a rig.
pub fn initialize_params(cwd: &str) -> Value {
    json!({
        "cwd": cwd,
        "provider": "deepseek-official",
        "model": "deepseek-v4-flash",
    })
}

/// Maps one `approval/request` params value to the client's answer result.
pub type ApprovalAnswerer = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// Answer every approval request with `allowed-once`.
pub fn allow_all() -> ApprovalAnswerer {
    Arc::new(|_| json!({ "outcome": "allowed-once" }))
}

/// An in-process JSON-RPC client wired to a server over a duplex stream
/// (the same line framing as stdio).
pub struct TestClient {
    pub peer: JsonRpcPeer,
    notifications: Arc<Mutex<Vec<Value>>>,
    approval_requests: Arc<Mutex<Vec<Value>>>,
    read_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl TestClient {
    /// Connect a client to `server` (spawning its stdio serving loop); the
    /// returned join handle is the server task.
    pub fn connect(server: &SdkServer, answerer: ApprovalAnswerer) -> (Self, JoinHandle<()>) {
        Self::connect_with_questions(server, answerer, None)
    }

    pub fn connect_with_questions(
        server: &SdkServer,
        answerer: ApprovalAnswerer,
        questions: Option<ApprovalAnswerer>,
    ) -> (Self, JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server_task = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .serve_stdio(BufReader::new(server_read), server_write)
                    .await;
            })
        };
        let (client_read, client_write) = tokio::io::split(client_io);
        let approval_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: RequestHandler = {
            let approval_requests = Arc::clone(&approval_requests);
            Arc::new(move |method, params| {
                let approval_requests = Arc::clone(&approval_requests);
                let answerer = Arc::clone(&answerer);
                let questions = questions.clone();
                Box::pin(async move {
                    let params = Value::Object(params);
                    match method.as_str() {
                        "approval/request" => {
                            lock(&approval_requests).push(params.clone());
                            Ok(answerer(&params))
                        }
                        "user-question/ask" => Ok(questions.expect("question host")(&params)),
                        _ => panic!("unexpected callback {method}"),
                    }
                })
            })
        };
        let (peer, frames) = JsonRpcPeer::new(handler);
        let writer_task = spawn_line_writer(client_write, frames);
        let notifications: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let read_task = tokio::spawn({
            let peer = peer.clone();
            let notifications = Arc::clone(&notifications);
            async move {
                let mut lines = BufReader::new(client_read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let notification = serde_json::from_str::<Value>(&line)
                        .ok()
                        .filter(|value| value.get("method").is_some() && value.get("id").is_none());
                    match notification {
                        Some(value) => lock(&notifications).push(value),
                        None => peer.process_incoming(&line),
                    }
                }
            }
        });
        let client = Self {
            peer,
            notifications,
            approval_requests,
            read_task,
            writer_task,
        };
        (client, server_task)
    }

    /// One request: `Ok` result value, or `Err` with the wire error object.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, Value> {
        match tokio::time::timeout(REQUEST_TIMEOUT, self.peer.request(method, params)).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(PeerError::Response {
                code,
                message,
                data,
            })) => Err(json!({ "code": code, "message": message, "data": data })),
            Ok(Err(other)) => panic!("{method}: transport failure: {other}"),
            Err(_) => panic!("{method}: timed out"),
        }
    }

    pub async fn call_ok(&self, method: &str, params: Value) -> Value {
        match self.call(method, params).await {
            Ok(value) => value,
            Err(error) => panic!("{method} unexpectedly failed: {error}"),
        }
    }

    pub async fn call_err(&self, method: &str, params: Value) -> Value {
        match self.call(method, params).await {
            Ok(value) => panic!("{method} unexpectedly succeeded: {value}"),
            Err(error) => error,
        }
    }

    pub fn notifications(&self) -> Vec<Value> {
        lock(&self.notifications).clone()
    }

    pub fn approval_requests(&self) -> Vec<Value> {
        lock(&self.approval_requests).clone()
    }

    /// Wait until the collected notifications satisfy `predicate`.
    pub async fn wait_for(&self, what: &str, predicate: impl Fn(&[Value]) -> bool) {
        let deadline = std::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            if predicate(&self.notifications()) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Close the client side and join its tasks (after the server ended).
    pub async fn finish(self) {
        self.peer.close();
        let _ = self.read_task.await;
        let _ = self.writer_task.await;
    }
}

// ---------------------------------------------------------------------------
// Golden comparator (SDK normalizations D1-D5, D12)
// ---------------------------------------------------------------------------

const TIME_KEYS: &[&str] = &[
    "time",
    "time0",
    "createdAt",
    "startedAt",
    "finishedAt",
    "acceptedAt",
];

/// Seq references are compared by length only (D5): the authored golden pins
/// the seq numbering of the original TS recording, which the extra records
/// of the ported composition shift.
const SEQ_REF_KEYS: &[&str] = &["messageSeqs", "sourceEventSeqs"];

/// Golden preprocessing: drop the records the ported composition never emits.
fn normalize_golden(lines: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for mut line in lines {
        if line["type"].as_str() == Some("user/message") {
            let text = line["data"]["content"]
                .get(0)
                .and_then(|block| block["text"].as_str())
                .unwrap_or("");
            // D1: this recording's catalog depends on the fixture installation.
            if text.starts_with("<system-reminder>\nA skill is a reusable") {
                continue;
            }
            // D4: the subagent identity section requires the unported
            // subagents service; rebuild the reminder without it.
            if line["data"]["source"]["kind"].as_str() == Some("runtime-context")
                && let Some(sections) = line["data"]["source"]["sections"].as_array()
            {
                let kept: Vec<Value> = sections
                    .iter()
                    .filter(|section| section["name"].as_str() != Some("subagent:identity"))
                    .cloned()
                    .collect();
                let texts: Vec<&str> = kept
                    .iter()
                    .filter_map(|section| section["text"].as_str())
                    .collect();
                let joined = texts.join("\n\n");
                line["data"]["source"]["sections"] = Value::Array(kept);
                line["data"]["content"][0]["text"] = Value::String(format!(
                    "<system-reminder>\nThe following information describes your current session:\
                     \n\n{joined}\n</system-reminder>"
                ));
            }
        }
        out.push(line);
    }
    out
}

/// Compare one replayed SDK log with the scenario golden.
///
/// The golden is an ordered subsequence of the actual log: the authored
/// fixture omits the uninteresting second-turn records (`system/message`,
/// `request/header`, `request/context`), which the ported loop writes for
/// every model call.
pub fn assert_sdk_golden(scenario: &str, actual: &[Value], cwd: &str) {
    let golden = normalize_golden(golden_lines(scenario));
    let mut bindings: HashMap<String, Value> = HashMap::new();
    let mut cursor = 0usize;
    for (index, expected) in golden.iter().enumerate() {
        let mut found: Option<(usize, HashMap<String, Value>)> = None;
        let mut last_error = String::new();
        for (candidate, actual_line) in actual.iter().enumerate().skip(cursor) {
            let mut trial = bindings.clone();
            match match_line(expected, actual_line, cwd, &mut trial) {
                Ok(()) => {
                    found = Some((candidate, trial));
                    break;
                }
                Err(error) => last_error = error,
            }
        }
        match found {
            Some((at, trial)) => {
                bindings = trial;
                cursor = at + 1;
            }
            None => panic!(
                "{scenario}: golden line {} ({}) has no match in the actual log from line {}: \
                 {last_error}\nexpected: {expected}",
                index + 1,
                expected["type"],
                cursor + 1,
            ),
        }
    }
}

/// One golden line against one actual line (bindings committed by the caller
/// on success).
fn match_line(
    expected: &Value,
    actual: &Value,
    cwd: &str,
    bindings: &mut HashMap<String, Value>,
) -> Result<(), String> {
    let mut expected = expected.clone();
    let mut actual = actual.clone();
    if let Some(object) = actual.as_object_mut() {
        object.remove("seq");
        object.remove("time");
    }
    // D2: system/message pins the turn coordinates only; the ported
    // composition assembles fewer sections than the TS service environment.
    if expected["type"].as_str() == Some("system/message") {
        let expected = json!({
            "type": "system/message",
            "data": {"turn": expected["data"]["turn"], "step": expected["data"]["step"]},
        });
        let actual = json!({
            "type": actual["type"],
            "data": {"turn": actual["data"]["turn"], "step": actual["data"]["step"]},
        });
        return if expected == actual {
            Ok(())
        } else {
            Err(format!(
                "system/message coordinates differ: {expected} vs {actual}"
            ))
        };
    }
    // D12: replayState is adapter-specific (pi-ai v2 in the recording,
    // deepseek-messages v1 here); compare presence only.
    let expected_source = &expected["data"]["message"]["source"];
    if expected_source
        .as_object()
        .is_some_and(|source| source.contains_key("replayState"))
    {
        let Some(actual_source) = actual["data"]["message"]["source"].as_object_mut() else {
            return Err("assistant message has no source object".to_string());
        };
        if actual_source.remove("replayState").is_none() {
            return Err("assistant message has no replayState".to_string());
        }
        expected["data"]["message"]["source"]
            .as_object_mut()
            .expect("expected source object")
            .remove("replayState");
    }
    compare(&expected, &actual, cwd, bindings, "line")
}

fn compare(
    expected: &Value,
    actual: &Value,
    cwd: &str,
    bindings: &mut HashMap<String, Value>,
    path: &str,
) -> Result<(), String> {
    if let Some(text) = expected.as_str() {
        // D3: the replay compares the recorded SDK behavior independently of
        // the composed tool inventory.
        if text == "{{tools}}" {
            return Ok(());
        }
        if text == "{{system}}" {
            return if actual.is_string() {
                Ok(())
            } else {
                Err(format!("{path}: expected a system text block"))
            };
        }
        if is_capture(text) {
            return match bindings.get(text) {
                Some(bound) if bound == actual => Ok(()),
                Some(_) => Err(format!("{path}: placeholder {text} rebound")),
                None => {
                    bindings.insert(text.to_string(), actual.clone());
                    Ok(())
                }
            };
        }
        if text.contains("{{cwd}}") {
            let substituted = text.replace("{{cwd}}", cwd);
            return if actual.as_str() == Some(substituted.as_str()) {
                Ok(())
            } else {
                Err(format!(
                    "{path}: cwd-substituted text differs ({substituted:?} vs {actual})"
                ))
            };
        }
    }
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, expected_value) in expected {
                if expected_value.as_str() == Some("{{tools}}") {
                    continue;
                }
                let Some(actual_value) = actual.get(key) else {
                    return Err(format!(
                        "{path}: missing key {key} (expected {expected_value})"
                    ));
                };
                if TIME_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if key == "dt" || SEQ_REF_KEYS.contains(&key.as_str()) {
                    let left = expected_value.as_array().map(Vec::len).unwrap_or(0);
                    let right = actual_value.as_array().map(Vec::len).unwrap_or(0);
                    if left != right {
                        return Err(format!("{path}.{key}: length differs ({left} vs {right})"));
                    }
                    continue;
                }
                compare(
                    expected_value,
                    actual_value,
                    cwd,
                    bindings,
                    &format!("{path}.{key}"),
                )?;
            }
            for (key, actual_value) in actual {
                if !expected.contains_key(key) {
                    return Err(format!(
                        "{path}: unexpected key {key} (actual {actual_value})"
                    ));
                }
            }
            Ok(())
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                return Err(format!(
                    "{path}: array length differs ({} vs {})",
                    expected.len(),
                    actual.len()
                ));
            }
            for (index, (left, right)) in expected.iter().zip(actual.iter()).enumerate() {
                compare(left, right, cwd, bindings, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        (Value::Number(left), Value::Number(right)) => {
            if left.as_f64() == right.as_f64() {
                Ok(())
            } else {
                Err(format!("{path}: number differs ({left} vs {right})"))
            }
        }
        _ => {
            if expected == actual {
                Ok(())
            } else {
                Err(format!("{path}: values differ ({expected} vs {actual})"))
            }
        }
    }
}

fn is_capture(text: &str) -> bool {
    let Some(inner) = text
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
    else {
        return false;
    };
    let Some((name, index)) = inner.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name.chars().all(|ch| ch.is_ascii_lowercase())
        && index.parse::<u64>().is_ok()
}
