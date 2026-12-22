//! The sdk profile: serve the SDK JSON-RPC protocol on stdio through
//! `dsh-sdk-server`'s public API — the same composition the standalone
//! `dsh-sdk-server` binary serves, configured by the CLI's validated config.

use std::process::ExitCode;
use std::sync::Arc;

use dsh_llm::deepseek::DeepSeekProvider;
use dsh_sdk_server::composition::SdkComposition;
use dsh_sdk_server::server::SdkServer;
use dsh_session::JsonlStore;
use dsh_tools::ToolRegistry;
use tokio::io::BufReader;

use crate::config::ResolvedConfig;
use crate::error::CliError;

/// Serve until the input ends or a `shutdown` request closes the transport.
pub async fn run(
    config: &ResolvedConfig,
    registry: ToolRegistry,
    mcp: Option<Arc<dsh_mcp::McpManager>>,
    credentials: Arc<dsh_config::Credentials>,
) -> Result<ExitCode, CliError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if config.ssh.is_some() {
        let local = JsonlStore::for_workspace(&config.sessions_dir, &config.working_directory)?;
        let attachments = dsh_attachment::AttachmentStore::under_catalog(local.root());
        JsonlStore::for_workspace(attachments.root(), &config.working_directory)?;
    }
    let composition = SdkComposition::new(JsonlStore::new(&config.sessions_dir))
        .with_mcp_profile(
            registry,
            mcp,
            config.mcp.as_ref().map(|profile| profile.path.clone()),
        )
        .with_sandbox_mode(config.permission_mode)
        .with_command_scopes(config.sdk_command_scopes.clone())
        .with_compaction(config.compaction.clone())
        .with_lsp(config.lsp.clone())
        .with_persistent_shell(config.persistent_shell.clone());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let composition = composition.with_ssh(config.ssh.clone());
    #[cfg(target_os = "linux")]
    let composition = composition.with_local_ptc(
        config.local_ptc.clone(),
        config.local_ptc_config_file.clone(),
    );
    let provider = DeepSeekProvider::new(config.deepseek()?.clone())?
        .with_credential_store(credentials)
        .with_attachments(composition.attachments.clone());
    let composition = composition.with_provider(Arc::new(provider));
    let server = SdkServer::new(composition);
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    server.serve_stdio(BufReader::new(stdin), stdout).await;
    Ok(ExitCode::SUCCESS)
}
