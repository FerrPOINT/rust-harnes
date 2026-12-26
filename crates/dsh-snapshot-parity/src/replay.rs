//! Replay-script derivation from a recorded session fixture (the
//! `deriveReplayScript` extraction of `@deepseek-ai/dsh-llm-replay`) and the
//! turn-action extraction of the TS snapshot driver (`sdkActions` of
//! `snapshots/sdk/sdk.snapshot.ts`).
//!
//! Embedded Assistant streams are carried verbatim. Completed compaction
//! calls are reconstructed from their recorded output at the same position
//! in the model-call sequence.

use serde_json::{Value, json};

use crate::error::{ParityError, parse_jsonl};

/// Extract the recorded assistant streams of a session fixture as the
/// `dsh-sdk-server --replay` script (`{"streams": [[record, ...], ...]}`).
///
/// Every stream must end with a `finish` chunk; a stream without one
/// corresponds to a recorded failure, which the TS harness replays through an
/// override the phase-2 corpus does not carry.
pub fn derive_replay_script(raw_log: &str) -> Result<Value, ParityError> {
    let records = parse_jsonl(raw_log, "<replay-input>")?;
    let mut streams: Vec<Value> = Vec::new();
    for record in &records {
        let record_type = record.get("type").and_then(Value::as_str);
        if record_type == Some("compaction/summary") {
            if record["data"]["llmStreamCall"] == true {
                streams.push(compaction_stream(&record["data"])?);
            }
            continue;
        }
        if record_type != Some("assistant/message") && record_type != Some("assistant/attempt") {
            continue;
        }
        let Some(stream) = record
            .get("data")
            .and_then(Value::as_object)
            .and_then(|data| data.get("stream"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let finished = stream.iter().any(|member| {
            member.get("type").and_then(Value::as_str) == Some("chunk")
                && member
                    .get("chunk")
                    .and_then(|chunk| chunk.get("type"))
                    .and_then(Value::as_str)
                    == Some("finish")
        });
        if !finished {
            return Err(ParityError::Replay(format!(
                "stream {} has no finish chunk; a replay override is required",
                streams.len() + 1
            )));
        }
        streams.push(Value::Array(stream.clone()));
    }
    if streams.is_empty() {
        return Err(ParityError::Replay(
            "the fixture carries no assistant stream".to_string(),
        ));
    }
    Ok(json!({ "streams": streams }))
}

/// Canonical successful stream from the complete, persisted summary output.
fn compaction_stream(data: &Value) -> Result<Value, ParityError> {
    let output = data["rawOutput"].as_array().ok_or_else(|| {
        ParityError::Replay("compaction/summary marks an LLM stream call without rawOutput".into())
    })?;
    let mut records = Vec::new();
    let mut push = |chunk: Value| {
        records.push(json!({"type": "chunk", "time": 0, "chunk": chunk}));
    };
    for (index, block) in output.iter().enumerate() {
        let block_type = block["type"]
            .as_str()
            .ok_or_else(|| ParityError::Replay("compaction rawOutput block has no type".into()))?;
        push(json!({"type":"block-start","index":index,"blockType":block_type}));
        push(json!({"type":"block-end","index":index,"block":block}));
    }
    if let Some(usage) = data.get("usage") {
        push(json!({"type":"usage","usage":usage}));
    }
    push(json!({"type":"finish","reason":{"kind":"stop"}}));
    Ok(Value::Array(records))
}

/// Initial profile settings recorded by the fixture.
pub struct FixtureProfile {
    /// Model routed by the first request.
    pub model: String,
    /// File policy of the recorded session.
    pub sandbox_mode: String,
}

/// Extract the runtime inputs shared by command-bearing and prompt-only fixtures.
pub fn fixture_profile(raw_log: &str) -> Result<FixtureProfile, ParityError> {
    let records = parse_jsonl(raw_log, "<replay-input>")?;
    let model = records
        .iter()
        .filter(|record| record["type"] == "request/header")
        .find_map(|record| record["data"]["header"]["config"]["model"].as_str())
        .ok_or_else(|| ParityError::Replay("the fixture carries no request/header model".into()))?;
    let sandbox_mode = records
        .iter()
        .filter(|record| record["type"] == "sandbox/mode")
        .find_map(|record| record["data"]["mode"].as_str())
        .ok_or_else(|| ParityError::Replay("the fixture carries no initial sandbox/mode".into()))?;
    Ok(FixtureProfile {
        model: model.to_owned(),
        sandbox_mode: sandbox_mode.to_owned(),
    })
}

/// One turn of the recorded SDK conversation (`SdkAction` for turn actions).
#[derive(Debug, Clone)]
pub struct TurnAction {
    /// The 1-based turn number.
    pub turn: u64,
    /// The user-authored prompt content blocks of the turn, when the turn was
    /// driven by one.
    pub content: Option<Vec<Value>>,
    /// Explicit caller zone, if the authored message carries one.
    pub time_zone: Option<String>,
}

/// A recorded caller input.
#[derive(Debug, Clone)]
pub enum SdkAction {
    /// An ordinary model turn.
    Turn(TurnAction),
    /// A native user command issued between model turns.
    StandaloneCommand(String),
}

/// Extract caller inputs in chronological order. In-turn commands belong to
/// the scenario's own runtime hooks.
pub fn sdk_actions(
    raw_log: &str,
    replay_standalone_commands: bool,
) -> Result<Vec<SdkAction>, ParityError> {
    let records = parse_jsonl(raw_log, "<replay-input>")?;
    let mut actions = Vec::new();
    let mut current: Option<TurnAction> = None;
    for record in &records {
        let record_type = record.get("type").and_then(Value::as_str);
        match record_type {
            Some("command/run") if replay_standalone_commands && current.is_none() => {
                let data = &record["data"];
                if data["source"]["kind"] != "user" {
                    continue;
                }
                let name = data["name"].as_str().ok_or_else(|| {
                    ParityError::Replay("standalone command/run has no name".into())
                })?;
                let args = data["args"].as_str().ok_or_else(|| {
                    ParityError::Replay("standalone command/run has no string arguments".into())
                })?;
                actions.push(SdkAction::StandaloneCommand(format!("/{name}{args}")));
            }
            Some("turn/start") => {
                let turn = record
                    .get("data")
                    .and_then(|data| data.get("turn"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ParityError::Replay("turn/start has no turn".to_string()))?;
                current = Some(TurnAction {
                    turn,
                    content: None,
                    time_zone: None,
                });
            }
            Some("user/message") => {
                let data = record.get("data").and_then(Value::as_object);
                let is_user = data
                    .and_then(|data| data.get("source"))
                    .and_then(|source| source.get("kind"))
                    .and_then(Value::as_str)
                    == Some("user");
                let content = data
                    .and_then(|data| data.get("content"))
                    .and_then(Value::as_array);
                if let (Some(action), Some(content)) = (current.as_mut(), content)
                    && action.content.is_none()
                    && is_user
                {
                    action.content = Some(content.clone());
                    action.time_zone = record["data"]["source"]["clientTimeZone"]
                        .as_str()
                        .map(str::to_owned);
                }
            }
            Some("turn/end") => {
                if let Some(action) = current.take() {
                    actions.push(SdkAction::Turn(action));
                }
            }
            _ => {}
        }
    }
    Ok(actions)
}
