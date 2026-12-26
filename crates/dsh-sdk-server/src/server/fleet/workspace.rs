//! Invoke the verified workspace policy supplied by Fleet for this generation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::StatusCode;
use dsh_protocol::fleet::FleetWorkspaceCommand;
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{SdkError, digest};
use crate::fleet_process::{capture, read_policy, verify_program};

pub(super) const WORKSPACE_ROUTE: &str = "/internal/v1/fleet/workspace-command";
pub(super) const WORKSPACE_REQUEST_LIMIT: usize = 16_384;
const ROOT: &str = "/workspace";
const POLICY: &str = "/etc/dsh/workspace-command.py";
const PYTHON: &str = "/usr/bin/python3";
const REQUIRED_PROGRAMS: &[&str] = &[
    PYTHON,
    "/usr/bin/git",
    "/usr/bin/flock",
    "/usr/bin/timeout",
    "/usr/local/bin/cicd-cli",
    "/opt/pdlc-workspace/bin/pdlc-dev-workspace-operator",
];

/// Hash and Git setup published by the owner of the Fleet generation.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCommandConfig {
    pub sha256: String,
    pub git_environment: BTreeMap<String, String>,
}

pub(crate) struct WorkspaceCommand {
    sha256: String,
    policy_path: PathBuf,
    policy: String,
    git_environment: BTreeMap<String, String>,
    credentials: Vec<String>,
}

impl WorkspaceCommand {
    #[cfg(all(test, unix))]
    pub(crate) fn for_read_only_tests() -> Self {
        Self {
            sha256: String::new(),
            policy_path: PathBuf::new(),
            policy: String::new(),
            git_environment: BTreeMap::new(),
            credentials: Vec::new(),
        }
    }

    pub(super) async fn load(
        config: WorkspaceCommandConfig,
        environment: &BTreeMap<String, String>,
        cwd: &Path,
    ) -> Result<Self, SdkError> {
        if cwd != Path::new(ROOT)
            || !digest(&config.sha256)
            || ["CICD_API_URL", "CICD_API_TOKEN", "CICD_GIT_ORIGIN"]
                .iter()
                .any(|key| !environment.contains_key(*key))
            || !valid_git_environment(&config.git_environment)
        {
            return Err(SdkError::validation(
                "Invalid Fleet workspace configuration",
            ));
        }
        let policy_path = PathBuf::from(POLICY);
        let policy = read_policy(&policy_path, &config.sha256).await?;
        for program in REQUIRED_PROGRAMS {
            verify_program(Path::new(program))?;
        }
        let mut credentials: Vec<_> = environment
            .iter()
            .filter(|(key, value)| {
                (key.ends_with("_TOKEN") || key.ends_with("_KEY")) && !value.is_empty()
            })
            .map(|(_, value)| value.clone())
            .collect();
        credentials.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        Ok(Self {
            sha256: config.sha256,
            policy_path,
            policy,
            git_environment: config.git_environment,
            credentials,
        })
    }

    pub(super) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn git_environment(&self) -> &BTreeMap<String, String> {
        &self.git_environment
    }

    pub(crate) async fn verify_policy(&self) -> Result<(), SdkError> {
        read_policy(&self.policy_path, &self.sha256).await.map(drop)
    }

    pub(super) async fn execute(
        &self,
        request: FleetWorkspaceCommand,
        environment: &BTreeMap<String, String>,
        shutdown: CancellationToken,
    ) -> Result<String, StatusCode> {
        if shutdown.is_cancelled() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        self.verify_policy()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let input = serde_json::to_string(&request).map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut command = Command::new(PYTHON);
        command
            .args(["-B", "-c", &self.policy, "execute"])
            .current_dir(ROOT)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("FLEET_WORKSPACE_COMMANDS_ENABLED", "1")
            .envs(environment.iter().filter(|(key, _)| {
                key.starts_with("CICD_") || key.as_str() == "PDLC_CLI_TRUSTED_HTTP_ORIGINS"
            }))
            .envs(&self.git_environment);
        let result = capture(
            command,
            Some(input),
            Duration::from_secs(100),
            2 * 1024 * 1024,
            shutdown.cancelled(),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if !result.status.success() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let stdout = parse_result(&result.stdout)?;
        Ok(self
            .credentials
            .iter()
            .fold(stdout, |text, value| text.replace(value, "[credential]")))
    }
}

fn valid_git_environment(environment: &BTreeMap<String, String>) -> bool {
    environment.len() == 12
        && environment
            .get("GIT_CONFIG_COUNT")
            .is_some_and(|value| value == "5")
        && environment
            .get("GIT_TERMINAL_PROMPT")
            .is_some_and(|value| value == "0")
        && (0..5).all(|index| {
            environment
                .get(&format!("GIT_CONFIG_KEY_{index}"))
                .is_some_and(|value| !value.is_empty() && !value.contains('\0'))
                && environment
                    .get(&format!("GIT_CONFIG_VALUE_{index}"))
                    .is_some_and(|value| !value.contains('\0'))
        })
}

#[derive(Deserialize)]
struct PolicyReply {
    status: u16,
    stdout: Option<String>,
}

fn parse_result(body: &[u8]) -> Result<String, StatusCode> {
    let body: PolicyReply =
        serde_json::from_slice(body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match body.status {
        200 => body.stdout.ok_or(StatusCode::SERVICE_UNAVAILABLE),
        400 | 403 | 409 | 413 | 422 | 503 => {
            Err(StatusCode::from_u16(body.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE))
        }
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn policy_refuses_bytes_changed_after_the_generation_is_published() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace-command.py");
        let original = b"print('fixture')\n";
        let digest = format!("{:x}", Sha256::digest(original));
        tokio::fs::write(&path, original).await.unwrap();
        assert_eq!(
            read_policy(&path, &digest).await.unwrap().as_bytes(),
            original
        );
        tokio::fs::write(&path, b"print('changed')\n")
            .await
            .unwrap();
        assert!(read_policy(&path, &digest).await.is_err());
    }

    #[test]
    fn policy_reply_preserves_refusals_and_requires_stdout_for_success() {
        assert_eq!(
            parse_result(br#"{"status":200,"stdout":"directory"}"#).unwrap(),
            "directory"
        );
        assert_eq!(
            parse_result(br#"{"status":409}"#),
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(
            parse_result(br#"{"status":422}"#),
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        );
        assert_eq!(
            parse_result(br#"{"status":200}"#),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            parse_result(br#"{"status":201,"stdout":"unverified"}"#),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
    }
}
