//! Prepare stored input images before choosing a Messages representation.

use std::collections::HashMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsh_attachment::AttachmentStore;
use dsh_protocol::message::{ContentBlock, ImageAttachmentRef, ImageMediaType, Message};
use tokio_util::sync::CancellationToken;

use super::config::{DeepSeekOptions, ImageBudget, ModelModality};
use super::wire::WireImageSource;
use crate::error::{LlmError, codes};

const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 4096;
const PATCH: u32 = 14;
const CELL: u32 = PATCH * 3;
const TOKEN_CAP: u32 = 1024;

pub type PreparedImages = HashMap<ImageAttachmentRef, WireImageSource>;

pub(crate) struct RequestImage {
    pub reference: ImageAttachmentRef,
    pub bytes: Vec<u8>,
    pub media_type: ImageMediaType,
}

impl RequestImage {
    pub fn format(&self) -> (&'static str, &'static str) {
        match self.media_type {
            ImageMediaType::Png => ("image/png", "png"),
            ImageMediaType::Jpeg => ("image/jpeg", "jpeg"),
            ImageMediaType::WebP => ("image/webp", "webp"),
            ImageMediaType::Gif => ("image/gif", "gif"),
        }
    }
}

#[derive(Default)]
pub(crate) struct RequestImages {
    pub images: Vec<RequestImage>,
    lengths: Vec<u64>,
}

impl RequestImages {
    pub fn inline(&self, budget: ImageBudget) -> Result<PreparedImages, LlmError> {
        let lengths: Vec<_> = self.lengths.iter().map(|len| len.div_ceil(3) * 4).collect();
        check_budget(&lengths, budget, "base64")?;
        Ok(self
            .images
            .iter()
            .map(|image| {
                let (media_type, _) = image.format();
                (
                    image.reference.clone(),
                    WireImageSource::Base64 {
                        media_type: media_type.to_owned(),
                        data: STANDARD.encode(&image.bytes),
                    },
                )
            })
            .collect())
    }
}

pub(crate) fn supports_images(options: &DeepSeekOptions, model: &str) -> bool {
    options
        .models
        .iter()
        .find(|entry| entry.id == model)
        .and_then(|entry| entry.input_modalities.as_ref())
        .is_some_and(|modalities| modalities.contains(&ModelModality::Image))
}

pub(crate) async fn prepare(
    messages: &[Message],
    store: Option<&AttachmentStore>,
    vision: bool,
    budget: ImageBudget,
    cancel: &CancellationToken,
) -> Result<RequestImages, LlmError> {
    if !vision {
        return Ok(RequestImages::default());
    }
    let images: Vec<_> = messages
        .iter()
        .filter_map(|message| match message {
            Message::User(message) => Some(&message.content),
            Message::Tool(message) => Some(&message.content),
            _ => None,
        })
        .flatten()
        .filter_map(|block| match block {
            ContentBlock::Image {
                attachment,
                offloaded,
            } if *offloaded != Some(true) => Some(attachment),
            _ => None,
        })
        .collect();
    if images.is_empty() {
        return Ok(RequestImages::default());
    }
    let store = store.ok_or_else(|| {
        LlmError::new(
            "DeepSeek Messages image input requires an attachment store",
            codes::UNSUPPORTED_CONTENT,
        )
    })?;
    let mut payloads = Vec::new();
    let mut sizes = HashMap::<&ImageAttachmentRef, u64>::new();
    let mut lengths = Vec::with_capacity(images.len());
    let mut total = 0_u64;
    for image in images {
        let length = if let Some(size) = sizes.get(image) {
            *size
        } else {
            let (width, height) = request_dimensions(image)?;
            let prepared = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(super::engine::aborted()),
                prepared = store.for_request(image, width, height, MAX_IMAGE_BYTES) => prepared,
            }
            .map_err(|error| {
                LlmError::new(
                    "Stored image could not be prepared for DeepSeek Messages",
                    codes::UNSUPPORTED_CONTENT,
                )
                .with_source(error)
            })?;
            let (bytes, media_type) = prepared;
            let length = bytes.len() as u64;
            if total.saturating_add(length) <= budget.max_bytes {
                payloads.push(RequestImage {
                    reference: image.clone(),
                    bytes,
                    media_type,
                });
            }
            sizes.insert(image, length);
            length
        };
        total = total.saturating_add(length);
        if total > budget.max_bytes {
            payloads.clear();
        }
        lengths.push(length);
    }
    check_budget(&lengths, budget, "raw")?;
    Ok(RequestImages {
        images: payloads,
        lengths,
    })
}

fn check_budget(
    lengths: &[u64],
    budget: ImageBudget,
    representation: &str,
) -> Result<(), LlmError> {
    let remove_bytes = lengths
        .iter()
        .copied()
        .fold(0_u64, u64::saturating_add)
        .saturating_sub(budget.max_bytes)
        .div_ceil(budget.byte_quantum)
        .saturating_mul(budget.byte_quantum);
    let remove_count = (lengths.len() as u64)
        .saturating_sub(budget.max_images)
        .div_ceil(budget.count_quantum)
        .saturating_mul(budget.count_quantum);
    let mut removed = 0_u64;
    let mut count = 0;
    for length in lengths {
        let bytes_fit = remove_bytes == 0
            || removed > remove_bytes
            || (budget.byte_quantum == 1 && removed == remove_bytes);
        if count >= remove_count && bytes_fit {
            break;
        }
        removed = removed.saturating_add(*length);
        count += 1;
    }
    if count == 0 {
        return Ok(());
    }
    Err(LlmError::new(
        format!("DeepSeek Messages {representation} request images exceed the route budget; {count} more oldest occurrence(s) must be offloaded."),
        codes::IMAGE_OFFLOAD_REQUIRED,
    ).with_image_offload(count as i64))
}

fn request_dimensions(image: &ImageAttachmentRef) -> Result<(u32, u32), LlmError> {
    let dimensions = u32::try_from(image.width)
        .ok()
        .zip(u32::try_from(image.height).ok());
    let Some((width, height)) = dimensions.filter(|(width, height)| *width > 0 && *height > 0)
    else {
        return Err(LlmError::new(
            "Invalid image dimensions",
            codes::UNSUPPORTED_CONTENT,
        ));
    };
    let tokens = u64::from(height.div_ceil(CELL)) * (u64::from(width.div_ceil(CELL)) + 1) + 2;
    let limit = if tokens <= u64::from(TOKEN_CAP) {
        width.max(height)
    } else {
        let aspect = f64::from(height) / f64::from(width);
        let ideal_width = (f64::from(TOKEN_CAP - 2) / aspect + 0.25).sqrt() - 0.5;
        let ideal_height = ideal_width * aspect;
        if ideal_width < 1.0 {
            (TOKEN_CAP - 2) / 2 * CELL
        } else if ideal_height < 1.0 {
            (TOKEN_CAP - 3) * CELL
        } else {
            let scale = (ideal_width.floor() * f64::from(CELL) / f64::from(width))
                .min(ideal_height.floor() * f64::from(CELL) / f64::from(height));
            ((f64::from(width.max(height)) * scale / f64::from(PATCH)).floor() as u32 * PATCH)
                .max(1)
        }
    }
    .min(MAX_IMAGE_SIDE);
    let scale = f64::from(limit.min(width.max(height))) / f64::from(width.max(height));
    Ok((
        (f64::from(width) * scale).floor().max(1.0) as u32,
        (f64::from(height) * scale).floor().max(1.0) as u32,
    ))
}
