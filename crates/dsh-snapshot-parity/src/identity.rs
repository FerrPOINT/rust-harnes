//! Port of `packages/test-support/session-snapshot/src/identity.ts`:
//! relationship-preserving identity redaction for committed session
//! snapshots.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::error::{ParityError, parse_jsonl};

/// The identity token kinds of the canonical `{{kind:N}}` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IdentityKind {
    Session,
    Message,
    Approval,
    Workflow,
    Command,
    Rpc,
    Retry,
    Id,
}

impl IdentityKind {
    fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Message => "message",
            Self::Approval => "approval",
            Self::Workflow => "workflow",
            Self::Command => "command",
            Self::Rpc => "rpc",
            Self::Retry => "retry",
            Self::Id => "id",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "session" => Some(Self::Session),
            "message" => Some(Self::Message),
            "approval" => Some(Self::Approval),
            "workflow" => Some(Self::Workflow),
            "command" => Some(Self::Command),
            "rpc" => Some(Self::Rpc),
            "retry" => Some(Self::Retry),
            "id" => Some(Self::Id),
            _ => None,
        }
    }
}

/// The compiled patterns of the redaction.
struct Patterns {
    uuid_fragment: regex::Regex,
    short_job_id: regex::Regex,
    legacy_token: regex::Regex,
    canonical_token: regex::Regex,
    as_message: regex::Regex,
    anonymous_user: regex::Regex,
}

impl Patterns {
    fn new() -> Result<Self, ParityError> {
        let build = |name: &'static str, source: &str| {
            regex::Regex::new(source).map_err(|source| ParityError::Pattern { name, source })
        };
        Ok(Self {
            uuid_fragment: build(
                "uuid-fragment",
                r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            )?,
            short_job_id: build("short-job-id", r"(?i)-[0-9a-f]{16}$")?,
            legacy_token: build("legacy-token", r"^\{\{(?:sessionId|messageId)\}\}$")?,
            canonical_token: build(
                "canonical-token",
                r"^\{\{(session|message|approval|workflow|command|rpc|retry|id):([1-9]\d*)\}\}$",
            )?,
            as_message: build("as-message", r"(?i)\bas message ([0-9a-f-]{36})\b")?,
            anonymous_user: build("anonymous-user", r"(?i)\bAnonymous user: ([0-9a-f-]{36})\b")?,
        })
    }
}

/// One parsed log: records plus whether the source ended with a newline.
struct ParsedLog {
    records: Vec<Value>,
    trailing_newline: bool,
}

fn parse_log(log: &str) -> Result<ParsedLog, ParityError> {
    Ok(ParsedLog {
        records: parse_jsonl(log, "<identity>")?,
        trailing_newline: log.ends_with('\n'),
    })
}

fn is_record(value: &Value) -> bool {
    value.as_object().is_some()
}

/// The id of a value shaped like a message (id + role + content + source).
fn message_id(value: &Value) -> Option<&str> {
    let object = value.as_object()?;
    let id = object.get("id").and_then(Value::as_str)?;
    object.get("role").and_then(Value::as_str)?;
    object.get("content").and_then(Value::as_array)?;
    object.get("source").filter(|source| is_record(source))?;
    Some(id)
}

fn redacted_candidate(value: &str, patterns: &Patterns) -> bool {
    patterns.uuid_fragment.is_match(value)
        || patterns.short_job_id.is_match(value)
        || patterns.legacy_token.is_match(value)
        || patterns.canonical_token.is_match(value)
}

/// `(?:^id$|Id$|Ids$)`.
fn is_id_key(key: &str) -> bool {
    key == "id" || key.ends_with("Id") || key.ends_with("Ids")
}

/// Replace volatile opaque ids while preserving equality relationships across
/// a parent and its child logs (`redactSessionSnapshotIds`).
pub fn redact_session_snapshot_ids(logs: &[String]) -> Result<Vec<String>, ParityError> {
    let patterns = Patterns::new()?;
    let parsed: Vec<ParsedLog> = logs
        .iter()
        .map(|log| parse_log(log))
        .collect::<Result<_, _>>()?;
    let mut token_by_value: HashMap<String, String> = HashMap::new();
    let mut next_by_kind: HashMap<IdentityKind, u64> = HashMap::new();

    let mut claim = |value: &Value, kind: IdentityKind, always: bool, patterns: &Patterns| {
        let Some(value) = value.as_str() else { return };
        if value.is_empty() || token_by_value.contains_key(value) {
            return;
        }
        if !always && !redacted_candidate(value, patterns) {
            return;
        }
        if let Some(canonical) = patterns.canonical_token.captures(value) {
            let canonical_kind = IdentityKind::from_name(&canonical[1]);
            let ordinal = canonical[2].parse::<u64>().unwrap_or(0);
            if let Some(canonical_kind) = canonical_kind {
                let entry = next_by_kind.entry(canonical_kind).or_insert(0);
                *entry = (*entry).max(ordinal);
            }
            token_by_value.insert(value.to_string(), value.to_string());
            return;
        }
        let next = next_by_kind.get(&kind).copied().unwrap_or(0) + 1;
        next_by_kind.insert(kind, next);
        token_by_value.insert(value.to_string(), format!("{{{{{}:{next}}}}}", kind.name()));
    };

    for log in &parsed {
        if let Some(header) = log.records.first()
            && header.get("type").and_then(Value::as_str) == Some("session")
            && let Some(id) = header.get("id")
        {
            claim(id, IdentityKind::Session, true, &patterns);
        }
    }

    // `collect` in the source: claims message ids, scoped key-based ids, and
    // the two embedded prose forms.
    fn collect(
        value: &Value,
        record_type: Option<&str>,
        patterns: &Patterns,
        claim: &mut dyn FnMut(&Value, IdentityKind, bool),
    ) {
        if let Some(text) = value.as_str() {
            for captures in patterns.as_message.captures_iter(text) {
                claim(
                    &Value::String(captures[1].to_string()),
                    IdentityKind::Message,
                    false,
                );
            }
            for captures in patterns.anonymous_user.captures_iter(text) {
                claim(
                    &Value::String(captures[1].to_string()),
                    IdentityKind::Id,
                    false,
                );
            }
            return;
        }
        if let Some(array) = value.as_array() {
            for item in array {
                collect(item, record_type, patterns, claim);
            }
            return;
        }
        let Some(object) = value.as_object() else {
            return;
        };
        if let Some(id) = message_id(value) {
            claim(&Value::String(id.to_string()), IdentityKind::Message, false);
        }
        for (child_key, item) in object {
            if matches!(record_type, Some("approval/asked" | "approval/decided")) {
                if child_key == "id" {
                    claim(item, IdentityKind::Approval, false);
                }
            } else if child_key == "commandId" {
                claim(item, IdentityKind::Command, true);
            } else if child_key == "rpcId" {
                claim(item, IdentityKind::Rpc, true);
            } else if child_key == "retryId" {
                claim(item, IdentityKind::Retry, false);
            } else if child_key == "runId" {
                claim(item, IdentityKind::Workflow, false);
            } else if is_id_key(child_key) {
                claim(item, IdentityKind::Id, false);
            }
            collect(item, record_type, patterns, claim);
        }
    }

    for log in &parsed {
        for record in &log.records {
            if record.get("type").and_then(Value::as_str) == Some("feedback/message-put")
                && let Some(version) = record
                    .get("data")
                    .filter(|data| is_record(data))
                    .and_then(|data| data.get("item"))
                    .filter(|item| is_record(item))
                    .and_then(|item| item.get("version"))
            {
                claim(version, IdentityKind::Id, false, &patterns);
            }
            let record_type = record.get("type").and_then(Value::as_str);
            let mut claim_fn = |value: &Value, kind: IdentityKind, always: bool| {
                claim(value, kind, always, &patterns)
            };
            collect(record, record_type, &patterns, &mut claim_fn);
        }
    }

    let mut replacements: Vec<(&String, &String)> = token_by_value.iter().collect();
    replacements.sort_by(|(left, _), (right, _)| right.len().cmp(&left.len()));

    fn replace(
        value: &Value,
        token_by_value: &HashMap<String, String>,
        replacements: &[(&String, &String)],
    ) -> Value {
        if let Some(text) = value.as_str() {
            if let Some(exact) = token_by_value.get(text) {
                return Value::String(exact.clone());
            }
            let mut output = text.to_string();
            for (source, token) in replacements {
                output = output.replace(source.as_str(), token.as_str());
            }
            return Value::String(output);
        }
        if let Some(array) = value.as_array() {
            return Value::Array(
                array
                    .iter()
                    .map(|item| replace(item, token_by_value, replacements))
                    .collect(),
            );
        }
        if let Some(object) = value.as_object() {
            return Value::Object(
                object
                    .iter()
                    .map(|(key, item)| (key.clone(), replace(item, token_by_value, replacements)))
                    .collect::<Map<String, Value>>(),
            );
        }
        value.clone()
    }

    Ok(parsed
        .iter()
        .map(|log| {
            let content = log
                .records
                .iter()
                .map(|record| {
                    serde_json::to_string(&replace(record, &token_by_value, &replacements))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n");
            if log.trailing_newline {
                format!("{content}\n")
            } else {
                content
            }
        })
        .collect())
}
