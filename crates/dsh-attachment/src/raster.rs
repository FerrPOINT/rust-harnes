//! Validation and deterministic, bounded normalization of submitted rasters.

use std::io::Cursor;

use dsh_protocol::ids::AttachmentId;
use dsh_protocol::message::{Dimensions, ImageAttachmentRef, ImageMediaType};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use sha2::{Digest, Sha256};

use crate::AttachmentError;

pub(crate) const MAX_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 65_535;
const MAX_SOURCE_PIXELS: u64 = 64_000_000;
const NORMALIZED_PIXELS: u64 = 2048 * 2048;
const NORMALIZED_DIMENSION: u32 = 8192;
const NORMALIZED_TARGET_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct PreparedImage {
    pub reference: ImageAttachmentRef,
    pub bytes: Vec<u8>,
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn format(media: ImageMediaType) -> ImageFormat {
    match media {
        ImageMediaType::Png => ImageFormat::Png,
        ImageMediaType::Jpeg => ImageFormat::Jpeg,
        ImageMediaType::WebP => ImageFormat::WebP,
        ImageMediaType::Gif => ImageFormat::Gif,
    }
}

fn resize_bounds(width: u32, height: u32) -> (u32, u32) {
    let pixels = u64::from(width) * u64::from(height);
    let area_scale = (NORMALIZED_PIXELS as f64 / pixels as f64).sqrt();
    let edge_scale = f64::from(NORMALIZED_DIMENSION) / f64::from(width.max(height));
    let scale = 1.0_f64.min(area_scale).min(edge_scale);
    (
        (f64::from(width) * scale).floor().max(1.0) as u32,
        (f64::from(height) * scale).floor().max(1.0) as u32,
    )
}

fn display_name(name: Option<String>) -> Option<String> {
    let name = name?;
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = leaf.chars().filter(|ch| !ch.is_control()).collect();
    let clean: String = clean.trim().chars().take(255).collect();
    (!clean.is_empty()).then_some(clean)
}

pub(crate) fn prepare(
    bytes: Vec<u8>,
    declared: Option<ImageMediaType>,
    name: Option<String>,
) -> Result<PreparedImage, AttachmentError> {
    let expected = image::guess_format(&bytes).map_err(|_| AttachmentError::Unrecognized)?;
    if declared.is_some_and(|media| format(media) != expected) {
        return Err(AttachmentError::Format);
    }
    let media = match expected {
        ImageFormat::Png => ImageMediaType::Png,
        ImageFormat::Jpeg => ImageMediaType::Jpeg,
        ImageFormat::WebP => ImageMediaType::WebP,
        ImageFormat::Gif => ImageMediaType::Gif,
        _ => return Err(AttachmentError::Unrecognized),
    };
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), expected);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels > MAX_SOURCE_PIXELS {
        return Err(AttachmentError::Limit(
            "Image exceeds the configured pixel limit.",
        ));
    }
    let orientation = decoder.orientation()?;
    let mut raster = DynamicImage::from_decoder(decoder)?;
    let (data, media_type, width, height, original_dimensions) = if bytes.len()
        <= NORMALIZED_TARGET_BYTES
        && pixels <= NORMALIZED_PIXELS
        && width.max(height) <= NORMALIZED_DIMENSION
        && raster.color().bits_per_pixel() == 8 * u16::from(raster.color().channel_count())
        && clean_container(&bytes, expected)
    {
        (bytes, media, width, height, None)
    } else {
        raster.apply_orientation(orientation);
        let (target_width, target_height) = resize_bounds(raster.width(), raster.height());
        if target_width != raster.width() || target_height != raster.height() {
            raster = raster.resize_exact(
                target_width,
                target_height,
                image::imageops::FilterType::Lanczos3,
            );
        }
        let (data, media_type) = encode(raster, NORMALIZED_TARGET_BYTES)?;
        let original_dimensions =
            (target_width != width || target_height != height).then_some(Dimensions {
                width: i64::from(width),
                height: i64::from(height),
            });
        (
            data,
            media_type,
            target_width,
            target_height,
            original_dimensions,
        )
    };
    let reference = ImageAttachmentRef {
        attachment_id: AttachmentId::new(format!("sha256:{}", digest(&data))),
        media_type,
        bytes: data.len() as i64,
        width: i64::from(width),
        height: i64::from(height),
        name: display_name(name),
        original_dimensions,
    };
    Ok(PreparedImage {
        reference,
        bytes: data,
    })
}

fn encode(
    raster: DynamicImage,
    target_bytes: usize,
) -> Result<(Vec<u8>, ImageMediaType), AttachmentError> {
    if raster.color().has_alpha() {
        let rgba = DynamicImage::ImageRgba8(raster.into_rgba8());
        let mut bytes = Cursor::new(Vec::new());
        rgba.write_to(&mut bytes, ImageFormat::WebP)?;
        return Ok((bytes.into_inner(), ImageMediaType::WebP));
    }
    let rgb = DynamicImage::ImageRgb8(raster.into_rgb8());
    let mut smallest = Vec::new();
    for quality in [85, 75, 60] {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(&rgb)?;
        if bytes.len() <= target_bytes {
            return Ok((bytes, ImageMediaType::Jpeg));
        }
        if smallest.is_empty() || bytes.len() < smallest.len() {
            smallest = bytes;
        }
    }
    Ok((smallest, ImageMediaType::Jpeg))
}

pub(crate) fn request_variant(
    bytes: Vec<u8>,
    reference: &ImageAttachmentRef,
    width: u32,
    height: u32,
    max_bytes: usize,
) -> Result<(Vec<u8>, ImageMediaType), AttachmentError> {
    if bytes.len() <= max_bytes
        && i64::from(width) == reference.width
        && i64::from(height) == reference.height
    {
        return Ok((bytes, reference.media_type));
    }
    let image = image::load_from_memory_with_format(&bytes, format(reference.media_type))?;
    let image = image.resize_exact(width, height, image::imageops::FilterType::Lanczos3);
    encode(image, max_bytes)
}

pub(crate) fn verify_metadata(
    bytes: &[u8],
    reference: &ImageAttachmentRef,
) -> Result<(), AttachmentError> {
    let expected = format(reference.media_type);
    if image::guess_format(bytes)? != expected {
        return Err(AttachmentError::InvalidReference);
    }
    let (width, height) =
        ImageReader::with_format(Cursor::new(bytes), expected).into_dimensions()?;
    if i64::from(width) != reference.width
        || i64::from(height) != reference.height
        || width == 0
        || height == 0
        || width.max(height) > MAX_SOURCE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS
    {
        return Err(AttachmentError::InvalidReference);
    }
    Ok(())
}

// Keep bytes only for containers with neither ancillary metadata nor an
// animation. Everything else goes through the same metadata-free encoder.
fn clean_container(bytes: &[u8], format: ImageFormat) -> bool {
    match format {
        ImageFormat::Png => clean_png(bytes),
        ImageFormat::Jpeg => clean_jpeg(bytes),
        ImageFormat::WebP => clean_webp(bytes),
        _ => false,
    }
}

fn clean_png(bytes: &[u8]) -> bool {
    let mut pos = 8;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let Ok(length) = header[..4].try_into() else {
            return false;
        };
        let length = u32::from_be_bytes(length) as usize;
        pos += 12 + length;
        match &header[4..] {
            b"IHDR" | b"IDAT" | b"PLTE" | b"tRNS" | b"sRGB" => {}
            b"IEND" => return pos == bytes.len(),
            _ => return false,
        }
    }
    false
}

fn clean_webp(bytes: &[u8]) -> bool {
    let mut pos = 12;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let Ok(length) = header[4..].try_into() else {
            return false;
        };
        let length = u32::from_le_bytes(length) as usize;
        match &header[..4] {
            b"VP8 " | b"VP8L" | b"ALPH" => {}
            b"VP8X" if bytes.get(pos + 8).is_some_and(|flags| flags & !0x10 == 0) => {}
            _ => return false,
        }
        pos += 8 + length + (length & 1);
    }
    pos == bytes.len()
}

fn clean_jpeg(bytes: &[u8]) -> bool {
    // Inside a scan, 0xff00 escapes a sample byte and restart markers
    // have no payload. Between scans, skip each complete length-prefixed segment.
    let mut pos = 2;
    while let Some(offset) = bytes
        .get(pos..)
        .and_then(|tail| tail.iter().position(|byte| *byte == 0xff))
    {
        pos += offset;
        while bytes.get(pos) == Some(&0xff) {
            pos += 1;
        }
        let Some(&marker) = bytes.get(pos) else {
            return false;
        };
        pos += 1;
        match marker {
            0 | 0xd0..=0xd7 => continue,
            0xd9 => return pos == bytes.len(),
            0xe1..=0xef | 0xfe => return false,
            _ => {}
        }
        let Some(length) = bytes
            .get(pos..pos + 2)
            .and_then(|value| value.try_into().ok())
        else {
            return false;
        };
        let length = usize::from(u16::from_be_bytes(length));
        if length < 2
            || (marker == 0xe0 && (length != 16 || bytes.get(pos + 2..pos + 7) != Some(b"JFIF\0")))
        {
            return false;
        }
        pos += length;
    }
    false
}
