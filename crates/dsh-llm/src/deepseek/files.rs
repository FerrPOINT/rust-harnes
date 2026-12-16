//! Anthropic-compatible Files API for deterministic request image variants.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use chrono::{DateTime, Utc};
use regex::Regex;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::config::{DeepSeekOptions, FilesPolicy, MESSAGES_FILES_BETA, messages_api_root};
use super::engine::{self, Wait};
use super::file_index::FileIndex;
use super::images::{PreparedImages, RequestImage, RequestImages};
use super::transport::{compile_regex, provider_error_detail};
use super::wire::WireImageSource;
use crate::error::{LlmError, codes};

pub(super) struct FileStore {
    index: FileIndex,
    inflight: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl FileStore {
    pub fn new(attachment_root: &Path) -> Self {
        Self {
            index: FileIndex::new(attachment_root.join("deepseek-uploads.sqlite")),
            inflight: Mutex::default(),
        }
    }

    fn image_lock(&self, scope: &str, variant: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        let key = format!("{scope}:{variant}");
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }
}

pub(super) struct Files<'a> {
    client: &'a reqwest::Client,
    api_key: &'a str,
    user_agent: &'a str,
    url: String,
    scope: String,
    policy: FilesPolicy,
    store: &'a FileStore,
}

pub(super) struct FileAttempt {
    pub sources: PreparedImages,
    used: Vec<(String, String)>,
}

impl<'a> Files<'a> {
    pub fn new(
        client: &'a reqwest::Client,
        options: &DeepSeekOptions,
        store: &'a FileStore,
        user_agent: &'a str,
        api_key: &'a str,
    ) -> Self {
        let root = messages_api_root(&options.base_url);
        let mut hash = Sha256::new();
        hash.update(root.as_bytes());
        hash.update(b"\0");
        hash.update(api_key.as_bytes());
        Self {
            client,
            api_key,
            user_agent,
            url: format!("{root}/files"),
            scope: format!("{:x}", hash.finalize()),
            policy: options.files,
            store,
        }
    }

    pub async fn resolve(
        &self,
        request: &RequestImages,
        cancel: &CancellationToken,
    ) -> Result<Option<FileAttempt>, LlmError> {
        if request.images.is_empty() {
            return Ok(None);
        }
        let mut sources = PreparedImages::new();
        let mut used = Vec::new();
        for image in &request.images {
            let variant = format!("{:x}", Sha256::digest(&image.bytes));
            let file_id = match engine::wait(
                self.policy.timeout,
                cancel,
                self.ensure(image, &variant, &used),
            )
            .await
            {
                Wait::Value(Ok(file_id)) => file_id,
                Wait::Value(Err(error)) => {
                    if cancel.is_cancelled() {
                        return Err(engine::aborted());
                    }
                    tracing::debug!(code = error.code(), "DeepSeek Files resolution failed");
                    return Ok(None);
                }
                Wait::Timeout => {
                    tracing::debug!("DeepSeek Files resolution timed out");
                    return Ok(None);
                }
                Wait::Cancelled => return Err(engine::aborted()),
            };
            sources.insert(
                image.reference.clone(),
                WireImageSource::File {
                    file_id: file_id.clone(),
                },
            );
            used.push((variant, file_id));
        }
        Ok(Some(FileAttempt { sources, used }))
    }

    pub async fn invalidate_rejected(
        &self,
        attempt: &FileAttempt,
        detail: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, LlmError> {
        if !(FILE_FACT.is_match(detail) && STALE_FACT.is_match(detail)
            || INVALID_FILE_ID.is_match(detail))
        {
            return Ok(false);
        }
        let named: Vec<_> = attempt
            .used
            .iter()
            .filter(|(_, file_id)| names_file(detail, file_id))
            .cloned()
            .collect();
        let rejected = if named.is_empty() {
            &attempt.used
        } else {
            &named
        };
        match engine::wait(
            self.policy.timeout,
            cancel,
            self.store.index.invalidate(&self.scope, rejected),
        )
        .await
        {
            Wait::Value(result) => result?,
            Wait::Timeout => return Err(engine::idle_timeout()),
            Wait::Cancelled => return Err(engine::aborted()),
        }
        Ok(true)
    }

    async fn ensure(
        &self,
        image: &RequestImage,
        variant: &str,
        used: &[(String, String)],
    ) -> Result<String, LlmError> {
        let lock = self.store.image_lock(&self.scope, variant);
        let _guard = lock.lock().await;
        if let Some(file_id) = self
            .store
            .index
            .reusable(&self.scope, variant, self.refresh_at())
            .await?
        {
            return Ok(file_id);
        }

        let remote = match self.upload(image, variant).await {
            Err(error) if error.code() == codes::QUOTA => {
                if !self.reclaim(used).await? {
                    return Err(error);
                }
                self.upload(image, variant).await?
            }
            result => result?,
        };
        let expiry = remote.created_at + i64::from(self.policy.expiry_seconds);
        let selected = self
            .store
            .index
            .commit(
                &self.scope,
                variant,
                &remote.id,
                remote.created_at,
                expiry,
                self.refresh_at(),
            )
            .await?;
        if selected != remote.id {
            let _ = self.delete(&remote.id).await;
        }
        Ok(selected)
    }

    fn refresh_at(&self) -> i64 {
        Utc::now().timestamp() + i64::from(self.policy.refresh_margin_seconds)
    }

    async fn reclaim(&self, used: &[(String, String)]) -> Result<bool, LlmError> {
        let count = self.policy.quota_cleanup_batch;
        let oldest = self
            .store
            .index
            .oldest(&self.scope, count + used.len() as u16)
            .await?;
        let mut deleted = false;
        for mapping in oldest
            .into_iter()
            .filter(|entry| !used.contains(entry))
            .take(usize::from(count))
        {
            self.delete(&mapping.1).await?;
            self.store.index.invalidate(&self.scope, &[mapping]).await?;
            deleted = true;
        }
        Ok(deleted)
    }

    fn send(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header("user-agent", self.user_agent)
            .header("x-api-key", self.api_key)
            .header("anthropic-version", super::ANTHROPIC_VERSION)
            .header("anthropic-beta", MESSAGES_FILES_BETA)
    }

    async fn upload(&self, image: &RequestImage, variant: &str) -> Result<UploadedFile, LlmError> {
        let (media_type, extension) = image.format();
        let filename = format!(
            "dsh-{}-{}.{extension}",
            &image.reference.attachment_id.as_str()[7..23],
            &variant[..8]
        );
        let part = Part::bytes(image.bytes.clone())
            .file_name(filename.clone())
            .mime_str(media_type)
            .map_err(engine::transport_failed)?;
        let form = Form::new()
            .text("expires_after[anchor]", "created_at")
            .text(
                "expires_after[seconds]",
                self.policy.expiry_seconds.to_string(),
            )
            .part("file", part);
        let response = self
            .send(self.client.post(&self.url).multipart(form))
            .send()
            .await
            .map_err(engine::transport_failed)?;
        let status = response.status();
        if !status.is_success() {
            let raw = response.json().await.unwrap_or_default();
            let detail = provider_error_detail(&raw);
            let code = if STORAGE_QUOTA.is_match(&detail) {
                codes::QUOTA
            } else {
                codes::FILES_API
            };
            return Err(LlmError::new("DeepSeek Files upload rejected", code)
                .with_status(i64::from(status.as_u16())));
        }
        let result: UploadResponse = response.json().await.map_err(|error| {
            invalid_upload()
                .with_source(error)
                .with_status(i64::from(status.as_u16()))
        })?;
        let created_at = DateTime::parse_from_rfc3339(&result.created_at)
            .map_err(|error| invalid_upload().with_source(error))?
            .timestamp();
        if result.kind != "file"
            || !valid_file_id(&result.id)
            || result.mime_type.is_empty()
            || result.size_bytes != image.bytes.len()
            || result.filename.is_empty()
            || created_at < 0
        {
            return Err(invalid_upload());
        }
        Ok(UploadedFile {
            id: result.id,
            created_at,
        })
    }

    async fn delete(&self, file_id: &str) -> Result<(), LlmError> {
        let mut url = reqwest::Url::parse(&self.url).map_err(|error| {
            LlmError::new("DeepSeek Files URL is invalid", codes::INVALID_CONFIG).with_source(error)
        })?;
        url.path_segments_mut()
            .map_err(|()| LlmError::new("DeepSeek Files URL is invalid", codes::INVALID_CONFIG))?
            .push(file_id);
        let response = self
            .send(self.client.delete(url))
            .send()
            .await
            .map_err(engine::transport_failed)?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !status.is_success() {
            return Err(
                LlmError::new("DeepSeek Files deletion rejected", codes::FILES_API)
                    .with_status(i64::from(status.as_u16())),
            );
        }
        let result: DeleteResponse = response.json().await.map_err(|error| {
            LlmError::new(
                "DeepSeek Files deletion returned invalid JSON",
                codes::INVALID_RESPONSE,
            )
            .with_source(error)
        })?;
        if result.id != file_id || result.kind != "file_deleted" {
            return Err(LlmError::new(
                "DeepSeek Files deletion returned an invalid object",
                codes::INVALID_RESPONSE,
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct UploadResponse {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    size_bytes: usize,
    created_at: String,
    filename: String,
    mime_type: String,
}

struct UploadedFile {
    id: String,
    created_at: i64,
}

#[derive(Deserialize)]
struct DeleteResponse {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}

fn invalid_upload() -> LlmError {
    LlmError::new(
        "DeepSeek Files API returned an invalid upload response",
        codes::INVALID_RESPONSE,
    )
}

fn valid_file_id(file_id: &str) -> bool {
    file_id
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && file_id.len() <= 512
        && file_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

static STORAGE_QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)storage.{0,30}(?:quota|limit)|files?[_ -]+(?:quota|count|limit)|too many (?:stored )?files|stored files",
    )
});

static FILE_FACT: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r"(?i)\bfile(?:[_ -]?(?:id|api|not[_ -]?found|deleted|expired))?")
});
static STALE_FACT: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)expired|not[_ -]?found|deleted|do(?:es)? not exist|not created under (?:this|your) account",
    )
});
static INVALID_FILE_ID: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r"(?i)invalid.{0,20}file[_ -]?(?:id|api)|file[_ -]?(?:id|api).{0,20}invalid")
});

fn names_file(detail: &str, file_id: &str) -> bool {
    let identifier = |value: char| value.is_alphanumeric() || matches!(value, '_' | '-');
    detail.match_indices(file_id).any(|(position, _)| {
        !detail[..position]
            .chars()
            .next_back()
            .is_some_and(identifier)
            && !detail[position + file_id.len()..]
                .chars()
                .next()
                .is_some_and(identifier)
    })
}
