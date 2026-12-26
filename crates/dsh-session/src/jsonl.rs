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
//! silently ignored. An OS lock serializes writers by store and session id.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use dsh_protocol::events::{
    SandboxModeData, SessionEvent, SessionEventKind, WorkspaceRootChangeData,
};
use dsh_protocol::ids::{SessionId, SessionSeq};
use dsh_protocol::session::{SessionHeader, SessionRecord};
use fs4::{FileExt, TryLockError};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::error::SessionError;
use crate::migration::{
    generation_log_filename, header_line_value, load_jsonl_log, parse_generation_log_filename,
    record_line, snapshot_header,
};
use crate::store::{
    CreateOptions, FormatStatus, LocationKind, SessionAccess, SessionHandle, SessionLocation,
    SessionSnapshot, SessionStore, validate_append_batch, validate_create,
};
use crate::{CURRENT_FORMAT_VERSION, StoredLog};

/// Directory key for cwd-less sessions (TS `_no-cwd`).
const NO_CWD_DIR: &str = "_no-cwd";

/// The TS JSONL backend's maximum project slug length.
const PROJECT_SLUG_LIMIT: usize = 251;

/// The one compressed suffix this port refuses explicitly.
const ZSTD_SUFFIX: &str = ".jsonl.zstd";
const WRITER_DIRECTORY: &str = ".writers";

/// Filesystem JSONL session store (TS `JsonlSessionPersistence`).
#[derive(Clone)]
pub struct JsonlStore {
    root: PathBuf,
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
        Self { root: root.into() }
    }

    /// Resolve a store separately from the directory exposed to file tools.
    /// Check existing links and parents without creating the store on error.
    pub fn for_workspace(root: &Path, workspace: &Path) -> Result<Self, SessionError> {
        Ok(Self::new(store_outside_workspace(root, workspace)?))
    }

    /// Validate another session's workspace against this store.
    pub fn check_workspace(&self, workspace: &Path) -> Result<(), SessionError> {
        store_outside_workspace(&self.root, workspace).map(drop)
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
                    "session artifact {} uses .zstd compression; import its source catalog \
                     with dsh-rs import-sessions before selecting it as a Rust session store",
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
            if project.file_name() == WRITER_DIRECTORY
                || !project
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

    /// Claim a session before reading its writable generation or creating it.
    /// Keep the lock file in place: replacing it would let two writers lock
    /// different inodes for the same session.
    async fn claim(&self, id: &SessionId) -> Result<std::fs::File, SessionError> {
        let directory = self.root.join(WRITER_DIRECTORY);
        tokio::fs::create_dir_all(&directory).await?;
        let id_text = encode_segment(id.as_str())?;
        // Windows file names can alias by ASCII case and trailing dots.
        #[cfg(windows)]
        let id_text = id_text.trim_end_matches('.').to_ascii_lowercase();
        let key = format!("{:x}", Sha256::digest(id_text));
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(key))
            .await?
            .into_std()
            .await;
        match FileExt::try_lock(&file) {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(SessionError::AlreadyOwned {
                session_id: id.as_str().to_string(),
            }),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    async fn require_absent(&self, id: &SessionId) -> Result<(), SessionError> {
        if self.find_log(id).await?.is_some() {
            return Err(SessionError::AlreadyExists {
                session_id: id.as_str().to_string(),
            });
        }
        Ok(())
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

fn store_outside_workspace(root: &Path, workspace: &Path) -> Result<PathBuf, SessionError> {
    let workspace = std::fs::canonicalize(workspace)?;
    let root = resolve_store_path(&std::path::absolute(root)?)?;
    if root.starts_with(&workspace) || workspace.starts_with(&root) {
        return Err(SessionError::InvalidInput(format!(
            "session store {} must be outside the tool workspace {}; move the existing \
             session directory to a separate location and configure its new path",
            root.display(),
            workspace.display()
        )));
    }
    Ok(root)
}

pub(crate) fn resolve_store_path(path: &Path) -> Result<PathBuf, SessionError> {
    for ancestor in path.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(resolved) => {
                if !std::fs::metadata(&resolved)?.is_dir() {
                    return Err(SessionError::Io(std::io::Error::from(
                        std::io::ErrorKind::NotADirectory,
                    )));
                }
                let suffix = path.strip_prefix(ancestor).map_err(std::io::Error::other)?;
                if suffix
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(SessionError::InvalidInput(format!(
                        "invalid session store path {}",
                        path.display()
                    )));
                }
                return Ok(resolved.join(suffix));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(ancestor) {
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {}
                    Err(other) => return Err(other.into()),
                    Ok(_) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(SessionError::Io(std::io::Error::from(
        std::io::ErrorKind::NotFound,
    )))
}

#[async_trait]
impl SessionStore for JsonlStore {
    async fn create(
        &self,
        header: &SessionHeader,
        options: CreateOptions,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let inherited = validate_create(header, &options)?;
        let records = options
            .parent_source
            .as_ref()
            .map_or(&[][..], |parent| &parent.events);
        self.create_records(header, inherited, records).await
    }

    async fn open(
        &self,
        id: &SessionId,
        access: SessionAccess,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let mut found = self
            .find_log(id)
            .await?
            .ok_or_else(|| SessionError::NotFound {
                session_id: id.as_str().to_string(),
            })?;
        let lease = if access == SessionAccess::Write {
            let lease = self.claim(id).await?;
            found = self
                .find_log(id)
                .await?
                .ok_or_else(|| SessionError::NotFound {
                    session_id: id.as_str().to_string(),
                })?;
            Some(lease)
        } else {
            None
        };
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
                None,
            ))),
            SessionAccess::Write => {
                let (path, cursor, torn_tail) = self.prepare_write(&found, &stored).await?;
                Ok(Box::new(JsonlHandle::new(
                    header,
                    stored.inherited_event_count,
                    SessionAccess::Write,
                    ArtifactRef {
                        path,
                        source_version: CURRENT_FORMAT_VERSION,
                    },
                    cursor,
                    torn_tail,
                    lease,
                )))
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
            if project.file_name() == WRITER_DIRECTORY
                || !project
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

    /// Publish the original workspace and its remote binding together so a
    /// failed spawn cannot leave a session that looks local on recovery.
    pub async fn create_remote(
        &self,
        header: &SessionHeader,
        workspace: WorkspaceRootChangeData,
        sandbox: SandboxModeData,
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        let inherited = validate_create(header, &CreateOptions::default())?;
        if header.cwd.as_deref() != Some(workspace.cwd.as_str())
            || workspace
                .environment
                .as_ref()
                .is_none_or(|env| env.cwd != workspace.cwd || env.id.is_empty())
        {
            return Err(SessionError::InvalidInput(
                "invalid initial remote workspace binding".into(),
            ));
        }
        let records = [
            SessionEventKind::WorkspaceRootChange(workspace),
            SessionEventKind::SandboxMode(sandbox),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, kind)| {
            SessionRecord::Event(Box::new(SessionEvent {
                seq: SessionSeq(index as u64),
                time: header.created_at,
                ignorable: None,
                surface_op: None,
                source_event_seqs: None,
                kind,
            }))
        })
        .collect::<Vec<_>>();
        self.create_records(header, inherited, &records).await
    }

    async fn create_records(
        &self,
        header: &SessionHeader,
        inherited: u64,
        records: &[SessionRecord],
    ) -> Result<Box<dyn SessionHandle>, SessionError> {
        self.require_absent(&header.id).await?;
        let lease = self.claim(&header.id).await?;
        self.require_absent(&header.id).await?;
        let (path, cursor) = self.materialize(header, inherited, records).await?;
        Ok(Box::new(JsonlHandle::new(
            header.clone(),
            inherited,
            SessionAccess::Write,
            ArtifactRef {
                path,
                source_version: CURRENT_FORMAT_VERSION,
            },
            cursor,
            None,
            Some(lease),
        )))
    }
    /// Materialize a new session: header line plus the optional fork history,
    /// written eagerly (deviation from TS deferred materialization).
    async fn materialize(
        &self,
        header: &SessionHeader,
        inherited: u64,
        records: &[SessionRecord],
    ) -> Result<(PathBuf, u64), SessionError> {
        let dir = self.session_directory(header)?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(SessionError::Io)?;
        let path = dir.join(generation_log_filename(CURRENT_FORMAT_VERSION));
        let mut bytes = Vec::new();
        write_log(&mut bytes, header, inherited, records)?;
        write_new_file(&path, &bytes).await?;
        Ok((path, records.len() as u64))
    }

    fn session_directory(&self, header: &SessionHeader) -> Result<PathBuf, SessionError> {
        Ok(self
            .project_dir(header.cwd.as_deref())
            .join(encode_segment(header.id.as_str())?))
    }

    /// Stage a validated log in a private, unpublished import store.
    pub(crate) fn stage_import(&self, log: &StoredLog) -> Result<PathBuf, SessionError> {
        let dir = self.session_directory(&log.header)?;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(generation_log_filename(CURRENT_FORMAT_VERSION));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut output = BufWriter::new(file);
        write_log(
            &mut output,
            &log.header,
            log.inherited_event_count,
            &log.records,
        )?;
        output.flush()?;
        output.get_ref().sync_all()?;
        drop(output);

        let verified = load_jsonl_log(&std::fs::read(&path)?, &[])?;
        if verified.header != log.header
            || verified.inherited_event_count != log.inherited_event_count
            || verified.records != log.records
        {
            return Err(SessionError::Corruption(format!(
                "import readback differs for session \"{}\"",
                log.header.id
            )));
        }
        sync_directory(&dir)?;
        sync_directory(&self.project_dir(log.header.cwd.as_deref()))?;
        Ok(path)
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
        let mut bytes = Vec::new();
        write_log(
            &mut bytes,
            &stored.header,
            stored.inherited_event_count,
            &stored.records,
        )?;
        write_new_file(&current_path, &bytes).await?;
        Ok((current_path, stored.records.len() as u64, None))
    }
}

fn write_log(
    mut output: impl Write,
    header: &SessionHeader,
    inherited: u64,
    records: &[SessionRecord],
) -> Result<(), SessionError> {
    output.write_all(header_line(header, inherited)?.as_bytes())?;
    for record in records {
        writeln!(output, "{}", record_line(record)?)?;
    }
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> Result<(), SessionError> {
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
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
    /// The published log and catalog path have been synced on this handle.
    directory_synced: bool,
    /// Next expected seq for appends; the observed prefix length for reads.
    cursor: u64,
    /// A torn tail to truncate before the first append (write handles).
    torn_tail: Option<u64>,
    /// Dropping the locked file, including on process exit, releases the writer.
    lease: Option<std::fs::File>,
}

impl JsonlHandle {
    fn new(
        header: SessionHeader,
        inherited: u64,
        access: SessionAccess,
        artifact: ArtifactRef,
        cursor: u64,
        torn_tail: Option<u64>,
        lease: Option<std::fs::File>,
    ) -> Self {
        Self {
            header,
            inherited,
            access,
            artifact,
            state: Mutex::new(HandleState {
                closed: false,
                directory_synced: false,
                cursor,
                torn_tail,
                lease,
            }),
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

    async fn sync(&self, state: &mut HandleState) -> Result<(), SessionError> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&self.artifact.path)
            .await?;
        file.sync_all().await?;

        if !state.directory_synced {
            // Catalog layout is root/project/session/log. Sync from the
            // session directory up to the parent that names the catalog.
            #[cfg(unix)]
            for directory in self.artifact.path.ancestors().skip(1).take(4) {
                let directory = if directory.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    directory
                };
                tokio::fs::File::open(directory).await?.sync_all().await?;
            }
            state.directory_synced = true;
        }
        Ok(())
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
        // Tokio can still own the write on a blocking thread after write_all.
        // Keep this append ordered under the handle lock until it completes.
        file.flush().await.map_err(SessionError::Io)?;
        state.cursor += records.len() as u64;
        Ok(())
    }

    async fn flush(&self) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        self.refuse_closed(&state, "flush")?;
        self.refuse_read_only("flush")?;
        self.sync(&mut state).await
    }

    async fn close(&self) -> Result<(), SessionError> {
        let mut state = self.state.lock().await;
        if state.closed {
            return Ok(());
        }
        let result = if self.access == SessionAccess::Write {
            self.sync(&mut state).await
        } else {
            Ok(())
        };
        state.closed = true;
        state.lease.take();
        result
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
