//! Durable mappings for one profile's DeepSeek image uploads.

use std::path::PathBuf;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use tokio::sync::OnceCell;

use crate::error::{LlmError, codes};

pub(super) struct FileIndex {
    path: PathBuf,
    pool: OnceCell<SqlitePool>,
}

impl FileIndex {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            pool: OnceCell::new(),
        }
    }

    async fn database(&self) -> Result<&SqlitePool, LlmError> {
        self.pool
            .get_or_try_init(|| async {
                let options = SqliteConnectOptions::new()
                    .filename(&self.path)
                    .create_if_missing(true)
                    .busy_timeout(Duration::from_secs(5));
                let pool = SqlitePoolOptions::new()
                    .max_connections(2)
                    .connect_with(options)
                    .await?;
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS image_upload (
                scope TEXT NOT NULL,
                variant TEXT NOT NULL,
                file_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                PRIMARY KEY (scope, variant)
            )",
                )
                .execute(&pool)
                .await?;
                Ok(pool)
            })
            .await
            .map_err(index_error)
    }

    pub async fn reusable(
        &self,
        scope: &str,
        variant: &str,
        refresh_at: i64,
    ) -> Result<Option<String>, LlmError> {
        sqlx::query_scalar(
            "SELECT file_id FROM image_upload
            WHERE scope = ? AND variant = ? AND expires_at > ?",
        )
        .bind(scope)
        .bind(variant)
        .bind(refresh_at)
        .fetch_optional(self.database().await?)
        .await
        .map_err(index_error)
    }

    pub async fn commit(
        &self,
        scope: &str,
        variant: &str,
        file_id: &str,
        created_at: i64,
        expires_at: i64,
        refresh_at: i64,
    ) -> Result<String, LlmError> {
        // A process which uploads concurrently must use the same winner until it expires.
        sqlx::query_scalar("INSERT INTO image_upload (scope, variant, file_id, created_at, expires_at)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT (scope, variant) DO UPDATE SET
                file_id = CASE WHEN image_upload.expires_at <= ? THEN excluded.file_id ELSE image_upload.file_id END,
                created_at = CASE WHEN image_upload.expires_at <= ? THEN excluded.created_at ELSE image_upload.created_at END,
                expires_at = CASE WHEN image_upload.expires_at <= ? THEN excluded.expires_at ELSE image_upload.expires_at END
            RETURNING file_id")
            .bind(scope)
            .bind(variant)
            .bind(file_id)
            .bind(created_at)
            .bind(expires_at)
            .bind(refresh_at)
            .bind(refresh_at)
            .bind(refresh_at)
            .fetch_one(self.database().await?)
            .await
            .map_err(index_error)
    }

    pub async fn invalidate(
        &self,
        scope: &str,
        generations: &[(String, String)],
    ) -> Result<(), LlmError> {
        let mut transaction = self.database().await?.begin().await.map_err(index_error)?;
        for (variant, file_id) in generations {
            sqlx::query("DELETE FROM image_upload WHERE scope = ? AND variant = ? AND file_id = ?")
                .bind(scope)
                .bind(variant)
                .bind(file_id)
                .execute(&mut *transaction)
                .await
                .map_err(index_error)?;
        }
        transaction.commit().await.map_err(index_error)
    }

    pub async fn oldest(&self, scope: &str, count: u16) -> Result<Vec<(String, String)>, LlmError> {
        sqlx::query_as(
            "SELECT variant, file_id FROM image_upload
            WHERE scope = ? ORDER BY created_at, variant LIMIT ?",
        )
        .bind(scope)
        .bind(i64::from(count))
        .fetch_all(self.database().await?)
        .await
        .map_err(index_error)
    }
}

fn index_error(error: sqlx::Error) -> LlmError {
    LlmError::new(
        "DeepSeek Files upload index failed",
        codes::INVALID_RESPONSE,
    )
    .with_source(error)
}
