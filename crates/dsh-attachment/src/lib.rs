//! Profile-local durable image and verbatim file attachments.

#![forbid(unsafe_code)]

mod files;
mod raster;
mod storage;

pub use files::project_file_handles;

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsh_protocol::jsonrpc::InlineImageBlock;
use dsh_protocol::message::{FileAttachmentRef, ImageAttachmentRef, ImageMediaType};
use tokio::sync::Semaphore;

use crate::raster::{MAX_IMAGE_BYTES, PreparedImage, prepare};

const MAX_IMAGES: usize = 20;
const MAX_BATCH_BYTES: usize = 200 * 1024 * 1024;
const CONCURRENT_TRANSFORMS: usize = 2;

/// Validation, local storage, or object integrity failure.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    /// Invalid or noncanonical base64.
    #[error("Inline image requires canonical base64.")]
    Base64,
    /// Source count, bytes or dimensions exceed the configured budget.
    #[error("{0}")]
    Limit(&'static str),
    /// The image bytes do not match the declared format.
    #[error("Declared image type does not match its bytes.")]
    Format,
    /// Submitted bytes are not a supported raster container.
    #[error("Image is corrupt or unsupported.")]
    Unrecognized,
    /// The source raster could not be decoded or normalized.
    #[error("Invalid image: {0}")]
    Image(#[from] image::ImageError),
    /// A durable reference is malformed or disagrees with the stored object.
    #[error("Attachment reference is invalid or disagrees with its stored object.")]
    InvalidReference,
    /// File access failed.
    #[error("Attachment store: {0}")]
    Io(#[from] io::Error),
    /// A bounded blocking worker ended unexpectedly.
    #[error("Attachment worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
}

/// Read and normalize a raster from an authorized handle without publishing it.
/// The SSH helper uses this before transferring the normalized object.
pub fn prepare_image(
    source: impl Read,
    declared: Option<ImageMediaType>,
    name: String,
) -> Result<(ImageAttachmentRef, Vec<u8>), AttachmentError> {
    let PreparedImage { reference, bytes } = read_image(source, declared, name)?;
    Ok((reference, bytes))
}

fn read_image(
    source: impl Read,
    declared: Option<ImageMediaType>,
    name: String,
) -> Result<PreparedImage, AttachmentError> {
    let mut bytes = Vec::new();
    source
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(AttachmentError::Limit(
            "Image exceeds the configured byte limit.",
        ));
    }
    prepare(bytes, declared, Some(name))
}

/// A persistent image object store selected once for a server profile.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    root: PathBuf,
    transforms: Arc<Semaphore>,
}

impl AttachmentStore {
    /// Establish the object root without opening or creating any files.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            transforms: Arc::new(Semaphore::new(CONCURRENT_TRANSFORMS)),
        }
    }

    /// Durable location inside the session catalog that owns the references.
    pub fn under_catalog(sessions: &Path) -> Self {
        Self::new(sessions.join(".attachments").join("v1"))
    }

    /// Object root used for workspace boundary validation.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Save a stream byte-for-byte, with a portable display-name alias.
    pub fn save_file(
        &self,
        source: impl Read,
        name: &str,
    ) -> Result<FileAttachmentRef, AttachmentError> {
        files::save(&self.root, source, name, None)
    }

    /// Verify a source reference before publishing the same bytes and name here.
    pub fn copy_file_from(
        &self,
        source: &Self,
        reference: &FileAttachmentRef,
    ) -> Result<(), AttachmentError> {
        let file = source.open_file(reference)?;
        files::save(&self.root, file, &reference.name, Some(reference)).map(drop)
    }

    /// Verify and publish a normalized image from an offline catalog.
    pub fn copy_image_from(
        &self,
        source: &Self,
        reference: &ImageAttachmentRef,
    ) -> Result<(), AttachmentError> {
        let bytes = storage::load(&source.root, reference)?;
        storage::publish(
            &self.root,
            vec![PreparedImage {
                bytes,
                reference: reference.clone(),
            }],
        )
        .map(drop)
    }

    /// Read and validate a normalized image without re-encoding it.
    pub fn verify_image(&self, reference: &ImageAttachmentRef) -> Result<(), AttachmentError> {
        storage::load(&self.root, reference).map(drop)
    }

    /// Validate the shape and derive the exact path used for a file handle.
    pub fn file_path(&self, reference: &FileAttachmentRef) -> Result<PathBuf, AttachmentError> {
        files::file_path(&self.root, reference)
    }

    /// Find a stored regular alias before advertising it to the model.
    pub fn available_file_path(
        &self,
        reference: &FileAttachmentRef,
    ) -> Result<PathBuf, AttachmentError> {
        files::available(&self.root, reference)
    }

    /// Open the exact stored bytes with a checked hash and a read-only handle.
    pub fn open_file(
        &self,
        reference: &FileAttachmentRef,
    ) -> Result<std::fs::File, AttachmentError> {
        files::open_file(&self.root, reference)
    }

    /// Validate every source before publishing any object. References are
    /// returned in input order only when the objects are durable.
    pub async fn admit(
        &self,
        images: Vec<InlineImageBlock>,
    ) -> Result<Vec<ImageAttachmentRef>, AttachmentError> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        validate_batch(&images)?;
        self.publish_images(move || {
            images
                .into_iter()
                .map(|input| {
                    let bytes = STANDARD
                        .decode(input.data)
                        .map_err(|_| AttachmentError::Base64)?;
                    prepare(bytes, Some(input.mime_type), input.name)
                })
                .collect()
        })
        .await
    }

    /// Validate and publish one image from an already authorized file handle.
    /// Omit the declaration only when the file has no image extension.
    pub async fn save_image(
        &self,
        source: impl Read + Send + 'static,
        declared: Option<ImageMediaType>,
        name: String,
    ) -> Result<ImageAttachmentRef, AttachmentError> {
        let mut references = self
            .publish_images(move || Ok(vec![read_image(source, declared, name)?]))
            .await?;
        references.pop().ok_or(AttachmentError::InvalidReference)
    }

    /// Verify and publish a normalized object received from the pinned helper.
    pub async fn save_prepared_image(
        &self,
        reference: ImageAttachmentRef,
        bytes: Vec<u8>,
    ) -> Result<ImageAttachmentRef, AttachmentError> {
        let mut references = self
            .publish_images(move || {
                storage::verify(&bytes, &reference)?;
                Ok(vec![PreparedImage { reference, bytes }])
            })
            .await?;
        references.pop().ok_or(AttachmentError::InvalidReference)
    }

    async fn publish_images(
        &self,
        prepare: impl FnOnce() -> Result<Vec<PreparedImage>, AttachmentError> + Send + 'static,
    ) -> Result<Vec<ImageAttachmentRef>, AttachmentError> {
        let permit = Arc::clone(&self.transforms)
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            storage::publish(&root, prepare()?)
        })
        .await?
    }

    /// Read bytes after checking their digest, length, format and dimensions
    /// against the journaled reference.
    pub async fn load(&self, reference: &ImageAttachmentRef) -> Result<Vec<u8>, AttachmentError> {
        let root = self.root.clone();
        let reference = reference.clone();
        tokio::task::spawn_blocking(move || storage::load(&root, &reference)).await?
    }

    /// Prepare a model-sized representation without changing the saved image.
    pub async fn for_request(
        &self,
        reference: &ImageAttachmentRef,
        width: u32,
        height: u32,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, ImageMediaType), AttachmentError> {
        if width == 0
            || height == 0
            || i64::from(width) > reference.width
            || i64::from(height) > reference.height
        {
            return Err(AttachmentError::InvalidReference);
        }
        let permit = Arc::clone(&self.transforms)
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let root = self.root.clone();
        let reference = reference.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = storage::load(&root, &reference)?;
            raster::request_variant(bytes, &reference, width, height, max_bytes)
        })
        .await?
    }
}

fn validate_batch(images: &[InlineImageBlock]) -> Result<(), AttachmentError> {
    if images.len() > MAX_IMAGES {
        return Err(AttachmentError::Limit("Too many images in one message."));
    }
    let mut total = 0;
    for image in images {
        let encoded = image.data.as_bytes();
        if encoded.is_empty() || encoded.len() % 4 != 0 {
            return Err(AttachmentError::Base64);
        }
        let padding = encoded
            .iter()
            .rev()
            .take(2)
            .take_while(|byte| **byte == b'=')
            .count();
        let bytes = encoded.len() / 4 * 3 - padding;
        if bytes > MAX_IMAGE_BYTES {
            return Err(AttachmentError::Limit(
                "Image exceeds the configured byte limit.",
            ));
        }
        total += bytes;
        if total > MAX_BATCH_BYTES {
            return Err(AttachmentError::Limit(
                "Message images exceed the configured aggregate byte limit.",
            ));
        }
    }
    Ok(())
}
