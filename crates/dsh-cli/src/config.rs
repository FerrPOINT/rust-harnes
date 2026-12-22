//! The validated TOML profile configuration.
//!
//! Replaces the TS `cordis.yml` plugin composition: the Rust core composes
//! statically, so one config file carries exactly the knobs the composed
//! runtime reads — the provider route, the retry policy, and the filesystem
//! locations. Unknown fields are rejected (`deny_unknown_fields`), and every
//! value is validated at load; a bad configuration fails before any session
//! or network work starts.
//!
//! Credentials never live in this file: the API key is read from the
//! `DEEPSEEK_API_KEY` environment variable (the provider itself also accepts
//! `DEEPSEEK_BASE_URL` as the endpoint fallback).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use dsh_compaction::{BasicCompactionConfig, resolve_config};
use dsh_llm::deepseek::{DeepSeekConfig, ImageBudgetConfig, ReasoningEffort, SessionLogConfig};
use dsh_llm::retry::{BackoffConfig, RetryPolicyConfig};
use dsh_mcp::ServerConfig;
use dsh_protocol::events::SandboxMode;
use dsh_remote::lsp::{LspConfig, LspTools};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dsh_remote::ssh::SshConfig;
use dsh_sdk_server::commands::SdkCommandScopes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dsh_sdk_server::ptc::PtcConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dsh_sdk_server::working_directory::SshProfile;
use dsh_sdk_server::working_directory::WorkspaceFiles;
use dsh_session::{DEFAULT_SESSIONS_DIR, SessionHandle, default_sessions_dir};
use dsh_shell::persistent::{PersistentShell, PersistentShellConfig};

use crate::error::CliError;

/// The config file a flagless invocation reads when it exists in the working
/// directory.
pub const DEFAULT_CONFIG_FILE: &str = "dsh-rs.toml";

/// The default model route (the first entry of the official catalog).
pub const DEFAULT_MODEL: &str = "deepseek-flash";

/// The top-level config schema (`dsh-rs.toml`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CliConfig {
    /// The DeepSeek provider route.
    pub provider: ProviderSection,
    /// Session persistence and working-directory locations.
    pub session: SessionSection,
    /// Settings for context compaction shared by the headless and SDK profiles.
    pub compaction: BasicCompactionConfig,
    /// Settings for the authenticated Fleet HTTP profile.
    pub fleet: Option<FleetSection>,
    /// Language servers enabled by an explicit trusted profile.
    pub lsp: Option<LspConfig>,
    /// Persistent Bash profile over the local terminal service.
    pub persistent_bash: Option<PersistentShellConfig>,
    /// Persistent PowerShell profile on Windows.
    pub persistent_pwsh: Option<PersistentShellConfig>,
    /// Trusted SSH environment for ordinary headless and SDK sessions.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub ssh: Option<SshConfig>,
    /// Program tool profile for a trusted SSH workspace.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub ptc: Option<PtcConfig>,
    /// Settings for explicit, feedback-authorized session log exports.
    pub telemetry: crate::telemetry::Settings,
    /// Definition ids keyed by effective command name and ordinary SDK session id.
    pub sdk_command_scopes: BTreeMap<String, BTreeMap<String, String>>,
    /// MCP servers explicitly supplied by the profile operator.
    pub mcp: Vec<ServerConfig>,
}

/// Fleet deployment identity and listener configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetSection {
    pub listen: std::net::SocketAddr,
    pub deployment_id: String,
    pub revision: String,
    pub token_file: PathBuf,
    /// Exact environment keys selected by the Fleet Workflow generation.
    pub workflow_env_keys: Option<Vec<String>>,
    /// Workspace policy and Git setup supplied by Fleet for Developer profiles.
    pub workspace_command: Option<dsh_sdk_server::server::fleet::WorkspaceCommandConfig>,
    /// SHA-256 of the Fleet research policy for a background deployment.
    pub research_policy_sha256: Option<String>,
    /// Callback authority provisioned by Fleet for this model route.
    pub hub_callback: Option<dsh_sdk_server::server::fleet::HubCallbackConfig>,
}

/// The `[provider]` section. The API key is not a field: it comes from the
/// `DEEPSEEK_API_KEY` environment variable only.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSection {
    /// Messages API root; falls back to `$DEEPSEEK_BASE_URL`, then the public
    /// API.
    pub base_url: Option<String>,
    /// Model id (default `deepseek-flash`).
    pub model: Option<String>,
    /// Default thinking effort (`off`/`low`/`high`/`max`).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Per-request output-token cap; a positive safe integer.
    pub max_tokens: Option<f64>,
    /// Bounds for DeepSeek Messages image requests.
    pub images: Option<ImageBudgetConfig>,
    /// Deadline for each upload or cached Files API lookup in milliseconds.
    pub files_api_timeout_ms: Option<f64>,
    /// Requested expiry of uploaded image variants in seconds.
    pub file_expires_after_seconds: Option<u32>,
    /// Refresh a file id this long before expiry in seconds.
    pub file_refresh_margin_seconds: Option<u32>,
    /// Batch size for reclaiming profile-owned files on a storage quota error.
    pub file_quota_cleanup_batch: Option<u16>,
    /// Provider-owned request retry policy.
    pub retry: Option<RetrySection>,
    /// Direct DeepSeek Messages journal upload settings.
    pub session_log: Option<SessionLogConfig>,
}

/// The `[provider.retry]` section: the retry policy the provider applies to
/// transient model-request failures.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySection {
    /// `normal` retries configured transient codes up to `max_retries`;
    /// `always` retries every failure until success or cancellation.
    pub mode: RetryMode,
    /// Maximum eligible retries after the first request (`normal` mode;
    /// default 5).
    pub max_retries: Option<f64>,
    /// Stable failure codes eligible for retry (`normal` mode; default the
    /// provider's transient set).
    pub retryable_codes: Option<Vec<String>>,
    /// Initial exponential-backoff delay in milliseconds (default 500).
    pub initial_delay_ms: Option<f64>,
    /// Maximum backoff delay in milliseconds (default 10000).
    pub max_delay_ms: Option<f64>,
    /// Symmetric jitter multiplier range around one (default 0.1).
    pub jitter_ratio: Option<f64>,
}

/// Retry policy mode (`RetryPolicyConfig.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryMode {
    /// Retry transient failures up to a finite count.
    Normal,
    /// Retry every failure until success or cancellation.
    Always,
}

/// The `[session]` section.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionSection {
    /// Working directory recorded in the session header and reported to the
    /// model (default: the process working directory).
    pub working_directory: Option<PathBuf>,
    /// Session store root (default: `$DSH_HOME/rust-sessions` or `~/.dsh-rs/sessions`).
    pub sessions_dir: Option<PathBuf>,
    /// File policy for fresh sessions (default: workspace-write).
    pub permission_mode: Option<SandboxMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectFleetModel {
    pub provider: String,
    pub base_url: String,
}

#[derive(Clone)]
pub enum ResolvedProvider {
    DeepSeek(Box<DeepSeekConfig>),
    FleetHub,
    FleetDirect(DirectFleetModel),
}

impl std::fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeepSeek(_) => f.write_str("DeepSeek"),
            Self::FleetHub => f.write_str("FleetHub"),
            Self::FleetDirect(model) => f.debug_tuple("FleetDirect").field(model).finish(),
        }
    }
}

/// MCP configuration loaded from an explicit profile outside the workspace.
#[derive(Debug, Clone)]
pub struct McpProfile {
    pub path: PathBuf,
    pub servers: Vec<ServerConfig>,
}

/// A fully validated configuration, ready for the profile runs.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// The one selected model transport.
    pub provider: ResolvedProvider,
    /// The selected model id.
    pub model: String,
    /// The configured thinking effort, when set.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The configured output-token cap, when set.
    pub max_tokens: Option<i64>,
    /// The working directory (absolute, existing).
    pub working_directory: PathBuf,
    /// The session store root (absolute).
    pub sessions_dir: PathBuf,
    /// The initial sandbox mode applied to new sessions.
    pub permission_mode: SandboxMode,
    /// Validated settings for context compaction.
    pub compaction: BasicCompactionConfig,
    /// Fleet configuration, needed only by that launcher profile.
    pub fleet: Option<FleetSection>,
    pub lsp: Option<Arc<LspTools>>,
    pub persistent_shell: Option<Arc<PersistentShell>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub ssh: Option<SshProfile>,
    /// PTC on the local Linux workspace.
    #[cfg(target_os = "linux")]
    pub local_ptc: Option<PtcConfig>,
    /// Canonical path of the explicit local PTC profile.
    #[cfg(target_os = "linux")]
    pub local_ptc_config_file: Option<PathBuf>,
    pub telemetry: Option<crate::telemetry::Exporter>,
    pub sdk_command_scopes: SdkCommandScopes,
    pub mcp: Option<McpProfile>,
}

impl ResolvedConfig {
    pub fn deepseek(&self) -> Result<&DeepSeekConfig, CliError> {
        match &self.provider {
            ResolvedProvider::DeepSeek(config) => Ok(config),
            _ => Err(CliError::usage(
                "the installed Fleet model is only available in the Fleet profile",
            )),
        }
    }
}

/// Open the directory recorded by a local session and prove that its
/// filesystem capability belongs to the configured project.
pub(crate) fn session_workspace(
    handle: &dyn SessionHandle,
    root: &Path,
) -> Result<WorkspaceFiles, CliError> {
    let id = handle.id();
    let recorded = handle
        .header()
        .cwd
        .as_deref()
        .map(Path::new)
        .filter(|cwd| cwd.is_absolute())
        .ok_or_else(|| {
            CliError::Runtime(format!(
                "session \"{id}\" recorded no absolute working directory"
            ))
        })?;
    let workspace =
        WorkspaceFiles::new(recorded).map_err(|error| CliError::Runtime(error.to_string()))?;
    if workspace.canonical_root() != root {
        return Err(CliError::Runtime(format!(
            "session \"{id}\" was recorded in {recorded:?}; this run uses {root:?}"
        )));
    }
    Ok(workspace)
}

impl RetrySection {
    /// The equivalent provider retry policy.
    fn to_policy(&self) -> RetryPolicyConfig {
        let backoff = (self.initial_delay_ms.is_some()
            || self.max_delay_ms.is_some()
            || self.jitter_ratio.is_some())
        .then_some(BackoffConfig {
            initial_delay_ms: self.initial_delay_ms,
            max_delay_ms: self.max_delay_ms,
            jitter_ratio: self.jitter_ratio,
        });
        match self.mode {
            RetryMode::Normal => RetryPolicyConfig::Normal {
                max_retries: self.max_retries,
                retryable_codes: self.retryable_codes.clone(),
                backoff,
            },
            RetryMode::Always => RetryPolicyConfig::Always { backoff },
        }
    }
}

/// Load and validate the configuration: the explicit `--config` path (a
/// missing explicit file is an error), else `./dsh-rs.toml` when it exists,
/// else the documented defaults.
pub fn load(path: Option<&Path>, fleet_profile: bool) -> Result<ResolvedConfig, CliError> {
    let default = Path::new(DEFAULT_CONFIG_FILE);
    let Some(source) = path.or_else(|| default.exists().then_some(default)) else {
        return resolve(&CliConfig::default(), "<defaults>", fleet_profile, None);
    };
    let config_io = |error| CliError::ConfigIo {
        path: source.to_path_buf(),
        source: error,
    };
    let canonical = source.canonicalize().map_err(config_io)?;
    let raw = std::fs::read_to_string(&canonical).map_err(config_io)?;
    let config: CliConfig = toml::from_str(&raw).map_err(|error| CliError::ConfigParse {
        path: source.to_path_buf(),
        source: error,
    })?;
    if path.is_none() && config.lsp.is_some() {
        return Err(CliError::config_invalid(
            DEFAULT_CONFIG_FILE,
            "language servers require an explicit configuration file outside the workspace",
        ));
    }
    let mut resolved = resolve(
        &config,
        &canonical.display().to_string(),
        fleet_profile,
        None,
    )?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if resolved.ssh.is_some()
        && (path.is_none() || canonical.starts_with(&resolved.working_directory))
    {
        return Err(CliError::config_invalid(
            source.display().to_string(),
            "SSH requires an explicit configuration file outside the local workspace",
        ));
    }
    if config
        .provider
        .session_log
        .is_some_and(|settings| settings.enabled == Some(true))
        && (path.is_none() || canonical.starts_with(&resolved.working_directory))
    {
        return Err(CliError::config_invalid(
            source.display().to_string(),
            "explicit session log upload requires a configuration file outside the workspace",
        ));
    }
    if resolved.telemetry.is_some()
        && config.telemetry != crate::telemetry::Settings::default()
        && canonical.starts_with(&resolved.working_directory)
    {
        return Err(CliError::config_invalid(
            source.display().to_string(),
            "telemetry configuration must be outside the workspace",
        ));
    }
    if !config.sdk_command_scopes.is_empty() {
        if path.is_none() || canonical.starts_with(&resolved.working_directory) {
            return Err(CliError::config_invalid(
                source.display().to_string(),
                "SDK command scopes require an explicit configuration file outside the workspace",
            ));
        }
        resolved.sdk_command_scopes =
            SdkCommandScopes::from_profile(canonical.clone(), config.sdk_command_scopes).map_err(
                |error| CliError::config_invalid(source.display().to_string(), error.to_string()),
            )?;
    }
    if !config.mcp.is_empty() {
        if path.is_none() || canonical.starts_with(&resolved.working_directory) {
            return Err(CliError::config_invalid(
                source.display().to_string(),
                "MCP requires an explicit configuration file outside the workspace",
            ));
        }
        resolved.mcp = Some(McpProfile {
            path: canonical.clone(),
            servers: config.mcp,
        });
    }
    #[cfg(target_os = "linux")]
    if resolved.local_ptc.is_some() {
        if path.is_none() || canonical.starts_with(&resolved.working_directory) {
            return Err(CliError::config_invalid(
                DEFAULT_CONFIG_FILE,
                "local PTC requires an explicit configuration file outside the workspace",
            ));
        }
        resolved.local_ptc_config_file = Some(canonical);
    }
    Ok(resolved)
}

/// Validate one parsed config into runtime-ready values.
pub(crate) fn resolve(
    config: &CliConfig,
    origin: &str,
    fleet_profile: bool,
    direct_model: Option<DirectFleetModel>,
) -> Result<ResolvedConfig, CliError> {
    let invalid = |message: String| CliError::config_invalid(origin.to_string(), message);
    let signed_fleet = fleet_profile
        && config
            .fleet
            .as_ref()
            .is_some_and(|fleet| fleet.hub_callback.is_some());
    if (signed_fleet || direct_model.is_some()) && config.provider.model.is_none() {
        return Err(invalid(
            "provider.model must select the installed Fleet model".to_owned(),
        ));
    }
    let model = config
        .provider
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    if model.trim().is_empty() {
        return Err(invalid(
            "provider.model must be a non-empty model id".to_string(),
        ));
    }
    let working_directory = match &config.session.working_directory {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|error| {
            invalid(format!(
                "session.working_directory is unset and the process working directory is \
                 unavailable: {error}"
            ))
        })?,
    };
    let working_directory = std::fs::canonicalize(&working_directory).map_err(|error| {
        invalid(format!(
            "session.working_directory {}: {error}",
            working_directory.display()
        ))
    })?;
    if !working_directory.is_dir() {
        return Err(invalid(format!(
            "session.working_directory {} is not a directory",
            working_directory.display()
        )));
    }
    let sessions_dir = match &config.session.sessions_dir {
        Some(dir) => {
            if dir.is_absolute() {
                dir.clone()
            } else {
                working_directory.join(dir)
            }
        }
        None => {
            let previous = working_directory.join(DEFAULT_SESSIONS_DIR);
            let root = default_sessions_dir().map_err(|error| invalid(error.to_string()))?;
            if previous != root
                && previous
                    .try_exists()
                    .map_err(|error| invalid(error.to_string()))?
            {
                return Err(invalid(format!(
                    "existing session directory {} needs relocation; move it outside the \
                     workspace and set session.sessions_dir to the new location",
                    previous.display()
                )));
            }
            root
        }
    };
    if (signed_fleet || direct_model.is_some())
        && config
            .provider
            .session_log
            .is_some_and(|settings| settings.enabled == Some(true))
    {
        return Err(invalid(
            "session log upload requires the DeepSeek Messages route".into(),
        ));
    }
    if (signed_fleet || direct_model.is_some()) && config.provider.images.is_some() {
        return Err(invalid(
            "provider.images requires the DeepSeek Messages route".into(),
        ));
    }
    let provider = if let Some(direct) = direct_model {
        ResolvedProvider::FleetDirect(direct)
    } else if signed_fleet {
        ResolvedProvider::FleetHub
    } else {
        let deepseek = DeepSeekConfig {
            base_url: config.provider.base_url.clone(),
            api_key: None,
            thinking: None,
            reasoning_effort: config.provider.reasoning_effort,
            max_tokens: config.provider.max_tokens,
            images: config.provider.images,
            files_api_timeout_ms: config.provider.files_api_timeout_ms,
            file_expires_after_seconds: config.provider.file_expires_after_seconds,
            file_refresh_margin_seconds: config.provider.file_refresh_margin_seconds,
            file_quota_cleanup_batch: config.provider.file_quota_cleanup_batch,
            default_context_window: None,
            models: None,
            stream_idle_timeout_ms: None,
            retry_policy: config.provider.retry.as_ref().map(RetrySection::to_policy),
            session_log: config.provider.session_log.unwrap_or_default(),
        };
        deepseek
            .resolve()
            .map_err(|error| invalid(error.message().to_string()))?;
        ResolvedProvider::DeepSeek(Box::new(deepseek))
    };
    resolve_config(&config.compaction).map_err(|error| invalid(error.to_string()))?;
    if config.lsp.is_some() {
        let source = Path::new(origin).canonicalize().map_err(|error| {
            invalid(format!(
                "cannot resolve the language-server configuration: {error}"
            ))
        })?;
        if source.starts_with(&working_directory) {
            return Err(invalid(
                "language-server configuration must be outside the workspace".to_owned(),
            ));
        }
    }
    let local_lsp = config.lsp.as_ref();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let local_lsp = local_lsp.filter(|_| config.ssh.is_none());
    let lsp = local_lsp
        .cloned()
        .map(LspTools::new)
        .transpose()
        .map_err(|error| invalid(error.to_string()))?
        .map(Arc::new);
    let max_tokens = config.provider.max_tokens.map(|max| max as i64);
    let local_bash = config.persistent_bash.as_ref();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let local_bash = local_bash.filter(|_| config.ssh.is_none());
    if local_bash.is_some() && config.persistent_pwsh.is_some() {
        return Err(invalid("select only one persistent shell".to_owned()));
    }
    if config.persistent_pwsh.is_some() && !cfg!(windows) {
        return Err(invalid("persistent PowerShell requires Windows".to_owned()));
    }
    let persistent_shell = local_bash
        .cloned()
        .map(PersistentShell::new)
        .or_else(|| {
            config
                .persistent_pwsh
                .clone()
                .map(PersistentShell::new_pwsh)
        })
        .transpose()
        .map_err(|error| invalid(error.to_string()))?
        .map(Arc::new);
    let telemetry = config
        .telemetry
        .resolve()
        .map_err(|error| invalid(error.to_string()))?;
    let permission_mode = config
        .session
        .permission_mode
        .unwrap_or(SandboxMode::WorkspaceWrite);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(ptc) = &config.ptc {
        ptc.validate().map_err(|error| invalid(error.into()))?;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (permission_mode, ssh) = if let Some(ssh) = &config.ssh {
        ssh.validate().map_err(|error| invalid(error.to_string()))?;
        if fleet_profile {
            return Err(invalid(
                "the SSH profile requires ordinary CLI/SDK tools".into(),
            ));
        }
        if config.lsp.is_some() && ssh.process_mode.is_none() {
            return Err(invalid(
                "SSH language servers require ssh.processMode".into(),
            ));
        }
        if config.ptc.is_some() && ssh.process_mode.is_none() {
            return Err(invalid("SSH PTC requires ssh.processMode".into()));
        }
        let bash = config.persistent_bash.clone();
        if let Some(settings) = &bash {
            if ssh.process_mode.is_none() {
                return Err(invalid(
                    "SSH persistent Bash requires ssh.processMode".into(),
                ));
            }
            PersistentShell::validate_ssh(settings).map_err(|error| invalid(error.to_string()))?;
        }
        let expected = ssh.process_mode.unwrap_or(SandboxMode::ReadOnly);
        if config
            .session
            .permission_mode
            .is_some_and(|mode| mode != expected)
        {
            return Err(invalid(
                "session.permission_mode must match the SSH process policy".into(),
            ));
        }
        (
            expected,
            Some(SshProfile {
                connection: ssh.clone(),
                bash,
                lsp: config.lsp.clone(),
                ptc: config.ptc.clone(),
            }),
        )
    } else {
        #[cfg(target_os = "macos")]
        if config.ptc.is_some() {
            return Err(invalid("local PTC requires Linux".into()));
        }
        (permission_mode, None)
    };
    #[cfg(target_os = "linux")]
    let local_ptc = if ssh.is_none() {
        config.ptc.clone()
    } else {
        None
    };
    Ok(ResolvedConfig {
        provider,
        model,
        reasoning_effort: config.provider.reasoning_effort,
        max_tokens,
        working_directory,
        sessions_dir,
        permission_mode,
        compaction: config.compaction.clone(),
        fleet: config.fleet.clone(),
        lsp,
        persistent_shell,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ssh,
        #[cfg(target_os = "linux")]
        local_ptc,
        #[cfg(target_os = "linux")]
        local_ptc_config_file: None,
        telemetry,
        sdk_command_scopes: SdkCommandScopes::default(),
        mcp: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_resolves_to_defaults() {
        let config: CliConfig = toml::from_str("").expect("empty config parses");
        let resolved = resolve(&config, "<test>", false, None).expect("defaults resolve");
        assert_eq!(resolved.model, DEFAULT_MODEL);
        assert!(resolved.working_directory.is_absolute());
        assert_eq!(resolved.sessions_dir, default_sessions_dir().unwrap());
        assert!(resolved.max_tokens.is_none());
    }

    #[test]
    fn unknown_top_level_field_is_rejected() {
        let error = toml::from_str::<CliConfig>("bogus = 1").expect_err("unknown field fails");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn unknown_provider_field_is_rejected() {
        let error = toml::from_str::<CliConfig>("[provider]\nmodel = \"m\"\napi_key = \"x\"\n")
            .expect_err("api_key is not a config field");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn full_config_resolves() {
        let raw = r#"
[provider]
base_url = "http://127.0.0.1:8787/anthropic"
model = "deepseek-v4-pro"
reasoning_effort = "low"
max_tokens = 4096

[provider.retry]
mode = "normal"
max_retries = 2
initial_delay_ms = 1
max_delay_ms = 5
jitter_ratio = 0

[session]
working_directory = "."
sessions_dir = "store"
"#;
        let config: CliConfig = toml::from_str(raw).expect("config parses");
        let resolved = resolve(&config, "<test>", false, None).expect("config resolves");
        assert_eq!(resolved.model, "deepseek-v4-pro");
        assert_eq!(resolved.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(resolved.max_tokens, Some(4096));
        assert_eq!(
            resolved.sessions_dir,
            resolved.working_directory.join("store")
        );
        let options = resolved
            .deepseek()
            .unwrap()
            .resolve()
            .expect("provider resolves");
        assert_eq!(options.base_url, "http://127.0.0.1:8787/anthropic");
    }

    #[test]
    fn invalid_base_url_fails_loud() {
        let config: CliConfig =
            toml::from_str("[provider]\nbase_url = \"not a url\"\n").expect("config parses");
        let error = resolve(&config, "<test>", false, None).expect_err("base_url validation fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn invalid_retry_fails_loud() {
        let config: CliConfig =
            toml::from_str("[provider.retry]\nmode = \"normal\"\nmax_retries = -1\n")
                .expect("config parses");
        let error = resolve(&config, "<test>", false, None).expect_err("retry validation fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn unknown_retry_field_is_rejected() {
        let error =
            toml::from_str::<CliConfig>("[provider.retry]\nmode = \"normal\"\nretries = 3\n")
                .expect_err("unknown retry field fails");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn missing_working_directory_fails_loud() {
        let config: CliConfig =
            toml::from_str("[session]\nworking_directory = \"/definitely/not/a/real/dir\"\n")
                .expect("config parses");
        let error = resolve(&config, "<test>", false, None).expect_err("missing directory fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }
}
