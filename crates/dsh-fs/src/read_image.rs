use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use dsh_attachment::{AttachmentError, AttachmentStore};
use dsh_protocol::events::ToolError;
use dsh_protocol::message::{ContentBlock, ImageAttachmentRef, ImageMediaType};
use dsh_tools::{CancelToken, Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::args::{self, ParamKind, ParamSpec};
use crate::{AttachmentReader, FsContext};

/// The workspace capability that resolves, reads and admits an image.
#[async_trait]
pub trait ReadImageSource: Send + Sync {
    /// Return the display path and a reference already durable in the session catalog.
    async fn save(
        &self,
        path: &str,
        declared: Option<ImageMediaType>,
        cancel: &CancelToken,
    ) -> Result<(String, ImageAttachmentRef), ToolFailure>;
}

pub(crate) struct LocalImageSource {
    pub ctx: Arc<FsContext>,
    pub attachment_reader: Option<Arc<dyn AttachmentReader>>,
    pub store: AttachmentStore,
}

#[async_trait]
impl ReadImageSource for LocalImageSource {
    async fn save(
        &self,
        path: &str,
        declared: Option<ImageMediaType>,
        cancel: &CancelToken,
    ) -> Result<(String, ImageAttachmentRef), ToolFailure> {
        let (file, display) = self
            .ctx
            .open_read(path, self.attachment_reader.as_deref())
            .await?;
        if cancel.is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        let name = display.rsplit(['/', '\\']).next().unwrap_or(&display);
        let image = self
            .store
            .save_image(file, declared, name.to_owned())
            .await
            .map_err(|error| image_attachment_failure(&display, error))?;
        Ok((display, image))
    }
}

/// The same model-facing image operation for local and SSH workspaces.
pub struct ReadImageTool {
    source: Arc<dyn ReadImageSource>,
    model: String,
    accepts_images: bool,
    parameters: Map<String, Value>,
}

fn file_path_parameter() -> ParamSpec {
    ParamSpec {
        name: "file_path",
        kind: ParamKind::Str,
        required: true,
        description: "Path to the image file, resolved by the filesystem backend.".to_owned(),
    }
}

impl ReadImageTool {
    /// Bind one workspace source and the selected model's capability.
    pub fn new(source: Arc<dyn ReadImageSource>, model: String, accepts_images: bool) -> Self {
        Self {
            source,
            model,
            accepts_images,
            parameters: args::parameters_schema(&[file_path_parameter()]),
        }
    }
}

fn image_failure(
    path: &str,
    name: &str,
    code: &str,
    detail: impl std::fmt::Display,
) -> ToolFailure {
    ToolFailure::with_info(
        format!("cannot read {path:?} as an image: {detail}"),
        ToolError {
            name: name.to_owned(),
            code: code.to_owned(),
            reason: None,
        },
    )
}

/// Project a storage or preprocessing failure with the same tool error identity.
pub fn image_attachment_failure(path: &str, error: AttachmentError) -> ToolFailure {
    let code = match error {
        AttachmentError::Format => "IMAGE_TYPE_MISMATCH",
        AttachmentError::Unrecognized | AttachmentError::Image(_) => "INVALID_IMAGE",
        AttachmentError::Limit(_) => "IMAGE_TOO_LARGE",
        _ => "ATTACHMENT_WRITE_FAILED",
    };
    image_failure(path, "AttachmentError", code, error)
}

#[async_trait]
impl Tool for ReadImageTool {
    fn name(&self) -> &str {
        "read_image"
    }

    fn description(&self) -> &str {
        "Read a PNG/JPEG/WebP/GIF file and return the image itself. Large images are downscaled +         automatically; do not install image libraries or create thumbnails to inspect an image."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        args::validate_args(&[file_path_parameter()], args)?;
        let path = args::non_blank_file_path(args)?;
        let declared = match Path::new(&path)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None => None,
            Some("png") => Some(ImageMediaType::Png),
            Some("jpg" | "jpeg") => Some(ImageMediaType::Jpeg),
            Some("webp") => Some(ImageMediaType::WebP),
            Some("gif") => Some(ImageMediaType::Gif),
            Some(_) => {
                return Err(image_failure(
                    &path,
                    "ImageInputError",
                    "IMAGE_UNSUPPORTED_FORMAT",
                    "choose a PNG/JPEG/WebP/GIF file or a file without an extension",
                ));
            }
        };
        if !self.accepts_images {
            return Err(image_failure(
                &path,
                "ImageInputError",
                "IMAGE_UNSUPPORTED_MODEL",
                format_args!("model {:?} does not declare image input", self.model),
            ));
        }
        let (display, image) = self
            .source
            .save(&path, declared, ctx.cancel_token())
            .await?;
        Ok(json!({ "path": display, "image": image }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let Some(path) = value["path"].as_str() else {
            return vec![ContentBlock::Text {
                text: value.to_string(),
            }];
        };
        let Ok(image) = serde_json::from_value::<ImageAttachmentRef>(value["image"].clone()) else {
            return vec![ContentBlock::Text {
                text: value.to_string(),
            }];
        };
        let media = value["image"]["mediaType"].as_str().unwrap_or_default();
        let scaled = image
            .original_dimensions
            .as_ref()
            .map_or_else(String::new, |original| {
                let x = format!("{:.2}", original.width as f64 / image.width as f64);
                let y = format!("{:.2}", original.height as f64 / image.height as f64);
                let advice = if x == y {
                    format!("multiply coordinates by {x}")
                } else {
                    format!("multiply x coordinates by {x} and y coordinates by {y}")
                };
                format!(
                    " (downscaled from {}x{} px; {advice} to locate features in the original file)",
                    original.width, original.height,
                )
            });
        vec![
            ContentBlock::Text {
                text: format!(
                    "<path>{path}</path>\n<type>image</type>\n<content>\n{media} image, {}x{} px, {} bytes{scaled}\n</content>",
                    image.width, image.height, image.bytes
                ),
            },
            ContentBlock::Image {
                attachment: image,
                offloaded: None,
            },
        ]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        Some(json!({ "path": value["path"] }))
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}
