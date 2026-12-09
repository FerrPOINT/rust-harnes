//! SQLite backend, a focused port of TS `session-persistence-sqlite`.
//!
//! Records are stored as their canonical logical JSON (never the JSONL row
//! encoding — source coordinates stay flat arrays, exactly like the TS
//! codec). The schema is the simplified single-version port (`user_version`
//! 1; the TS segment/cold/derivations layers are not ported — see the crate
//! README):
//!
//! - `sessions(session_id TEXT PRIMARY KEY, header TEXT, inherited_count)`
//!   holds the immutable header and its exact fork-inherited prefix length;
//! - `events(session_id REFERENCES sessions, seq, record TEXT)` with
//!   `PRIMARY KEY (session_id, seq)` and append-only triggers against
//!   UPDATE/DELETE;
//! - `PRAGMA application_id = 0x44535043` ("DSPC") binds the file to this
//!   store; `user_version > 1` fails closed as written by a newer harness.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::ids::SessionId;
use dsh_protocol::session::{SessionHeader, SessionRecord};
use serde::Deserialize;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use tokio::sync::Mutex;

use crate::CURRENT_FORMAT_VERSION;
use crate::error::SessionError;
use crate::store::{
    CreateOptions, FormatStatus, SessionAccess, SessionHandle, SessionSnapshot, SessionStore,
    validate_append_batch, validate_create,
};

/// `PRAGMA application_id` binding a file to this store ("DSPC").
const APPLICATION_ID: i64 = 0x4453_5043;

/// Current simplified schema version (`PRAGMA user_version`).
const SCHEMA_VERSION: i64 = 1;

const INIT_SCHEMA: &[&str] = &[
    "CREATE TABLE sessions (\n  session_id TEXT NOT NULL PRIMARY KEY,\n  header TEXT NOT NULL,\n  inherited_count INTEGER NOT NULL CHECK (inherited_count >= 0)\n) STRICT",
    "CREATE TABLE events (\n  session_id TEXT NOT NULL REFERENCES sessions(session_id),\n  seq INTEGER NOT NULL CHECK (seq >= 0),\n  record TEXT NOT NULL,\n  PRIMARY KEY (session_id, seq)\n) STRICT",
    "CREATE TRIGGER events_no_update BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT, 'session events are append-only'); END",
    "CREATE TRIGGER events_no_delete BEFORE DELETE ON events BEGIN SELECT RAISE(ABORT, 'session events are append-only'); END",
];

/// SQLite session store (TS `SqliteSessionPersistence`).
pub struct SqliteStore {
    pool: SqlitePool,
    /// In-process single-writer claims, replacing the TS file lease.
    claims: Arc<std::sync::Mutex<HashSet<String>>>,
}

impl SqliteStore {
    /// Open (or create) a SQLite session store at `url` (`sqlite:path` or
    /// `sqlite::memory:`). A fresh file is initialized with the schema; a file
    /// carrying a foreign application id or a newer user version fails closed.
    pub async fn connect(url: &str) -> Result<Self, SessionError> {
        let options = SqliteConnectOptions::from_str(url)
            .map_err(|error| SessionError::InvalidInput(format!("invalid sqlite URL: {error}")))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            // A single connection keeps :memory: databases alive and
            // serializes the single-writer contract.
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(SessionError::Sql)?;
        let application_id: i64 = sqlx::query("PRAGMA application_id")
            .fetch_one(&pool)
            .await
            .map_err(SessionError::Sql)?
            .get(0);
        if application_id == 0 {
            sqlx::query(&format!("PRAGMA application_id = {APPLICATION_ID}"))
                .execute(&pool)
                .await
                .map_err(SessionError::Sql)?;
            for statement in INIT_SCHEMA {
                sqlx::query(statement)
                    .execute(&pool)
                    .await
                    .map_err(SessionError::Sql)?;
            }
            sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
                .execute(&pool)
                .await
                .map_err(SessionError::Sql)?;
        } else if application_id != APPLICATION_ID {
            return Err(SessionError::FormatUnsupported(format!(
                "sqlite file carries application_id {application_id:#x}, not a session store"
            )));
        }
        let user_version: i64 = sqlx::query("PRAGMA user_version")
            .fetch_one(&pool)
            .await
            .map_err(SessionError::Sql)?
            .get(0);
        if user_version > SCHEMA_VERSION {
            return Err(SessionError::FormatUnsupported(format!(
                "sqlite session store uses schema v{user_version}, but this harness reads only \
                 v{SCHEMA_VERSION}: the file was written by a newer harness"
            )));
        }
        if user_version == 0 {
            return Err(SessionError::Corruption(
                "sqlite session store carries the application id but no schema".to_string(),
            ));
        }
        Ok(Self {
            pool,
            claims: Arc::new(std::sync::Mutex::new(HashSet::new())),
        })
    }

    /// Claim write ownership of one id (in-process lease).
    fn claim(
        &self,
        id: &SessionId,
    ) -> Result<Arc<std::sync::Mutex<HashSet<String>>>, SessionError> {
        let claims = Arc::clone(&self.claims);
        let mut guard = claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let claimed = guard.insert(id.as_str().to_string());
        drop(guard);
        if !claimed {
            return Err(SessionError::AlreadyOwned {
                session_id: id.as_str().to_string(),
            });
        }
        Ok(claims)
    }

    fn release(&self, id: &str) {
        let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(id);
    }

    /// Read the stored metadata row of one session.
    async fn read_session_row(
        &self,
        id: &SessionId,
    ) -> Result<Option<(SessionHeader, u64)>, SessionError> {
        let row = sqlx::query("SELECT header, inherited_count FROM sessions WHERE session_id = ?")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(SessionError::Sql)?;
        let Some(row) = row else { return Ok(None) };
        let header_text: String = row.get(0);
        let inherited: i64 = row.get(1);
        let value: Value = serde_json::from_str(&header_text).map_err(|error| {
            SessionError::Corruption(format!("stored header is not JSON: {error}"))
        })?;
        let header = SessionHeader::deserialize(&value).map_err(|error| {
            SessionError::Corruption(format!("stored header failed validation: {error}"))
        })?;
        if header.id != *id {
            return Err(SessionError::Corruption(format!(
                "stored session identity mismatch: requested \"{id}\", header contains \"{}\"",
                header.id
            )));
        }
        Ok(Some((header, inherited as u64)))
    }

    /// Header-only snapshot of one stored row.
    async fn snapshot_of(
        &self,
        id: &str,
        header: SessionHeader,
    ) -> Result<SessionSnapshot, SessionError> {
        let row =
            sqlx::query("SELECT COUNT(*), COALESCE(MAX(seq), -1) FROM events WHERE session_id = ?")
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .map_err(SessionError::Sql)?;
        let count: i64 = row.get(0);
        let max_seq: i64 = row.get(1);
        Ok(SessionSnapshot {
            header,
            format_status: Some(FormatStatus::Current),
            revision: format!("{count}:{max_seq}"),
            event_count: Some(count as u64),
            size_bytes: None,
            // SQLite has no materialized per-session artifact (TS
            // SessionPersistenceSnapshot.location).
            location: None,
        })
    }
}

#[async_trait]
impl SessionStore for SqliteStore {
    async fn create(
        &self,
        header: &SessionHeader,
        options: CreateOptions,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let inherited = validate_create(header, &options)?;
        let existing = sqlx::query("SELECT 1 FROM sessions WHERE session_id = ?")
            .bind(header.id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(SessionError::Sql)?;
        if existing.is_some() {
            return Err(SessionError::AlreadyExists {
                session_id: header.id.as_str().to_string(),
            });
        }
        let claims = self.claim(&header.id)?;
        let header_json = serde_json::to_string(header).map_err(|error| {
            SessionError::InvalidInput(format!("header is not serializable: {error}"))
        })?;
        let records: &[SessionRecord] = options
            .parent_source
            .as_ref()
            .map_or(&[], |parent| &parent.events);
        let result = async {
            let mut transaction = self.pool.begin().await.map_err(SessionError::Sql)?;
            sqlx::query(
                "INSERT INTO sessions (session_id, header, inherited_count) VALUES (?, ?, ?)",
            )
            .bind(header.id.as_str())
            .bind(&header_json)
            .bind(inherited as i64)
            .execute(&mut *transaction)
            .await
            .map_err(SessionError::Sql)?;
            for record in records {
                insert_record(&mut transaction, header.id.as_str(), record).await?;
            }
            transaction.commit().await.map_err(SessionError::Sql)
        }
        .await;
        match result {
            Ok(()) => Ok(Box::new(SqliteHandle::new(
                self.pool.clone(),
                header.clone(),
                inherited,
                SessionAccess::Write,
                records.len() as u64,
                claims,
            ))),
            Err(error) => {
                self.release(header.id.as_str());
                Err(error)
            }
        }
    }

    async fn open(
        &self,
        id: &SessionId,
        access: SessionAccess,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let Some((header, inherited)) = self.read_session_row(id).await? else {
            return Err(SessionError::NotFound {
                session_id: id.as_str().to_string(),
            });
        };
        if header.version != CURRENT_FORMAT_VERSION {
            return Err(SessionError::FormatUnsupported(format!(
                "stored session \"{id}\" uses format v{}, but this harness reads only \
                 v{CURRENT_FORMAT_VERSION}",
                header.version
            )));
        }
        let cursor: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE session_id = ?")
            .bind(id.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(SessionError::Sql)?
            .get(0);
        let claims = match access {
            SessionAccess::Write => Some(self.claim(id)?),
            SessionAccess::Read => None,
        };
        Ok(Box::new(SqliteHandle::new(
            self.pool.clone(),
            header,
            inherited,
            access,
            cursor as u64,
            claims.unwrap_or_else(|| Arc::clone(&self.claims)),
        )))
    }

    async fn stat(&self, id: &SessionId) -> Result<Option<SessionSnapshot>, SessionError> {
        let Some((header, _inherited)) = self.read_session_row(id).await? else {
            return Ok(None);
        };
        Ok(Some(self.snapshot_of(id.as_str(), header).await?))
    }

    async fn list(&self) -> Result<Vec<SessionSnapshot>, SessionError> {
        let rows = sqlx::query("SELECT session_id, header FROM sessions")
            .fetch_all(&self.pool)
            .await
            .map_err(SessionError::Sql)?;
        let mut snapshots = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.get(0);
            let header_text: String = row.get(1);
            let value: Value = serde_json::from_str(&header_text).map_err(|error| {
                SessionError::Corruption(format!("stored header is not JSON: {error}"))
            })?;
            let header = SessionHeader::deserialize(&value).map_err(|error| {
                SessionError::Corruption(format!("stored header failed validation: {error}"))
            })?;
            snapshots.push(self.snapshot_of(&id, header).await?);
        }
        Ok(snapshots)
    }
}

/// Serialize and insert one record at its own seq.
async fn insert_record(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    record: &SessionRecord,
) -> Result<(), SessionError> {
    let seq = crate::migration::record_seq(record).ok_or_else(|| {
        SessionError::InvalidInput("append batch must not contain a header row".to_string())
    })?;
    let json = serde_json::to_string(record).map_err(|error| {
        SessionError::InvalidInput(format!("record is not serializable: {error}"))
    })?;
    sqlx::query("INSERT INTO events (session_id, seq, record) VALUES (?, ?, ?)")
        .bind(id)
        .bind(seq as i64)
        .bind(json)
        .execute(&mut **transaction)
        .await
        .map_err(SessionError::Sql)?;
    Ok(())
}

/// Decode one stored record row.
fn decode_record(id: &str, json: &str) -> Result<SessionRecord, SessionError> {
    let value: Value = serde_json::from_str(json)
        .map_err(|error| SessionError::Corruption(format!("stored record is not JSON: {error}")))?;
    SessionRecord::from_value(value).map_err(|error| {
        SessionError::Corruption(format!(
            "stored session \"{id}\" failed validation: {error}"
        ))
    })
}

/// One open channel of the SQLite backend.
struct SqliteHandle {
    pool: SqlitePool,
    header: SessionHeader,
    inherited: u64,
    access: SessionAccess,
    state: Mutex<HandleState>,
    claims: Arc<std::sync::Mutex<HashSet<String>>>,
}

struct HandleState {
    closed: bool,
    /// Next expected seq for appends; the observed count for reads.
    cursor: u64,
    /// Whether the claim set still owns this session (write handles).
    claimed: bool,
}

impl SqliteHandle {
    fn new(
        pool: SqlitePool,
        header: SessionHeader,
        inherited: u64,
        access: SessionAccess,
        cursor: u64,
        claims: Arc<std::sync::Mutex<HashSet<String>>>,
    ) -> Self {
        Self {
            pool,
            header,
            inherited,
            access,
            state: Mutex::new(HandleState {
                closed: false,
                cursor,
                claimed: access == SessionAccess::Write,
            }),
            claims,
        }
    }

    fn refuse_closed(
        &self,
        state: &HandleState,
        operation: &'static str,
    ) -> Result<(), SessionError> {
        if state.closed {
            return Err(SessionError::HandleClosed {
                session_id: self.header.id.as_str().to_string(),
                operation,
            });
        }
        Ok(())
    }

    fn refuse_read_only(&self, operation: &'static str) -> Result<(), SessionError> {
        if self.access == SessionAccess::Read {
            return Err(SessionError::ReadOnly {
                session_id: self.header.id.as_str().to_string(),
                operation,
            });
        }
        Ok(())
    }

    fn release_claim(&self, state: &mut HandleState) {
        if state.claimed {
            state.claimed = false;
            let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(self.header.id.as_str());
        }
    }

    /// Count the stored records of this session, enforcing the freshness
    /// contract (never backtrack below a prior observation).
    async fn observed_count(&self, state: &mut HandleState) -> Result<u64, SessionError> {
        let count: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE session_id = ?")
            .bind(self.header.id.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(SessionError::Sql)?
            .get(0);
        let count = count as u64;
        if count < state.cursor {
            return Err(SessionError::Corruption(format!(
                "session \"{}\" log shrank from {} to {count} records",
                self.header.id, state.cursor
            )));
        }
        state.cursor = count;
        Ok(count)
    }
}

#[async_trait]
impl SessionHandle for SqliteHandle {
    fn id(&self) -> &SessionId {
        &self.header.id
    }

    fn header(&self) -> &SessionHeader {
        &self.header
    }

    fn inherited_event_count(&self) -> u64 {
        self.inherited
    }

    fn access(&self) -> SessionAccess {
        self.access
    }

    async fn read(
        &self,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Vec<SessionRecord>, SessionError> {
        let mut state = self.state.lock().await;
        self.refuse_closed(&state, "read")?;
        let count = self.observed_count(&mut state).await?;
        if offset >= count {
            return Ok(Vec::new());
        }
        let limit = length.unwrap_or(count - offset).min(count - offset);
        let rows = sqlx::query(
            "SELECT record FROM events WHERE session_id = ? AND seq >= ? ORDER BY seq LIMIT ?",
        )
        .bind(self.header.id.as_str())
        .bind(offset as i64)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(SessionError::Sql)?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let json: String = row.get(0);
            records.push(decode_record(self.header.id.as_str(), &json)?);
        }
        Ok(records)
    }

    async fn append(&self, records: &[SessionRecord]) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        self.refuse_closed(&state, "append")?;
        self.refuse_read_only("append")?;
        validate_append_batch(self.header.id.as_str(), records, state.cursor)?;
        if records.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(SessionError::Sql)?;
        for record in records {
            insert_record(&mut transaction, self.header.id.as_str(), record).await?;
        }
        transaction.commit().await.map_err(SessionError::Sql)?;
        state.cursor += records.len() as u64;
        Ok(())
    }

    async fn flush(&self) -> Result<(), SessionError> {
        let state = self.state.lock().await;
        self.refuse_closed(&state, "flush")?;
        self.refuse_read_only("flush")?;
        // Every append commits its own autocommit transaction, so the barrier
        // is already satisfied (documented in the crate README).
        Ok(())
    }

    async fn close(&self) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        if state.closed {
            return Ok(());
        }
        state.closed = true;
        self.release_claim(&mut state);
        Ok(())
    }
}

impl Drop for SqliteHandle {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if state.claimed {
            state.claimed = false;
            let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(self.header.id.as_str());
        }
    }
}
