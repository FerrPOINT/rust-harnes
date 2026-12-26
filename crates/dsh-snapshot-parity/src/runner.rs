//! The scenario driver: build or locate the `dsh-sdk-server` binary, replay
//! one scenario's prompts over stdio, and collect the run evidence.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::client::StdioServer;
use crate::corpus::{ROOT_SESSION_ID, ScenarioSpec};
use crate::error::ParityError;
use crate::replay;

/// Environment variable overriding the `dsh-sdk-server` binary location.
pub const SDK_SERVER_BIN_ENV: &str = "DSH_SDK_SERVER_BIN";

/// The evidence of one scenario run.
pub struct RunOutcome {
    /// The raw persisted session log (highest `session.vN.jsonl`).
    pub log_text: String,
    /// The notifications received, in arrival order.
    pub notifications: Vec<Value>,
    /// The `session/prompt` receipt message ids, one per driven turn.
    pub receipts: Vec<String>,
    /// Native command executions returned by session/query.
    pub command_executions: Vec<Value>,
    /// The turns without prompt content the driver skipped (they need the
    /// scenario plugin's cancel/inject hooks).
    pub skipped_turns: Vec<u64>,
    /// The server stderr output (for failure diagnostics).
    pub stderr: String,
    /// The scenario workspace passed to `initialize` (canonical separators).
    pub workspace: String,
}

/// The workspace root of this crate's checkout.
fn workspace_root() -> Result<PathBuf, ParityError> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| ParityError::Binary("CARGO_MANIFEST_DIR has no workspace root".to_string()))
}

/// Build (incrementally) and locate the `dsh-sdk-server` binary. The build
/// runs through the same cargo the tests run under, so the artifact matches
/// the tested tree.
pub async fn sdk_server_binary() -> Result<PathBuf, ParityError> {
    if let Some(binary) = std::env::var_os(SDK_SERVER_BIN_ENV) {
        let binary = PathBuf::from(binary);
        if binary.is_file() {
            return Ok(binary);
        }
        return Err(ParityError::Binary(format!(
            "{SDK_SERVER_BIN_ENV}={} is not a file",
            binary.display()
        )));
    }
    let output = tokio::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "dsh-sdk-server", "--message-format=json"])
        .current_dir(workspace_root()?)
        .output()
        .await
        .map_err(|error| ParityError::Binary(format!("cargo build did not start: {error}")))?;
    if !output.status.success() {
        return Err(ParityError::Binary(format!(
            "cargo build -p dsh-sdk-server failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if message.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let name = message
            .get("target")
            .and_then(|target| target.get("name"))
            .and_then(Value::as_str);
        if name != Some("dsh-sdk-server") {
            continue;
        }
        if let Some(executable) = message.get("executable").and_then(Value::as_str) {
            return Ok(PathBuf::from(executable));
        }
    }
    Err(ParityError::Binary(
        "cargo build produced no dsh-sdk-server executable".to_string(),
    ))
}

/// The highest-generation `session[.vN].jsonl` under `root`.
pub fn find_session_log(root: &Path) -> Result<PathBuf, ParityError> {
    let mut best: Option<(u64, PathBuf)> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(ParityError::io(&dir))?;
        for entry in entries {
            let path = entry.map_err(ParityError::io(&dir))?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let version = if name == "session.jsonl" {
                Some(0)
            } else {
                name.strip_prefix("session.v")
                    .and_then(|rest| rest.strip_suffix(".jsonl"))
                    .and_then(|number| number.parse::<u64>().ok())
            };
            if let Some(version) = version
                && best
                    .as_ref()
                    .is_none_or(|(best_version, _)| version > *best_version)
            {
                best = Some((version, path));
            }
        }
    }
    best.map(|(_, path)| path)
        .ok_or_else(|| ParityError::Wire(format!("no session log under {}", root.display())))
}

/// Run one scenario: derive the replay script, spawn the server, drive the
/// recorded prompts with the TS driver's session id and caller zone, and
/// collect the persisted log and the notification stream.
pub async fn run_scenario(
    spec: &ScenarioSpec,
    scenario_dir: &Path,
    work: &Path,
) -> Result<RunOutcome, ParityError> {
    let replay_path = scenario_dir.join(spec.replay_input);
    let replay_text =
        std::fs::read_to_string(&replay_path).map_err(ParityError::io(&replay_path))?;
    let script = replay::derive_replay_script(&replay_text)?;
    let profile = replay::fixture_profile(&replay_text)?;
    let actions = replay::sdk_actions(&replay_text, spec.replay_standalone_commands)?;

    let sessions_dir = work.join("sessions");
    let workspace = work.join("workspace");
    std::fs::create_dir_all(&sessions_dir).map_err(ParityError::io(&sessions_dir))?;
    std::fs::create_dir_all(&workspace).map_err(ParityError::io(&workspace))?;
    let script_path = work.join("replay.json");
    std::fs::write(
        &script_path,
        serde_json::to_string(&script).unwrap_or_default(),
    )
    .map_err(ParityError::io(&script_path))?;

    let binary = sdk_server_binary().await?;
    let server =
        StdioServer::spawn(&binary, &sessions_dir, &profile.sandbox_mode, &script_path).await?;

    let cwd = workspace.to_string_lossy().replace('\\', "/");
    initialize(&server, &cwd, &profile.model).await?;

    let mut receipts = Vec::new();
    let mut command_executions = Vec::new();
    let mut skipped_turns = Vec::new();
    let mut driven_turns = Vec::new();
    for action in &actions {
        let action = match action {
            replay::SdkAction::Turn(turn) => turn,
            replay::SdkAction::StandaloneCommand(line) => {
                command_executions.push(run_command(&server, line).await?);
                continue;
            }
        };
        let Some(content) = &action.content else {
            // A contentless turn was driven by the scenario plugin's
            // cancel/inject hooks; the SDK wire cannot reproduce it.
            skipped_turns.push(action.turn);
            continue;
        };
        let time_zone = spec.driver_time_zone.or(action.time_zone.as_deref());
        receipts.push(prompt(&server, content, time_zone).await?);
        driven_turns.push(action.turn);
    }

    // Settle the notification stream: the terminal turn/end and the trailing
    // idle status are the last notifications the run can produce.
    if let Some(&last_turn) = driven_turns.last() {
        let expected_turn = last_turn - u64::try_from(skipped_turns.len()).unwrap_or(0);
        settle_turns(&server, expected_turn, driven_turns.len()).await?;
    }

    let notifications = server.notifications();
    let stderr = server.shutdown().await?;

    let log_path = find_session_log(&sessions_dir)?;
    let log_text = std::fs::read_to_string(&log_path).map_err(ParityError::io(&log_path))?;
    Ok(RunOutcome {
        log_text,
        notifications,
        receipts,
        command_executions,
        skipped_turns,
        stderr,
        workspace: cwd,
    })
}

/// Initialize an SDK process with the replay provider and selected model.
pub async fn initialize(server: &StdioServer, cwd: &str, model: &str) -> Result<(), ParityError> {
    let result = server
        .request(
            "initialize",
            json!({"cwd": cwd, "provider": "deepseek-official", "model": model}),
        )
        .await?;
    if result["serverInfo"]["name"] != "deepseek-harness-sdk-runtime" {
        return Err(ParityError::Wire(format!(
            "unexpected initialize result: {result}"
        )));
    }
    Ok(())
}

/// Submit a prompt on the fixture session and wait for the SDK turn to finish.
pub async fn prompt(
    server: &StdioServer,
    content: &[Value],
    time_zone: Option<&str>,
) -> Result<String, ParityError> {
    let mut params = json!({"sessionId": ROOT_SESSION_ID, "contentBlocks": content});
    if let Some(time_zone) = time_zone {
        params["timeZone"] = json!(time_zone);
    }
    let receipt = server.request("session/prompt", params).await?;
    let message_id = receipt["messageId"]
        .as_str()
        .ok_or_else(|| ParityError::Wire(format!("prompt receipt has no messageId: {receipt}")))?;
    server
        .request("session/wait", json!({"sessionId": ROOT_SESSION_ID}))
        .await?;
    Ok(message_id.to_owned())
}

/// Wait for the terminal event and idle statuses of the turns driven in this process.
pub async fn settle_turns(
    server: &StdioServer,
    terminal_turn: u64,
    idle_target: usize,
) -> Result<(), ParityError> {
    server
        .wait_for_notifications("the terminal turn/end notification", |notifications| {
            notifications.iter().any(|notification| {
                notification["method"] == "session.event"
                    && notification["params"]["event"]["type"] == "turn/end"
                    && notification["params"]["event"]["data"]["turn"] == terminal_turn
            })
        })
        .await?;
    server
        .wait_for_notifications("the trailing idle status", |notifications| {
            notifications
                .iter()
                .filter(|notification| {
                    notification["method"] == "session.status"
                        && notification["params"]["status"] == "idle"
                })
                .count()
                >= idle_target
        })
        .await
}

async fn run_command(server: &StdioServer, line: &str) -> Result<Value, ParityError> {
    let result = server
        .request(
            "session/query",
            json!({
                "sessionId": ROOT_SESSION_ID,
                "contentBlocks": [{"type":"text","text":line}],
            }),
        )
        .await?;
    if result["kind"] != "command" {
        return Err(ParityError::Wire(format!(
            "session/query routed fixture command {line:?} as {result}"
        )));
    }
    let execution = &result["execution"];
    let command_id = execution["commandId"].as_str().ok_or_else(|| {
        ParityError::Wire(format!("command execution has no commandId: {execution}"))
    })?;
    server
        .wait_for_notifications("the native command completion", |notifications| {
            notifications.iter().any(|notification| {
                notification["method"] == "session.query.completed"
                    && notification["params"]["sessionId"] == ROOT_SESSION_ID
                    && notification["params"]["commandId"] == command_id
            })
        })
        .await?;
    Ok(execution.clone())
}
