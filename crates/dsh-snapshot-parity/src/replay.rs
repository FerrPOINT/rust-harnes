//! Replay-script derivation from a recorded session fixture (the
//! `deriveReplayScript` extraction of `@deepseek-ai/dsh-llm-replay`) and the
//! turn-action extraction of the TS snapshot driver (`sdkActions` of
//! `snapshots/sdk/sdk.snapshot.ts`).
//!
//! Only the extraction path the phase-2 corpus uses is ported: embedded
//! `data.stream` records of `assistant/message` and `assistant/attempt`
//! events, copied verbatim into the `--replay` script. Replay overrides,
//! synthetic compaction streams, and command actions are out of scope (the
//! corpus has none).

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

/// The model id the fixture's root request routed to (`request/header`).
pub fn fixture_model(raw_log: &str) -> Result<String, ParityError> {
    let records = parse_jsonl(raw_log, "<replay-input>")?;
    for record in &records {
        if record.get("type").and_then(Value::as_str) != Some("request/header") {
            continue;
        }
        if let Some(model) = record
            .get("data")
            .and_then(|data| data.get("header"))
            .and_then(|header| header.get("config"))
            .and_then(|config| config.get("model"))
            .and_then(Value::as_str)
        {
            return Ok(model.to_string());
        }
    }
    Err(ParityError::Replay(
        "the fixture carries no request/header config".to_string(),
    ))
}

/// One turn of the recorded SDK conversation (`SdkAction` for turn actions).
#[derive(Debug, Clone)]
pub struct TurnAction {
    /// The 1-based turn number.
    pub turn: u64,
    /// The user-authored prompt content blocks of the turn, when the turn was
    /// driven by one.
    pub content: Option<Vec<Value>>,
}

/// Extract turn actions in recorded order (`sdkActions`, turn actions only;
/// the corpus has no standalone commands).
pub fn sdk_actions(raw_log: &str) -> Result<Vec<TurnAction>, ParityError> {
    let records = parse_jsonl(raw_log, "<replay-input>")?;
    let mut actions = Vec::new();
    let mut current: Option<TurnAction> = None;
    for record in &records {
        let record_type = record.get("type").and_then(Value::as_str);
        match record_type {
            Some("turn/start") => {
                let turn = record
                    .get("data")
                    .and_then(|data| data.get("turn"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ParityError::Replay("turn/start has no turn".to_string()))?;
                current = Some(TurnAction {
                    turn,
                    content: None,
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
                }
            }
            Some("turn/end") => {
                if let Some(action) = current.take() {
                    actions.push(action);
                }
            }
            _ => {}
        }
    }
    Ok(actions)
}
