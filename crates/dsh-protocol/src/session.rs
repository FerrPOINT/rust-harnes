//! Line-level session log types: the physical header record, the open
//! `plugin:*` record and the [`SessionRecord`] dispatch (`session-header.json`,
//! `plugin-record.json`, `index.json`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;

use crate::const_str::const_string;
use crate::events::SessionEvent;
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

/// Open `plugin:*` record (`plugin-record.json`).
///
/// Plugin records never enter the core `SessionEvent` vocabulary; the owning
/// plugin validates its own `data` payload. Convention: writers mark them
/// `ignorable: true`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRecord {
    /// Record type; matches `^plugin:[a-z0-9][a-z0-9._-]*(/[a-z0-9][a-z0-9._-]*)*$`.
    #[serde(rename = "type")]
    pub record_type: String,
    /// Position in the physical log.
    pub seq: SessionSeq,
    /// Record timestamp.
    pub time: TimestampMs,
    /// Owner-validated payload; unknown to the core.
    pub data: Value,
    /// Marks the record safe to skip (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
}

/// One line of a session log: the header row, a core event or a plugin
/// record.
///
/// An event whose `type` is not in the core vocabulary and is not a
/// `plugin:*` record fails deserialization with an `unknown variant` error,
/// per `index.json` (such events are rejected at restore unless the envelope
/// carries `ignorable: true`; skipping them is a reader decision).
#[derive(Debug, Clone, PartialEq)]
pub enum SessionRecord {
    /// Physical header row (first line).
    Header(SessionHeader),
    /// Core session event (boxed: the event union is much larger than the
    /// header/plugin variants).
    Event(Box<SessionEvent>),
    /// Open `plugin:*` record.
    Plugin(PluginRecord),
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
}

#[derive(Deserialize)]
struct RecordProbe {
    #[serde(rename = "type")]
    record_type: Option<String>,
    version: Option<u64>,
}

fn check_version(version: Option<u64>) -> Result<(), SessionRecordError> {
    match version {
        Some(found) if found != SESSION_FORMAT_VERSION => {
            Err(SessionRecordError::UnsupportedVersion {
                found,
                expected: SESSION_FORMAT_VERSION,
            })
        }
        _ => Ok(()),
    }
}

/// Parses one line of a session log.
///
/// Dispatch order: `type == "session"` → header (with the v4 version gate);
/// `type` starting with `plugin:` → open plugin record; anything else → core
/// [`SessionEvent`], where an unknown `type` is a deserialization error.
pub fn parse_session_record(line: &str) -> Result<SessionRecord, SessionRecordError> {
    let probe: RecordProbe =
        serde_json::from_str(line).map_err(SessionRecordError::InvalidRecord)?;
    let kind = probe
        .record_type
        .as_deref()
        .ok_or(SessionRecordError::MissingType)?;
    match kind {
        "session" => {
            check_version(probe.version)?;
            Ok(SessionRecord::Header(serde_json::from_str(line)?))
        }
        plugin if plugin.starts_with("plugin:") => {
            Ok(SessionRecord::Plugin(serde_json::from_str(line)?))
        }
        _ => Ok(SessionRecord::Event(Box::new(serde_json::from_str(line)?))),
    }
}

impl SessionRecord {
    /// Parses one line of a session log from an owned JSON value.
    pub fn from_value(value: Value) -> Result<Self, SessionRecordError> {
        let probe: RecordProbe =
            RecordProbe::deserialize(&value).map_err(SessionRecordError::InvalidRecord)?;
        let kind = probe
            .record_type
            .as_deref()
            .ok_or(SessionRecordError::MissingType)?;
        match kind {
            "session" => {
                check_version(probe.version)?;
                Ok(SessionRecord::Header(serde_json::from_value(value)?))
            }
            plugin if plugin.starts_with("plugin:") => {
                Ok(SessionRecord::Plugin(serde_json::from_value(value)?))
            }
            _ => Ok(SessionRecord::Event(Box::new(serde_json::from_value(
                value,
            )?))),
        }
    }
}

impl Serialize for SessionRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Header(header) => header.serialize(serializer),
            Self::Event(event) => event.serialize(serializer),
            Self::Plugin(record) => record.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SessionRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(value).map_err(serde::de::Error::custom)
    }
}
