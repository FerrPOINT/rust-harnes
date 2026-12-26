//! Verbatim files and immutable display-name aliases in the DSH object store.

use std::borrow::Cow;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use cap_std::{ambient_authority, fs::Dir};
use dsh_protocol::{
    ids::AttachmentId,
    message::{ContentBlock, FileAttachmentRef, Message},
};
use sha2::{Digest, Sha256};

use crate::{AttachmentError, AttachmentStore};

/// Render file handles in request-only messages, keeping durable messages intact.
pub fn project_file_handles<'a>(
    message: &'a Message,
    store: Option<&AttachmentStore>,
) -> Cow<'a, Message> {
    if !message
        .content()
        .iter()
        .any(|block| matches!(block, ContentBlock::File { .. }))
    {
        return Cow::Borrowed(message);
    }
    let mut projected = message.clone();
    for block in projected.content_mut() {
        if let ContentBlock::File { attachment } = block {
            *block = ContentBlock::Text {
                text: file_handle(attachment, store),
            };
        }
    }
    Cow::Owned(projected)
}

fn file_handle(reference: &FileAttachmentRef, store: Option<&AttachmentStore>) -> String {
    let digest: String = reference
        .attachment_id
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect();
    let name = serde_json::Value::String(reference.name.clone());
    let identity = format!("File {name} ({} bytes, sha256:{digest})", reference.bytes);
    if let Some(path) = store.and_then(|store| store.available_file_path(reference).ok()) {
        let path = serde_json::Value::String(path.to_string_lossy().into_owned());
        format!(
            "[{identity}: verbatim read-only copy saved at {path}. Read that path with your file tools when its contents are needed; copy it to a writable location before modifying it. When delegating file work, include this saved path in the delegation prompt; only subagents sharing this execution environment can read it.]"
        )
    } else {
        format!(
            "[{identity} was uploaded, but the current execution environment cannot access a readable path. Report that limitation if its contents are needed; do not claim to have read it.]"
        )
    }
}
use crate::storage::{create_root, digest_id, durable_subdir, new_staging, open_regular, sync_dir};

fn file_leaf_name(name: &str) -> String {
    let tail = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let safe: String = tail
        .chars()
        .filter(|value| !matches!(value, '\u{0}'..='\u{1f}' | '\u{7f}'))
        .map(|value| {
            if matches!(value, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                value
            }
        })
        .collect();
    let trimmed = safe.trim().trim_end_matches(['.', ' ']);
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix.as_bytes(), [b'1'..=b'9']));
    let prefixed = if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let mut end = prefixed.len().min(255);
    while !prefixed.is_char_boundary(end) {
        end -= 1;
    }
    match prefixed[..end].trim_end_matches(['.', ' ']) {
        "" => "file".to_owned(),
        leaf => leaf.to_owned(),
    }
}

fn checked_parts(reference: &FileAttachmentRef) -> Result<(&str, u64), AttachmentError> {
    let id = digest_id(&reference.attachment_id)?;
    let bytes = u64::try_from(reference.bytes).map_err(|_| AttachmentError::InvalidReference)?;
    if reference.name != file_leaf_name(&reference.name) {
        return Err(AttachmentError::InvalidReference);
    }
    Ok((id, bytes))
}

fn alias_directory(id: &str) -> PathBuf {
    Path::new("files").join(&id[..2]).join(id)
}

pub(crate) fn file_path(
    root: &Path,
    reference: &FileAttachmentRef,
) -> Result<PathBuf, AttachmentError> {
    let (id, _) = checked_parts(reference)?;
    Ok(std::fs::canonicalize(root)?
        .join(alias_directory(id))
        .join(&reference.name))
}

pub(crate) fn available(
    root: &Path,
    reference: &FileAttachmentRef,
) -> Result<PathBuf, AttachmentError> {
    let (id, bytes) = checked_parts(reference)?;
    let store = Dir::open_ambient_dir(root, ambient_authority())?;
    let directory = store.open_dir(alias_directory(id))?;
    open_regular(&directory, &reference.name, bytes)?;
    file_path(root, reference)
}

pub(crate) fn open_file(
    root: &Path,
    reference: &FileAttachmentRef,
) -> Result<std::fs::File, AttachmentError> {
    let (id, bytes) = checked_parts(reference)?;
    let directory =
        Dir::open_ambient_dir(root, ambient_authority())?.open_dir(alias_directory(id))?;
    Ok(open_verified(&directory, &reference.name, id, bytes)?.into_std())
}

pub(crate) fn save(
    path: &Path,
    mut source: impl Read,
    name: &str,
    expected: Option<&FileAttachmentRef>,
) -> Result<FileAttachmentRef, AttachmentError> {
    let root = create_root(path)?;
    let objects = durable_subdir(&root, "file-objects")?;
    let (stage, mut file) = new_staging(&objects)?;
    let publication = (|| {
        let (id, bytes) = copy_hashed(&mut source, &mut file)?;
        let reference = FileAttachmentRef {
            attachment_id: AttachmentId::new(format!("sha256:{id}")),
            name: file_leaf_name(name),
            bytes: i64::try_from(bytes).map_err(|_| AttachmentError::InvalidReference)?,
        };
        if expected.is_some_and(|expected| *expected != reference) {
            return Err(AttachmentError::InvalidReference);
        }
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt;
            file.set_permissions(cap_std::fs::Permissions::from_mode(0o400))?;
        }
        file.sync_all()?;
        let shard = durable_subdir(&objects, &id[..2])?;
        link_object(&objects, &stage, &shard, &id, &id, bytes)?;

        let aliases = durable_subdir(&root, "files")?;
        let alias_shard = durable_subdir(&aliases, &id[..2])?;
        let directory = durable_subdir(&alias_shard, &id)?;
        link_object(&shard, &id, &directory, &reference.name, &id, bytes)?;
        Ok(reference)
    })();
    drop(file);
    let cleanup = objects.remove_file(&stage);
    let reference = publication?;
    cleanup?;
    Ok(reference)
}

fn link_object(
    from: &Dir,
    source_name: &str,
    into: &Dir,
    name: &str,
    expected_id: &str,
    bytes: u64,
) -> Result<(), AttachmentError> {
    match from.hard_link(source_name, into, name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            open_verified(into, name, expected_id, bytes)?;
        }
        Err(error) => return Err(error.into()),
    }
    sync_dir(into)?;
    Ok(())
}

fn open_verified(
    directory: &Dir,
    name: &str,
    id: &str,
    bytes: u64,
) -> Result<cap_std::fs::File, AttachmentError> {
    let mut file = open_regular(directory, name, bytes)?;
    let (actual, length) = copy_hashed(&mut (&mut file).take(bytes + 1), &mut io::sink())?;
    if length != bytes || actual != id {
        return Err(AttachmentError::InvalidReference);
    }
    file.rewind()?;
    Ok(file)
}

fn copy_hashed(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut bytes = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let data = &buffer[..read];
        writer.write_all(data)?;
        hasher.update(data);
        bytes += read as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), bytes))
}
