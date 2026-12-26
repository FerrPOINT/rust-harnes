//! Line-level session log types: the physical header record, the open
//! `plugin:*` record and the [`SessionRecord`] dispatch (`session-header.json`,
//! `plugin-record.json`, `index.json`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;

use crate::const_str::const_string;
use crate::events::{SessionEvent, SessionEventKind};
use crate::ids::{SessionId, SessionSeq, TimestampMs};

const_string!(/// `type` tag of the physical header row (`"session"`).
SessionHeaderType = "session");

/// Current session format version (`SESSION_FORMAT_VERSION`).
pub const SESSION_FORMAT_VERSION: u64 = 4;

/// Physical header record — the first row of every session log
/// (`session-header.json`). Not a `SessionEvent`.
///
/// Deserialization accepts any `version`; the version gate lives in
/// [`parse_session_record`], which rejects pre-v4 logs with
/// [`SessionRecordError::UnsupportedVersion`]. Reading and migrating old
/// versions (v0-v3) is the session crate's business, not this crate's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionHeader {
    /// Row tag (`session`).
    #[serde(rename = "type")]
    pub record_type: SessionHeaderType,
    /// Session format version.
    pub version: u64,
    /// Session id.
    pub id: SessionId,
    /// Session creation time.
    pub created_at: TimestampMs,
    /// Canonical absolute working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Parent session id (forks and subagents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<SessionId>,
    /// Whether the log contains a fork-inherited event prefix.
    pub is_seeded: bool,
    /// Origin of a non-root session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
    /// Delegation depth (required by the released v4 reader).
    pub delegation_depth: u64,
    /// Agent preset, when one was selected at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_preset: Option<String>,
}

/// Origin of a non-root session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionOrigin {
    /// Subagent session.
    #[serde(rename = "subagent")]
    Subagent,
    /// Side session.
    #[serde(rename = "side")]
    Side,
}

/// Record whose type has no core semantics in this build. Its metadata is
/// retained for canonical history, migration and export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionRecord {
    /// Original event identity, including any plugin namespace.
    #[serde(rename = "type")]
    record_type: String,
    /// Position in the physical log.
    pub seq: SessionSeq,
    /// Record timestamp.
    pub time: TimestampMs,
    /// Owner-defined payload.
    pub data: Value,
    /// The producer explicitly allowed a reader without the extension to continue.
    #[serde(deserialize_with = "require_ignorable")]
    ignorable: bool,
    /// Original surface metadata. It has no effect on the core surface.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub surface_op: Option<Value>,
    /// References retained by the physical JSONL codec without applying them.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_event_seqs: Option<Vec<SessionSeq>>,
}

fn require_ignorable<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("extension must be ignorable"))
    }
}

/// Delegate even explicit null to the value type rather than treating it as absent.
fn present<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<V>, D::Error> {
    V::deserialize(deserializer).map(Some)
}

/// One canonical logical record, including events a reader may ignore.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionRecord {
    /// Physical header row (first line).
    Header(SessionHeader),
    /// Core session event (boxed because the event union is large).
    Event(Box<SessionEvent>),
    /// Extension record kept outside core projections.
    Extension(ExtensionRecord),
}

/// Error of [`parse_session_record`] and [`SessionRecord::from_value`].
#[derive(Debug, Error)]
pub enum SessionRecordError {
    /// The line is not valid JSON or violates the matched contract schema.
    #[error("invalid session record: {0}")]
    InvalidRecord(#[from] serde_json::Error),
    /// The header carries a session format version this crate does not model.
    /// Old logs (v0-v3) are migrated by the session crate, not by
    /// dsh-protocol.
    #[error("unsupported session format version: found {found}, expected {expected}")]
    UnsupportedVersion {
        /// Version found in the header row.
        found: u64,
        /// Version this crate models.
        expected: u64,
    },
    /// The line has no string `type` field.
    #[error("session record is missing a string \"type\" field")]
    MissingType,
    /// The type is outside this reader's vocabulary and cannot be skipped.
    #[error("unknown required session event type {0:?}")]
    UnknownRequiredType(String),
    /// The optional marker only permits the literal true.
    #[error("session record ignorable must be true when present")]
    InvalidIgnorable,
}

/// Parses one line of a session log using the canonical record dispatcher.
pub fn parse_session_record(line: &str) -> Result<SessionRecord, SessionRecordError> {
    SessionRecord::from_value(serde_json::from_str(line)?)
}

impl SessionRecord {
    /// Parses one logical record from an owned JSON value.
    pub fn from_value(value: Value) -> Result<Self, SessionRecordError> {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .ok_or(SessionRecordError::MissingType)?;
        if kind == "session" {
            if let Some(found) = value.get("version").and_then(Value::as_u64)
                && found != SESSION_FORMAT_VERSION
            {
                return Err(SessionRecordError::UnsupportedVersion {
                    found,
                    expected: SESSION_FORMAT_VERSION,
                });
            }
            return Ok(Self::Header(serde_json::from_value(value)?));
        }
        let ignorable = match value.get("ignorable") {
            Some(Value::Bool(true)) => true,
            None => false,
            Some(_) => return Err(SessionRecordError::InvalidIgnorable),
        };
        if SessionEventKind::ALL_TYPES.contains(&kind) {
            return Ok(Self::Event(Box::new(serde_json::from_value(value)?)));
        }
        if ignorable {
            Ok(Self::Extension(serde_json::from_value(value)?))
        } else {
            Err(SessionRecordError::UnknownRequiredType(kind.to_string()))
        }
    }

    /// The sequence and timestamp of an event, with no coordinates for the header.
    pub fn coordinates(&self) -> Option<(SessionSeq, TimestampMs)> {
        match self {
            Self::Header(_) => None,
            Self::Event(event) => Some((event.seq, event.time)),
            Self::Extension(record) => Some((record.seq, record.time)),
        }
    }
}

impl Serialize for SessionRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Header(header) => header.serialize(serializer),
            Self::Event(event) => event.serialize(serializer),
            Self::Extension(record) => record.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SessionRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(value).map_err(serde::de::Error::custom)
    }
}
