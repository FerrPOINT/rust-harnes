//! Filesystem JSONL backend, a focused port of TS `session-persistence-jsonl`
//! (uncompressed layout only).
//!
//! Layout: `root/<projectDir>/<encodeSegment(id)>/session[.vN].jsonl`, where
//! the project directory is `projectKey(cwd)` or `_no-cwd` for cwd-less
//! sessions. Session ids are path-encoded injectively over all UTF-16 strings,
//! so `../`, absolute paths, NUL and separators never reach the filesystem.
//!
//! The TS backend's zstd compression, segmented/cold storage and derived
//! readers are not ported; a `.zstd` artifact fails closed instead of being
//! silently ignored. The cross-process file lease is replaced by an
//! in-process claim set (documented in the crate README).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::ids::SessionId;
use dsh_protocol::session::SessionHeader;
use tokio::sync::Mutex;

use crate::CURRENT_FORMAT_VERSION;
use crate::error::SessionError;
use crate::migration::{
    generation_log_filename, header_line_value, load_jsonl_log, parse_generation_log_filename,
    record_line, snapshot_header,
};
use crate::store::{
    CreateOptions, FormatStatus, LocationKind, SessionAccess, SessionHandle, SessionLocation,
    SessionSnapshot, SessionStore, validate_append_batch, validate_create,
};

/// Directory key for cwd-less sessions (TS `_no-cwd`).
const NO_CWD_DIR: &str = "_no-cwd";

/// The TS JSONL backend's maximum project slug length.
const PROJECT_SLUG_LIMIT: usize = 251;

/// The one compressed suffix this port refuses explicitly.
const ZSTD_SUFFIX: &str = ".jsonl.zstd";

/// Filesystem JSONL session store (TS `JsonlSessionPersistence`).
pub struct JsonlStore {
    root: PathBuf,
    /// In-process single-writer claims, replacing the TS file lease.
    claims: Arc<std::sync::Mutex<HashSet<String>>>,
}

/// One selected generation of one session directory.
struct FoundLog {
    /// Directory of the session (root/project/encoded-id).
    dir: PathBuf,
    /// Path of the selected source generation file.
    source_path: PathBuf,
    /// Source format version of that file.
    source_version: u64,
}

impl JsonlStore {
    /// Create a store rooted at `root`. The root is created lazily on the
    /// first write; an absent root reads as an empty store.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            claims: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    /// The configured session root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Project directory of one header (TS `projectDir`).
    fn project_dir(&self, cwd: Option<&str>) -> PathBuf {
        match cwd {
            None => self.root.join(NO_CWD_DIR),
            Some(cwd) => self.root.join(project_key(cwd)),
        }
    }

    /// Select the numerically highest generation in one session directory.
    async fn resolve_generation(dir: &Path) -> Result<Option<(u64, PathBuf)>, SessionError> {
        let mut entries = match tokio::fs::read_dir(dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SessionError::Io(error)),
        };
        let mut latest: Option<(u64, PathBuf)> = None;
        while let Some(entry) = entries.next_entry().await.map_err(SessionError::Io)? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.ends_with(ZSTD_SUFFIX) {
                return Err(SessionError::FormatUnsupported(format!(
                    "session artifact {} uses .zstd compression, which this port does not \
                     support; use the TS backend or decompress the artifact first",
                    dir.join(name).display()
                )));
            }
            let Some(version) = parse_generation_log_filename(name) else {
                continue;
            };
            if latest.is_none() || latest.as_ref().is_some_and(|current| version > current.0) {
                latest = Some((version, dir.join(name)));
            }
        }
        Ok(latest)
    }

    /// Find the unique authoritative generation for an id across project
    /// directories (TS `findLog`).
    async fn find_log(&self, id: &SessionId) -> Result<Option<FoundLog>, SessionError> {
        let encoded = encode_segment(id.as_str())?;
        let mut projects = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SessionError::Io(error)),
        };
        let mut found: Option<FoundLog> = None;
        while let Some(project) = projects.next_entry().await.map_err(SessionError::Io)? {
            let project_path = project.path();
            if !project
                .file_type()
                .await
                .map_err(SessionError::Io)?
                .is_dir()
            {
                continue;
            }
            // The obsolete flat layout stores <project>/<encoded-id>.jsonl.
            let legacy = project_path.join(format!("{encoded}.jsonl"));
            if tokio::fs::metadata(&legacy).await.is_ok() {
                return Err(SessionError::Corruption(format!(
                    "session artifact {} uses the unsupported flat-file layout; move it into a \
                     project/session directory before loading",
                    legacy.display()
                )));
            }
            let dir = project_path.join(&encoded);
            if let Some((version, source_path)) = Self::resolve_generation(&dir).await? {
                if found.is_some() {
                    return Err(SessionError::Corruption(format!(
                        "duplicate JSONL session id \"{id}\" appears in multiple project \
                         directories"
                    )));
                }
                found = Some(FoundLog {
                    dir,
                    source_path,
                    source_version: version,
                });
            }
        }
        Ok(found)
    }

    /// Read the complete stored log of one located session.
    async fn load(found: &FoundLog) -> Result<crate::migration::StoredLog, SessionError> {
        let bytes = tokio::fs::read(&found.source_path)
            .await
            .map_err(SessionError::Io)?;
        // Deviation from TS: child-session catalog evidence is not collected
        // from sibling artifacts; pass an empty slice (crate README).
        load_jsonl_log(&bytes, &[])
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

    /// Revision token from file metadata: changes whenever the bytes change.
    fn file_revision(version: u64, metadata: &std::fs::Metadata) -> String {
        let nanos = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!("v{version}:{}:{nanos}", metadata.len())
    }
}

#[async_trait]
impl SessionStore for JsonlStore {
    async fn create(
        &self,
        header: &SessionHeader,
        options: CreateOptions,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let inherited = validate_create(header, &options)?;
        if self.find_log(&header.id).await?.is_some() {
            return Err(SessionError::AlreadyExists {
                session_id: header.id.as_str().to_string(),
            });
        }
        let claims = self.claim(&header.id)?;
        let result = self.materialize(header, inherited, &options).await;
        match result {
            Ok((path, cursor)) => Ok(Box::new(JsonlHandle::new(
                header.clone(),
                inherited,
                SessionAccess::Write,
                ArtifactRef {
                    path,
                    source_version: CURRENT_FORMAT_VERSION,
                },
                cursor,
                None,
                claims,
            ))),
            Err(error) => {
                // A failed creation releases acquired write ownership.
                let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
                guard.remove(header.id.as_str());
                Err(error)
            }
        }
    }

    async fn open(
        &self,
        id: &SessionId,
        access: SessionAccess,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let found = self
            .find_log(id)
            .await?
            .ok_or_else(|| SessionError::NotFound {
                session_id: id.as_str().to_string(),
            })?;
        let stored = Self::load(&found).await?;
        let header = stored.header.clone();
        match access {
            SessionAccess::Read => Ok(Box::new(JsonlHandle::new(
                header,
                stored.inherited_event_count,
                SessionAccess::Read,
                ArtifactRef {
                    path: found.source_path.clone(),
                    source_version: found.source_version,
                },
                stored.records.len() as u64,
                None,
                Arc::clone(&self.claims),
            ))),
            SessionAccess::Write => {
                let claims = self.claim(id)?;
                let result = self.prepare_write(&found, &stored).await;
                match result {
                    Ok((path, cursor, torn_tail)) => Ok(Box::new(JsonlHandle::new(
                        header,
                        stored.inherited_event_count,
                        SessionAccess::Write,
                        ArtifactRef {
                            path,
                            source_version: CURRENT_FORMAT_VERSION,
                        },
                        cursor,
                        torn_tail,
                        claims,
                    ))),
                    Err(error) => {
                        let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
                        guard.remove(id.as_str());
                        Err(error)
                    }
                }
            }
        }
    }

    async fn stat(&self, id: &SessionId) -> Result<Option<SessionSnapshot>, SessionError> {
        let Some(found) = self.find_log(id).await? else {
            return Ok(None);
        };
        Ok(Some(self.snapshot(found).await?))
    }

    async fn list(&self) -> Result<Vec<SessionSnapshot>, SessionError> {
        let mut snapshots = Vec::new();
        let mut roots = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(snapshots),
            Err(error) => return Err(SessionError::Io(error)),
        };
        while let Some(project) = roots.next_entry().await.map_err(SessionError::Io)? {
            if !project
                .file_type()
                .await
                .map_err(SessionError::Io)?
                .is_dir()
            {
                continue;
            }
            let mut sessions = tokio::fs::read_dir(project.path())
                .await
                .map_err(SessionError::Io)?;
            while let Some(entry) = sessions.next_entry().await.map_err(SessionError::Io)? {
                if !entry.file_type().await.map_err(SessionError::Io)?.is_dir() {
                    let name = entry.file_name();
                    if name.to_str().is_some_and(|name| name.ends_with(".jsonl")) {
                        return Err(SessionError::Corruption(format!(
                            "session artifact {} uses the unsupported flat-file layout; move it \
                             into a project/session directory before loading",
                            entry.path().display()
                        )));
                    }
                    continue;
                }
                let dir = entry.path();
                let Some((version, source_path)) = Self::resolve_generation(&dir).await? else {
                    continue;
                };
                snapshots.push(
                    self.snapshot(FoundLog {
                        dir,
                        source_path,
                        source_version: version,
                    })
                    .await?,
                );
            }
        }
        Ok(snapshots)
    }
}

impl JsonlStore {
    /// Header-only snapshot of one located generation.
    async fn snapshot(&self, found: FoundLog) -> Result<SessionSnapshot, SessionError> {
        let bytes = tokio::fs::read(&found.source_path)
            .await
            .map_err(SessionError::Io)?;
        let line_end = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(|| {
                SessionError::Corruption("empty or header-less session log".to_string())
            })?;
        let line = String::from_utf8(bytes[..line_end].to_vec())
            .map_err(|_| SessionError::Corruption("header line is not valid UTF-8".to_string()))?;
        let (header, _version) = snapshot_header(&line)?;
        let metadata = tokio::fs::metadata(&found.source_path)
            .await
            .map_err(SessionError::Io)?;
        Ok(SessionSnapshot {
            header,
            format_status: Some(if found.source_version == CURRENT_FORMAT_VERSION {
                FormatStatus::Current
            } else {
                FormatStatus::MigrationRequired
            }),
            revision: Self::file_revision(found.source_version, &metadata),
            event_count: None,
            size_bytes: Some(metadata.len()),
            location: Some(SessionLocation {
                kind: LocationKind::Jsonl,
                path: found.source_path.display().to_string(),
            }),
        })
    }

    /// Materialize a new session: header line plus the optional fork history,
    /// written eagerly (deviation from TS deferred materialization).
    async fn materialize(
        &self,
        header: &SessionHeader,
        inherited: u64,
        options: &CreateOptions,
    ) -> Result<(PathBuf, u64), SessionError> {
        let dir = self
            .project_dir(header.cwd.as_deref())
            .join(encode_segment(header.id.as_str())?);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(SessionError::Io)?;
        let path = dir.join(generation_log_filename(CURRENT_FORMAT_VERSION));
        let mut lines = String::new();
        lines.push_str(&header_line(header, inherited)?);
        let records: &[dsh_protocol::session::SessionRecord] = options
            .parent_source
            .as_ref()
            .map_or(&[], |parent| &parent.events);
        for record in records {
            lines.push_str(&record_line(record)?);
            lines.push('\n');
        }
        write_new_file(&path, lines.as_bytes()).await?;
        Ok((path, records.len() as u64))
    }

    /// Prepare a write open: publish a migrated v4 file for a legacy source
    /// (the historical file is preserved) and detect a torn tail on a current
    /// file for lazy truncation before the first append.
    async fn prepare_write(
        &self,
        found: &FoundLog,
        stored: &crate::migration::StoredLog,
    ) -> Result<(PathBuf, u64, Option<u64>), SessionError> {
        let current_path = found
            .dir
            .join(generation_log_filename(CURRENT_FORMAT_VERSION));
        if found.source_version == CURRENT_FORMAT_VERSION {
            let metadata = tokio::fs::metadata(&found.source_path)
                .await
                .map_err(SessionError::Io)?;
            let torn_tail =
                (metadata.len() > stored.committed_bytes).then_some(stored.committed_bytes);
            return Ok((current_path, stored.records.len() as u64, torn_tail));
        }
        // Publish the migrated log next to the historical file (atomic rename;
        // the historical generation is never moved or deleted).
        let mut lines = String::new();
        lines.push_str(&header_line(&stored.header, stored.inherited_event_count)?);
        for record in &stored.records {
            lines.push_str(&record_line(record)?);
            lines.push('\n');
        }
        write_new_file(&current_path, lines.as_bytes()).await?;
        Ok((current_path, stored.records.len() as u64, None))
    }
}

/// Serialize the physical header line (with trailing newline).
fn header_line(header: &SessionHeader, inherited: u64) -> Result<String, SessionError> {
    let value = header_line_value(header, inherited)?;
    let mut line = serde_json::to_string(&value).map_err(|error| {
        SessionError::InvalidInput(format!("header is not serializable: {error}"))
    })?;
    line.push('\n');
    Ok(line)
}

/// Write bytes to a fresh path via a temporary sibling and an atomic rename.
async fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), SessionError> {
    let tmp = path.with_extension("jsonl.tmp");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(SessionError::Io)?;
    use tokio::io::AsyncWriteExt;
    file.write_all(bytes).await.map_err(SessionError::Io)?;
    file.sync_all().await.map_err(SessionError::Io)?;
    drop(file);
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(SessionError::Io)
}

/// One open channel of the JSONL backend.
struct JsonlHandle {
    header: SessionHeader,
    inherited: u64,
    access: SessionAccess,
    /// The artifact this handle is bound to.
    artifact: ArtifactRef,
    state: Mutex<HandleState>,
    claims: Arc<std::sync::Mutex<HashSet<String>>>,
}

/// The resolved artifact a handle is bound to.
struct ArtifactRef {
    /// Current-generation path (the source path for read handles on legacy
    /// logs, whose reads re-migrate on every access).
    path: PathBuf,
    /// Source generation of `path` (v4 for every write handle).
    source_version: u64,
}

struct HandleState {
    closed: bool,
    /// Next expected seq for appends; the observed prefix length for reads.
    cursor: u64,
    /// A torn tail to truncate before the first append (write handles).
    torn_tail: Option<u64>,
    /// Whether the claim set still owns this session (write handles).
    claimed: bool,
}

impl JsonlHandle {
    fn new(
        header: SessionHeader,
        inherited: u64,
        access: SessionAccess,
        artifact: ArtifactRef,
        cursor: u64,
        torn_tail: Option<u64>,
        claims: Arc<std::sync::Mutex<HashSet<String>>>,
    ) -> Self {
        Self {
            header,
            inherited,
            access,
            artifact,
            state: Mutex::new(HandleState {
                closed: false,
                cursor,
                torn_tail,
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
}

#[async_trait]
impl SessionHandle for JsonlHandle {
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
    ) -> Result<Vec<dsh_protocol::session::SessionRecord>, SessionError> {
        let mut state = self.state.lock().await;
        self.refuse_closed(&state, "read")?;
        // Reads re-scan the artifact on demand and never observe a shorter
        // log than a prior read on this handle.
        let bytes = tokio::fs::read(&self.artifact.path)
            .await
            .map_err(SessionError::Io)?;
        let stored = load_jsonl_log(&bytes, &[])?;
        let count = stored.records.len() as u64;
        if count < state.cursor {
            return Err(SessionError::Corruption(format!(
                "session \"{}\" log shrank from {} to {count} records",
                self.header.id, state.cursor
            )));
        }
        state.cursor = count;
        let start = (offset as usize).min(stored.records.len());
        let end = length.map_or(stored.records.len(), |length| {
            (start + length as usize).min(stored.records.len())
        });
        Ok(stored.records[start..end].to_vec())
    }

    async fn append(
        &self,
        records: &[dsh_protocol::session::SessionRecord],
    ) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        self.refuse_closed(&state, "append")?;
        self.refuse_read_only("append")?;
        if self.artifact.source_version != CURRENT_FORMAT_VERSION {
            return Err(SessionError::Corruption(
                "a write handle never targets a historical generation".to_string(),
            ));
        }
        validate_append_batch(self.header.id.as_str(), records, state.cursor)?;
        if records.is_empty() {
            return Ok(());
        }
        if let Some(truncate_to) = state.torn_tail.take() {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&self.artifact.path)
                .await
                .map_err(SessionError::Io)?;
            file.set_len(truncate_to).await.map_err(SessionError::Io)?;
            file.sync_all().await.map_err(SessionError::Io)?;
            tracing::warn!(
                session = %self.header.id,
                "session recovered from a torn tail; incomplete tail bytes were discarded"
            );
        }
        let mut lines = String::new();
        for record in records {
            lines.push_str(&record_line(record)?);
            lines.push('\n');
        }
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&self.artifact.path)
            .await
            .map_err(SessionError::Io)?;
        use tokio::io::AsyncWriteExt;
        file.write_all(lines.as_bytes())
            .await
            .map_err(SessionError::Io)?;
        state.cursor += records.len() as u64;
        Ok(())
    }

    async fn flush(&self) -> Result<(), SessionError> {
        let state = self.state.lock().await;
        self.refuse_closed(&state, "flush")?;
        self.refuse_read_only("flush")?;
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&self.artifact.path)
            .await
            .map_err(SessionError::Io)?;
        file.sync_all().await.map_err(SessionError::Io)
    }

    async fn close(&self) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        if state.closed {
            return Ok(());
        }
        state.closed = true;
        let result = if self.access == SessionAccess::Write {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&self.artifact.path)
                .await
                .map_err(SessionError::Io)?;
            file.sync_all().await.map_err(SessionError::Io)
        } else {
            Ok(())
        };
        // Ownership is released even when the final durability drain fails, so
        // a failed close does not strand the claim.
        self.release_claim(&mut state);
        result
    }
}

impl Drop for JsonlHandle {
    fn drop(&mut self) {
        // A handle dropped without close still releases its in-process claim,
        // so a subsequent write open is not refused by a dead owner.
        let state = self.state.get_mut();
        if state.claimed {
            state.claimed = false;
            let mut guard = self.claims.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(self.header.id.as_str());
        }
    }
}

/// Encode an arbitrary string as a single safe path segment, injectively over
/// all UTF-16 strings (TS `encodeSegment`). Safe code units remain literal;
/// every other unit, including `~`, becomes `~XXXX` (uppercase hex of the
/// UTF-16 code unit). Operating on code units mirrors the JS semantics exactly
/// for astral characters.
fn encode_segment(raw: &str) -> Result<String, SessionError> {
    if raw.is_empty() {
        return Err(SessionError::InvalidInput(
            "cannot encode an empty path segment".to_string(),
        ));
    }
    if raw == "." {
        return Ok("~002E".to_string());
    }
    if raw == ".." {
        return Ok("~002E~002E".to_string());
    }
    let mut out = String::with_capacity(raw.len());
    for unit in raw.encode_utf16() {
        match char::from_u32(u32::from(unit)) {
            Some(ch)
                if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) =>
            {
                out.push(ch);
            }
            // Surrogate code units are not valid chars; they land here and are
            // escaped exactly like the JS code-unit loop does.
            _ => out.push_str(&format!("~{unit:04X}")),
        }
    }
    Ok(out)
}

/// Build the readable directory key for a project path (TS `projectKey`).
/// Filesystem separators and drive separators become `-`; unsafe code units
/// use the same `~XXXX` escape as session ids. The key is bounded for
/// filesystem component limits. Separator replacement and truncation are
/// intentionally lossy.
fn project_key(cwd: &str) -> String {
    let mut readable = String::with_capacity(cwd.len() + 4);
    let mut separator_run = false;
    for unit in cwd.encode_utf16() {
        let ch = char::from_u32(u32::from(unit));
        match ch {
            Some('/' | '\\' | ':') => {
                if !separator_run {
                    readable.push('-');
                }
                separator_run = true;
            }
            Some(ch)
                if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) =>
            {
                readable.push(ch);
                separator_run = false;
            }
            _ => {
                readable.push_str(&format!("~{unit:04X}"));
                separator_run = false;
            }
        }
    }
    let slug = readable.trim_start_matches('-');
    let slug = if slug.is_empty() { "root" } else { slug };
    format!("--{}--", slice_utf16(slug, PROJECT_SLUG_LIMIT))
}

/// Slice at a char boundary not past `max_units` UTF-16 code units (TS
/// `String.prototype.slice`, which may cut inside a surrogate pair — this port
/// keeps whole chars; README documents the deviation).
fn slice_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > max_units {
            return &text[..index];
        }
        units += ch.len_utf16();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_segment_matches_ts_cases() {
        assert_eq!(encode_segment("abc-123_OK.2").unwrap(), "abc-123_OK.2");
        assert_eq!(encode_segment(".").unwrap(), "~002E");
        assert_eq!(encode_segment("..").unwrap(), "~002E~002E");
        assert_eq!(encode_segment("a/b").unwrap(), "a~002Fb");
        assert_eq!(encode_segment("t~id").unwrap(), "t~007Eid");
        assert_eq!(encode_segment("nul\u{0}x").unwrap(), "nul~0000x");
        // Astral characters escape as their UTF-16 surrogate pair, exactly
        // like the JS code-unit loop.
        let encoded = encode_segment("emoji\u{1F600}").unwrap();
        assert_eq!(encoded, "emoji~D83D~DE00");
        assert!(encode_segment("").is_err());
    }

    #[test]
    fn project_key_matches_ts_cases() {
        assert_eq!(project_key("/opt/dev/PDLC4"), "--opt-dev-PDLC4--");
        assert_eq!(project_key("C:\\git\\wmt"), "--C-git-wmt--");
        assert_eq!(project_key("/"), "--root--");
        assert_eq!(project_key("~/a b"), "--~007E-a~0020b--");
    }
}
