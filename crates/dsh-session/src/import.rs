//! Offline publication of a DSH session catalog in the current Rust format.

mod attachments;
mod compression;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, ReadDir};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use dsh_protocol::ids::SessionId;
use dsh_protocol::session::SessionOrigin;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::SessionError;
use crate::jsonl::{JsonlStore, resolve_store_path, sync_directory};
use crate::migration::{
    import_child_fact, load_jsonl_log, parse_generation_log_filename, snapshot_header,
};

type Fingerprint = [u8; 32];
use attachments::AttachmentManifest;

/// Result of a verified offline import.
#[derive(Debug, PartialEq, Eq)]
pub struct ImportReceipt {
    /// Number of imported session identities.
    pub sessions: usize,
    /// Total number of retained current-format records after the headers.
    pub records: u64,
    /// Number of verified file and image references in the imported catalog.
    pub attachments: usize,
    /// The destination already held exactly this current catalog.
    pub already_imported: bool,
    /// Compressed sessions whose final frame was incomplete at EOF.
    pub recovered_tails: Vec<RecoveredTail>,
}

/// Recovery evidence for a session in the source catalog.
#[derive(Debug, PartialEq, Eq)]
pub struct RecoveredTail {
    /// Identity of the imported source session.
    pub session_id: SessionId,
    /// Byte offset of the incomplete frame in the original file.
    pub frame_offset: usize,
    /// Complete JSONL rows recovered from that frame before format migration.
    pub recovered_rows: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Artifact {
    path: PathBuf,
    version: u64,
    compressed: bool,
}

struct ReadArtifact {
    bytes: Vec<u8>,
    hash: Fingerprint,
    torn_frame: Option<compression::TornFrame>,
}

/// Convert an offline TypeScript or Rust JSONL catalog into a separate Rust
/// store. Stage and read back every session before publishing the directory.
/// Keep the source writer stopped throughout the import.
pub fn import_jsonl_catalog(
    source: &Path,
    destination: &Path,
    source_attachments: Option<&Path>,
) -> Result<ImportReceipt, SessionError> {
    let source = fs::canonicalize(source)?;
    if fs::symlink_metadata(destination).is_ok_and(|entry| entry.is_symlink()) {
        return Err(SessionError::InvalidInput(format!(
            "import destination {} is a symbolic link",
            destination.display()
        )));
    }
    let destination = resolve_store_path(&std::path::absolute(destination)?)?;
    if source.starts_with(&destination) || destination.starts_with(&source) {
        return Err(SessionError::InvalidInput(
            "source and destination session stores must be disjoint".to_string(),
        ));
    }
    let source_attachments = source_attachments.map(fs::canonicalize).transpose()?;
    if source_attachments
        .as_ref()
        .is_some_and(|origin| destination.starts_with(origin) || origin.starts_with(&destination))
    {
        return Err(SessionError::InvalidInput(
            "source attachments and destination session store must be disjoint".to_owned(),
        ));
    }
    let artifacts = scan_catalog(&source)?;
    if artifacts.is_empty() {
        return Err(SessionError::InvalidInput(format!(
            "no session logs found in {}",
            source.display()
        )));
    }

    let mut identities = HashSet::new();
    let mut children = HashMap::<SessionId, Vec<Value>>::new();
    let mut examined = Vec::new();
    for artifact in &artifacts {
        let contents = artifact.read()?;
        let (header, version) = artifact.header(&contents.bytes)?;
        if !identities.insert(header.id.clone()) {
            return Err(artifact.invalid(format!("duplicate session id {}", header.id)));
        }
        if header.origin == Some(SessionOrigin::Subagent)
            && let Some(parent) = &header.parent_session
        {
            let fact = import_child_fact(&contents.bytes, &header, version)
                .map_err(|error| artifact.invalid(error))?;
            children.entry(parent.clone()).or_default().push(fact);
        }
        examined.push((header.id, contents.hash));
    }

    let parent = destination.parent().ok_or_else(|| {
        SessionError::InvalidInput("import destination requires a parent directory".to_string())
    })?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::Builder::new();
    temporary.prefix(".dsh-import-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = temporary.tempdir_in(parent)?;
    let store = JsonlStore::new(staging.path());
    let mut records = 0;
    let mut attachments = AttachmentManifest::default();
    let mut recovered_tails = Vec::new();
    for (artifact, (id, hash)) in artifacts.iter().zip(&examined) {
        let contents = artifact.read()?;
        if &contents.hash != hash {
            return Err(artifact.invalid("source changed during import"));
        }
        let facts = children.get(id).map_or(&[][..], Vec::as_slice);
        let log =
            load_jsonl_log(&contents.bytes, facts).map_err(|error| artifact.invalid(error))?;
        attachments.observe(&log.records);
        store.stage_import(&log)?;
        records += log.records.len() as u64;
        if let Some(torn) = contents.torn_frame {
            recovered_tails.push(RecoveredTail {
                session_id: id.clone(),
                frame_offset: torn.offset,
                recovered_rows: torn.recovered_rows,
            });
        }
    }
    if scan_catalog(&source)? != artifacts {
        return Err(SessionError::InvalidInput(
            "source catalog changed during import".to_string(),
        ));
    }
    for (artifact, (_, expected)) in artifacts.iter().zip(&examined) {
        if fingerprint(&artifact.path)? != *expected {
            return Err(artifact.invalid("source changed during import"));
        }
    }

    attachments.copy_to(source_attachments.as_deref(), staging.path())?;
    sync_directory(staging.path())?;
    let already_imported = if destination.try_exists()? {
        if !matches_catalog(staging.path(), &destination)? {
            return Err(SessionError::InvalidInput(format!(
                "destination {} already contains a different catalog",
                destination.display()
            )));
        }
        attachments.verify_in(&destination)?;
        true
    } else {
        fs::rename(staging.path(), &destination)?;
        sync_directory(parent)?;
        false
    };
    Ok(ImportReceipt {
        sessions: artifacts.len(),
        records,
        attachments: attachments.len(),
        already_imported,
        recovered_tails,
    })
}

impl Artifact {
    fn invalid(&self, detail: impl std::fmt::Display) -> SessionError {
        SessionError::Corruption(format!("{}: {detail}", self.path.display()))
    }

    fn header(
        &self,
        bytes: &[u8],
    ) -> Result<(dsh_protocol::session::SessionHeader, u64), SessionError> {
        let newline = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(|| self.invalid("missing session header"))?;
        let text = std::str::from_utf8(&bytes[..newline]).map_err(|error| self.invalid(error))?;
        let (header, version) = snapshot_header(text).map_err(|error| self.invalid(error))?;
        if version != self.version {
            return Err(self.invalid(format!(
                "filename generation v{} disagrees with header v{version}",
                self.version
            )));
        }
        Ok((header, version))
    }

    fn read(&self) -> Result<ReadArtifact, SessionError> {
        let raw = fs::read(&self.path)?;
        let hash = Sha256::digest(&raw).into();
        let (bytes, torn_frame) = if self.compressed {
            let decoded = compression::decode(&raw).map_err(|error| self.invalid(error))?;
            (decoded.plaintext, decoded.torn_frame)
        } else {
            (raw, None)
        };
        if !bytes.ends_with(b"\n") {
            return Err(self.invalid("log ends in an incomplete JSONL record"));
        }
        Ok(ReadArtifact {
            bytes,
            hash,
            torn_frame,
        })
    }
}

fn scan_catalog(root: &Path) -> Result<Vec<Artifact>, SessionError> {
    let mut artifacts = Vec::new();
    for project in fs::read_dir(root)? {
        let project = project?;
        let kind = project.file_type()?;
        reject_link(&project.path(), kind)?;
        if !kind.is_dir()
            || project.file_name() == ".writers"
            || project.file_name() == ".attachments"
        {
            continue;
        }
        for session in fs::read_dir(project.path())? {
            let session = session?;
            let kind = session.file_type()?;
            reject_link(&session.path(), kind)?;
            if kind.is_dir() {
                artifacts.extend(newest_generation(fs::read_dir(session.path())?)?);
            } else if session.file_name().to_str().is_some_and(is_log_name) {
                return Err(SessionError::FormatUnsupported(format!(
                    "flat session log {} needs a project/session directory",
                    session.path().display()
                )));
            }
        }
    }
    artifacts.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(artifacts)
}

fn newest_generation(entries: ReadDir) -> Result<Option<Artifact>, SessionError> {
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_log_name(name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            return Err(SessionError::InvalidInput(format!(
                "{} is not a regular session log",
                path.display()
            )));
        }
        let plaintext_name = name.strip_suffix(".zstd");
        let version =
            parse_generation_log_filename(plaintext_name.unwrap_or(name)).ok_or_else(|| {
                SessionError::FormatUnsupported(format!(
                    "unrecognized log generation {}",
                    path.display()
                ))
            })?;
        candidates.push(Artifact {
            path,
            version,
            compressed: plaintext_name.is_some(),
        });
    }
    candidates.sort_by_key(|artifact| artifact.version);
    let newest = candidates.pop();
    if let Some(newest) = &newest
        && candidates
            .last()
            .is_some_and(|earlier| earlier.version == newest.version)
    {
        return Err(newest.invalid("multiple files claim the newest format generation"));
    }
    Ok(newest)
}

fn is_log_name(name: &str) -> bool {
    name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd")
}

fn reject_link(path: &Path, kind: fs::FileType) -> Result<(), SessionError> {
    if kind.is_symlink() {
        return Err(SessionError::InvalidInput(format!(
            "symbolic link in session catalog: {}",
            path.display()
        )));
    }
    Ok(())
}

fn fingerprint(path: &Path) -> io::Result<Fingerprint> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buffer[..count]);
    }
}

fn matches_catalog(staged: &Path, existing: &Path) -> Result<bool, SessionError> {
    let expected = scan_catalog(staged)?;
    let actual = scan_catalog(existing)?;
    if expected.len() != actual.len() {
        return Ok(false);
    }
    for (expected, actual) in expected.iter().zip(&actual) {
        if expected.path.strip_prefix(staged).ok() != actual.path.strip_prefix(existing).ok()
            || fingerprint(&expected.path)? != fingerprint(&actual.path)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
