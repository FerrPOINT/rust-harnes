//! Owner-private, content-addressed storage of normalized image bytes.

use std::io::{self, Read, Write};
use std::path::Path;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use dsh_protocol::{ids::AttachmentId, message::ImageAttachmentRef};

use crate::AttachmentError;
use crate::raster::{MAX_IMAGE_BYTES, PreparedImage, digest, verify_metadata};

pub(crate) fn digest_id(attachment_id: &AttachmentId) -> Result<&str, AttachmentError> {
    let id = attachment_id
        .as_str()
        .strip_prefix("sha256:")
        .ok_or(AttachmentError::InvalidReference)?;
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(AttachmentError::InvalidReference);
    }
    Ok(id)
}

fn object_id(reference: &ImageAttachmentRef) -> Result<&str, AttachmentError> {
    if reference.bytes <= 0 || reference.bytes > MAX_IMAGE_BYTES as i64 {
        return Err(AttachmentError::InvalidReference);
    }
    digest_id(&reference.attachment_id)
}

pub(crate) fn sync_dir(directory: &Dir) -> io::Result<()> {
    #[cfg(unix)]
    directory.open(".")?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

pub(crate) fn create_root(path: &Path) -> io::Result<Dir> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let directory = Dir::open_ambient_dir(path, ambient_authority())?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        sync_dir(&Dir::open_ambient_dir(parent, ambient_authority())?)?;
    }
    Ok(directory)
}

pub(crate) fn durable_subdir(directory: &Dir, name: &str) -> io::Result<Dir> {
    directory.create_dir_all(name)?;
    let child = directory.open_dir(name)?;
    sync_dir(directory)?;
    Ok(child)
}

pub(crate) fn publish(
    path: &Path,
    images: Vec<PreparedImage>,
) -> Result<Vec<ImageAttachmentRef>, AttachmentError> {
    let root = create_root(path)?;
    let objects = durable_subdir(&root, "objects")?;
    let mut references = Vec::with_capacity(images.len());
    for image in images {
        let id = object_id(&image.reference)?;
        let shard_name = &id[..2];
        let shard = durable_subdir(&objects, shard_name)?;
        publish_one(&shard, id, &image)?;
        references.push(image.reference);
    }
    Ok(references)
}

pub(crate) fn new_staging(directory: &Dir) -> io::Result<(String, cap_std::fs::File)> {
    let temp = format!(".stage-{}", uuid::Uuid::new_v4());
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = directory.open_with(&temp, &options)?;
    Ok((temp, file))
}

fn publish_one(directory: &Dir, id: &str, image: &PreparedImage) -> Result<(), AttachmentError> {
    let (temp, mut file) = new_staging(directory)?;
    let publish = (|| {
        file.write_all(&image.bytes)?;
        // Sync the object before exposing its digest to readers.
        file.sync_all()?;
        match directory.hard_link(&temp, directory, id) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                read_object(directory, id, &image.reference)?;
            }
            Err(error) => return Err(AttachmentError::Io(error)),
        }
        sync_dir(directory)?;
        Ok(())
    })();
    drop(file);
    let cleanup = directory.remove_file(&temp);
    publish?;
    cleanup?;
    Ok(())
}

pub(crate) fn open_regular(
    directory: &Dir,
    name: &str,
    bytes: u64,
) -> Result<cap_std::fs::File, AttachmentError> {
    let metadata = directory.symlink_metadata(name)?;
    if !metadata.is_file() || metadata.len() != bytes {
        return Err(AttachmentError::InvalidReference);
    }
    let file = directory.open(name)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() != bytes {
        return Err(AttachmentError::InvalidReference);
    }
    Ok(file)
}

fn read_object(
    directory: &Dir,
    id: &str,
    reference: &ImageAttachmentRef,
) -> Result<Vec<u8>, AttachmentError> {
    let file = open_regular(directory, id, reference.bytes as u64)?;
    let mut bytes = Vec::with_capacity(reference.bytes as usize);
    file.take(reference.bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    verify(&bytes, reference)?;
    Ok(bytes)
}

pub(crate) fn verify(bytes: &[u8], reference: &ImageAttachmentRef) -> Result<(), AttachmentError> {
    if bytes.len() != reference.bytes as usize || digest(bytes) != object_id(reference)? {
        return Err(AttachmentError::InvalidReference);
    }
    verify_metadata(bytes, reference)
}

pub(crate) fn load(
    path: &Path,
    reference: &ImageAttachmentRef,
) -> Result<Vec<u8>, AttachmentError> {
    let id = object_id(reference)?;
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    let directory = root.open_dir(Path::new("objects").join(&id[..2]))?;
    read_object(&directory, id, reference)
}
