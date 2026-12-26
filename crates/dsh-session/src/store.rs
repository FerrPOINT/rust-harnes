//! Backend-shared storage contract: the store/handle traits and the shared
//! validation, ported from TS `session-persistence` (`index.ts`, `handle.ts`,
//! `storage-contract.ts`).
//!
//! Storage semantics shared by every backend: records are contiguous from seq
//! 0 and never rewritten; a torn physical tail is never returned to a reader
//! and is truncated by the write path before its first append; reads validate
//! current-format records and refuse unknown required event types.
//! `append` persists best-effort; `flush` is the durability barrier.

use async_trait::async_trait;
use dsh_protocol::ids::SessionId;
use dsh_protocol::session::{SessionHeader, SessionRecord, SessionRecordError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::CURRENT_FORMAT_VERSION;
use crate::error::SessionError;

/// Log access granted by an open (TS `SessionAccess`). `Write` is read-write:
/// the session's single mutator, which also reads its own log. `Read` only
/// observes — it never takes ownership and works while another handle or
/// process holds `Write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionAccess {
    /// Read-only observation.
    Read,
    /// Single-writer mutation.
    Write,
}

impl SessionAccess {
    /// The TS wire spelling of the access mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// Header-only format classification of a stored log (TS `formatStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FormatStatus {
    /// The stored log is in the current format.
    Current,
    /// The stored log needs migration before use.
    MigrationRequired,
}

/// Backend kind of a [`SessionLocation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocationKind {
    /// Filesystem JSONL backend.
    Jsonl,
    /// SQLite database backend.
    Sqlite,
}

/// Backend-resolved location of the selected materialized per-session
/// artifact, for diagnostics and export (TS `SessionLocation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLocation {
    /// Backend kind.
    pub kind: LocationKind,
    /// Artifact path (a database file for SQLite).
    pub path: String,
}

/// Lightweight stored-session observation returned by [`SessionStore::stat`]
/// and [`SessionStore::list`] without reading the full event log (TS
/// `SessionPersistenceSnapshot`).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    /// Stored metadata for one stored session.
    pub header: SessionHeader,
    /// Header-only format classification; absent without versioned artifact
    /// metadata.
    pub format_status: Option<FormatStatus>,
    /// Opaque change token: equal revisions from the same store instance and
    /// session id may be treated as an unchanged log; unequal revisions
    /// promise nothing.
    pub revision: String,
    /// Logical event count, when the backend can provide it cheaply from
    /// metadata; otherwise absent.
    pub event_count: Option<u64>,
    /// Physical artifact byte size, when the backend can provide it cheaply;
    /// otherwise absent.
    pub size_bytes: Option<u64>,
    /// Backend-resolved location of the selected materialized per-session
    /// artifact; absent when the backend has no materialized per-session file.
    pub location: Option<SessionLocation>,
}

/// Fork history durably stored before creation resolves (TS
/// `SessionPersistenceCreateOptions.parentSource`). `events` is the complete
/// child history from seq 0: the parent's stored prefix through `end_seq`,
/// then the child's own records. When the header is seeded, the events include
/// an inherited `session/end-seed` marker at `inherited_event_count`.
#[derive(Debug, Clone)]
pub struct ParentSource {
    /// Parent session identity.
    pub session_id: SessionId,
    /// Exclusive end of the parent prefix within `events`.
    pub end_seq: u64,
    /// Complete child history from seq 0.
    pub events: Vec<SessionRecord>,
}

/// Options for [`SessionStore::create`] (TS `SessionPersistenceCreateOptions`,
/// without cancellation).
#[derive(Debug, Default, Clone)]
pub struct CreateOptions {
    /// Exact fork-inherited prefix length. Required when `header.is_seeded` is
    /// true and must be omitted (or `0`) otherwise; the backend refuses a
    /// mismatch at create.
    pub inherited_event_count: Option<u64>,
    /// Fork history to store before creation resolves; omission creates an
    /// empty stored session.
    pub parent_source: Option<ParentSource>,
}

/// Durable append-only session storage addressed through per-session handles
/// (TS `SessionPersistence`). All futures are `Send`; implementers document
/// their concurrency model.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Create a new stored session and take its write ownership.
    ///
    /// With `parent_source` in the options, store the complete fork history
    /// before resolving. A failed creation releases acquired write ownership;
    /// already committed history remains stored.
    ///
    /// # Errors
    /// - [`SessionError::AlreadyExists`] when the id already exists.
    /// - [`SessionError::InvalidInput`] for an inconsistent header/seed
    ///   contract.
    async fn create(
        &self,
        header: &SessionHeader,
        options: CreateOptions,
    ) -> Result<Box<dyn SessionHandle>, SessionError>;

    /// Open an existing stored session.
    ///
    /// Returned `Read` handles retain no write ownership and work while
    /// another handle (or process) holds write ownership. `Write` atomically
    /// claims single-writer ownership; an existing active owner rejects.
    ///
    /// # Errors
    /// - [`SessionError::NotFound`] when the session does not exist.
    /// - [`SessionError::AlreadyOwned`] for `Write` when ownership is taken.
    async fn open(
        &self,
        id: &SessionId,
        access: SessionAccess,
    ) -> Result<Box<dyn SessionHandle>, SessionError>;

    /// Observe one stored session without reading its event log or taking
    /// ownership. Returns `None` when the session does not exist.
    async fn stat(&self, id: &SessionId) -> Result<Option<SessionSnapshot>, SessionError>;

    /// List every stored session visible to this process, in no promised
    /// order.
    async fn list(&self) -> Result<Vec<SessionSnapshot>, SessionError>;
}

/// One open channel onto a stored session (TS `SessionHandle`).
///
/// A handle is single-owner state, not a shared service: `read` never
/// backtracks below what this handle already observed, a `Write` handle reads
/// its own successful appends, and `close` is the one teardown (idempotent).
/// Every operation on a closed handle fails with
/// [`SessionError::HandleClosed`].
#[async_trait]
pub trait SessionHandle: Send + Sync {
    /// The stored session this handle addresses.
    fn id(&self) -> &SessionId;
    /// The immutable stored header, fixed at `create`/`open`.
    fn header(&self) -> &SessionHeader;
    /// Exact fork-inherited prefix length stored with the log; `0` when the
    /// header is not seeded.
    fn inherited_event_count(&self) -> u64;
    /// Whether this handle may mutate the log.
    fn access(&self) -> SessionAccess;

    /// Read a slice of the valid contiguous logical log: records from
    /// `offset` (default 0 when called with the full range), at most `length`
    /// entries (`None` returns the rest of the log). An offset at or past the
    /// end returns an empty list. A torn physical tail is never returned.
    async fn read(
        &self,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Vec<SessionRecord>, SessionError>;

    /// Append a contiguous batch continuing the current logical end. The
    /// first record's seq MUST equal the stored next-seq; committed records
    /// are never rewritten. Header rows are refused. On resolution the batch
    /// is accepted, ordered, and visible to reads on this backend instance;
    /// only a resolved [`SessionHandle::flush`] promises it survives a crash.
    async fn append(&self, records: &[SessionRecord]) -> Result<(), SessionError>;

    /// The durability barrier — the one operation that promises storage: on
    /// resolution every acknowledged append is durable.
    async fn flush(&self) -> Result<(), SessionError>;

    /// Release the handle: a read handle frees local resources; a write
    /// handle completes pending durability and releases write ownership.
    /// Idempotent.
    async fn close(&self) -> Result<(), SessionError>;
}

/// Validate the create-time contract shared by every backend (TS
/// `materializeCreateHeader` plus the seed-parent rules of `create`).
/// Returns the resolved inherited-event count (`0` unless seeded).
pub(crate) fn validate_create(
    header: &SessionHeader,
    options: &CreateOptions,
) -> Result<u64, SessionError> {
    if header.version != CURRENT_FORMAT_VERSION {
        return Err(SessionError::InvalidInput(format!(
            "session metadata version must be {CURRENT_FORMAT_VERSION}, got {}",
            header.version
        )));
    }
    if header.created_at.0 < 0 {
        return Err(SessionError::InvalidInput(
            "session metadata createdAt must be a non-negative integer".to_string(),
        ));
    }
    let inherited = match options.inherited_event_count {
        Some(count) if header.is_seeded => count,
        Some(0) | None => 0,
        Some(count) => {
            return Err(SessionError::InvalidInput(format!(
                "inheritedEventCount {count} is only valid for a seeded session header"
            )));
        }
    };
    if let Some(parent) = &options.parent_source {
        validate_dense(parent.session_id.as_str(), &parent.events)?;
        if parent.end_seq > parent.events.len() as u64 {
            return Err(SessionError::InvalidInput(format!(
                "parent prefix end {} exceeds the supplied fork history length {}",
                parent.end_seq,
                parent.events.len()
            )));
        }
        if inherited > parent.events.len() as u64 {
            return Err(SessionError::InvalidInput(format!(
                "inheritedEventCount {inherited} exceeds the supplied fork history length {}",
                parent.events.len()
            )));
        }
        if header.is_seeded {
            let marker = parent.events.get(inherited as usize);
            let is_seed_marker = matches!(
                marker,
                Some(SessionRecord::Event(event))
                    if matches!(
                        &event.kind,
                        dsh_protocol::events::SessionEventKind::SessionEndSeed(data)
                            if data.inherited == Some(true)
                    )
            );
            if !is_seed_marker {
                return Err(SessionError::InvalidInput(format!(
                    "seeded fork history must carry an inherited session/end-seed marker at seq \
                     {inherited}"
                )));
            }
        }
    } else if header.is_seeded && inherited > 0 {
        return Err(SessionError::InvalidInput(
            "a seeded session without parentSource may only inherit zero events".to_string(),
        ));
    }
    Ok(inherited)
}

/// Admit a logical event on both backends. Unknown required records are
/// distinguished from malformed records of known types.
pub(crate) fn decode_stored_record(id: &str, value: Value) -> Result<SessionRecord, SessionError> {
    let seq = value.get("seq").and_then(Value::as_u64);
    match SessionRecord::from_value(value) {
        Ok(SessionRecord::Header(_)) => Err(SessionError::Corruption(
            "header row after the first line".to_string(),
        )),
        Ok(record) => Ok(record),
        Err(SessionRecordError::UnknownRequiredType(kind)) => {
            Err(SessionError::FormatUnsupported(format!(
                "session {id:?} contains event type {kind:?} (seq {}) unknown to this harness and not marked ignorable; refusing to interpret the log",
                seq.map_or_else(|| "?".to_string(), |seq| seq.to_string()),
            )))
        }
        Err(error) => Err(SessionError::Corruption(format!(
            "stored session {id:?} failed validation: {error}"
        ))),
    }
}

/// Validate one append batch: no header rows, dense continuation of the stored
/// cursor (TS `assertContiguous`).
pub(crate) fn validate_append_batch(
    id: &str,
    batch: &[SessionRecord],
    cursor: u64,
) -> Result<(), SessionError> {
    for (index, record) in batch.iter().enumerate() {
        let Some((seq, _)) = record.coordinates() else {
            return Err(SessionError::InvalidInput(
                "append batch must not contain a header row".to_string(),
            ));
        };
        let expected = cursor + index as u64;
        if seq.0 != expected {
            return Err(SessionError::AppendSeqMismatch {
                session_id: id.to_string(),
                expected,
                index,
                got: seq.0,
            });
        }
    }
    Ok(())
}

/// Require dense record seqs from 0 (used for fork histories).
fn validate_dense(id: &str, records: &[SessionRecord]) -> Result<(), SessionError> {
    validate_append_batch(id, records, 0)
}
