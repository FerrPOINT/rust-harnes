//! Attachment references retained by the imported journals.

use std::collections::HashSet;
use std::path::Path;

use dsh_attachment::AttachmentStore;
use dsh_protocol::events::SessionEventKind;
use dsh_protocol::message::{ContentBlock, FileAttachmentRef, ImageAttachmentRef};
use dsh_protocol::session::SessionRecord;

use crate::SessionError;

#[derive(Default)]
pub(super) struct AttachmentManifest {
    files: HashSet<FileAttachmentRef>,
    images: HashSet<ImageAttachmentRef>,
}

impl AttachmentManifest {
    fn observe_blocks(&mut self, blocks: &[ContentBlock]) {
        for block in blocks {
            match block {
                ContentBlock::File { attachment } => {
                    self.files.insert(attachment.clone());
                }
                ContentBlock::Image { attachment, .. } => {
                    self.images.insert(attachment.clone());
                }
                _ => {}
            }
        }
    }

    pub fn observe(&mut self, records: &[SessionRecord]) {
        for record in records {
            let SessionRecord::Event(event) = record else {
                continue;
            };
            match &event.kind {
                SessionEventKind::UserMessage(message) => self.observe_blocks(&message.content),
                SessionEventKind::AssistantMessage(data) => {
                    self.observe_blocks(&data.message.content)
                }
                SessionEventKind::ToolResult(data) => self.observe_blocks(&data.message.content),
                SessionEventKind::ToolPtcDispatch(data) => self.observe_blocks(&data.content),
                SessionEventKind::TeamMessageQueued(data) => {
                    self.observe_blocks(&data.message.content)
                }
                SessionEventKind::SystemMessage(data) => self.observe_blocks(&data.message.content),
                SessionEventKind::DeveloperMessage(data) => {
                    self.observe_blocks(&data.message.content)
                }
                SessionEventKind::AgentInboxSpliced(data) => {
                    for message in &data.inserted {
                        self.observe_blocks(&message.content);
                    }
                }
                SessionEventKind::CompactionSummary(data) => {
                    self.observe_blocks(&data.summary);
                    if let Some(raw) = &data.raw_output {
                        self.observe_blocks(raw);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn len(&self) -> usize {
        self.files.len() + self.images.len()
    }

    pub fn copy_to(&self, source: Option<&Path>, catalog: &Path) -> Result<(), SessionError> {
        if self.len() == 0 {
            return Ok(());
        }
        let source = source.ok_or_else(|| SessionError::InvalidInput(
            "session logs contain attachments; supply --attachments-from with the source attachments/v1 directory".to_owned()
        ))?;
        let origin = AttachmentStore::new(source.to_owned());
        let staged = AttachmentStore::under_catalog(catalog);
        for file in &self.files {
            staged.copy_file_from(&origin, file).map_err(|error| {
                SessionError::Corruption(format!(
                    "file attachment {} {:?}: {error}",
                    file.attachment_id, file.name
                ))
            })?;
        }
        for image in &self.images {
            staged.copy_image_from(&origin, image).map_err(|error| {
                SessionError::Corruption(format!(
                    "image attachment {}: {error}",
                    image.attachment_id
                ))
            })?;
        }
        self.verify_in(catalog)
    }

    pub fn verify_in(&self, catalog: &Path) -> Result<(), SessionError> {
        let store = AttachmentStore::under_catalog(catalog);
        for file in &self.files {
            store.open_file(file).map_err(|error| {
                SessionError::Corruption(format!(
                    "imported file attachment {} {:?}: {error}",
                    file.attachment_id, file.name
                ))
            })?;
        }
        for image in &self.images {
            store.verify_image(image).map_err(|error| {
                SessionError::Corruption(format!(
                    "imported image attachment {}: {error}",
                    image.attachment_id
                ))
            })?;
        }
        Ok(())
    }
}
