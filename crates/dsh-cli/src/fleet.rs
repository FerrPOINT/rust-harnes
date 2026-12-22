//! Start the Fleet ingress profile with the same native composition as SDK.

use std::process::ExitCode;
use std::sync::Arc;

use dsh_llm::chat_completions::{API_KEY_ENV as DIRECT_KEY_ENV, ChatCompletionsProvider};
use dsh_llm::deepseek::{DEFAULT_PROVIDER_ID, DeepSeekProvider};
use dsh_sdk_server::composition::SdkComposition;
use dsh_sdk_server::server::fleet::{
    FLEET_HUB_PROVIDER, FleetOptions, FleetPromptConfig, FleetServer,
};
use dsh_session::JsonlStore;
use dsh_tools::ToolRegistry;
use serde_json::{Map, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{ResolvedConfig, ResolvedProvider},
    error::CliError,
};

pub async fn run(
    config: &ResolvedConfig,
    prompt: Option<FleetPromptConfig>,
    registry: ToolRegistry,
    mcp: Option<Arc<dsh_mcp::McpManager>>,
    credentials: Arc<dsh_config::Credentials>,
) -> Result<ExitCode, CliError> {
    let profile = config.fleet.as_ref().ok_or_else(|| {
        CliError::usage("the Fleet profile requires [fleet] in the configuration file")
    })?;
    let token = tokio::fs::read_to_string(&profile.token_file)
        .await
        .map_err(|error| {
            CliError::Runtime(format!("Fleet token file could not be read: {error}"))
        })?;
    let store = JsonlStore::for_workspace(&config.sessions_dir, &config.working_directory)?;
    let composition = SdkComposition::new(store)
        .with_mcp_profile(
            registry,
            mcp,
            config.mcp.as_ref().map(|profile| profile.path.clone()),
        )
        .with_sandbox_mode(config.permission_mode)
        .with_compaction(config.compaction.clone())
        .with_lsp(config.lsp.clone())
        .with_persistent_shell(config.persistent_shell.clone());
    #[cfg(target_os = "linux")]
    let composition = composition.with_local_ptc(
        config.local_ptc.clone(),
        config.local_ptc_config_file.clone(),
    );
    let (composition, route) = match &config.provider {
        ResolvedProvider::FleetHub => {
            if config.max_tokens.is_some() {
                return Err(CliError::usage(
                    "the installed Fleet AI Hub profile supplies the output token budget",
                ));
            }
            (composition, FLEET_HUB_PROVIDER)
        }
        ResolvedProvider::FleetDirect(direct) => {
            let key = std::env::var(DIRECT_KEY_ENV).unwrap_or_default();
            let provider = ChatCompletionsProvider::new(
                &direct.provider,
                &config.model,
                &direct.base_url,
                &key,
            )?;
            (
                composition.with_provider(Arc::new(provider)),
                direct.provider.as_str(),
            )
        }
        ResolvedProvider::DeepSeek(deepseek) => {
            let provider = DeepSeekProvider::new((**deepseek).clone())?
                .with_credential_store(credentials)
                .with_attachments(composition.attachments.clone());
            (
                composition.with_provider(Arc::new(provider)),
                DEFAULT_PROVIDER_ID,
            )
        }
    };
    let mut initialize = Map::from_iter([
        ("cwd".to_owned(), json!(config.working_directory)),
        ("provider".to_owned(), json!(route)),
        ("model".to_owned(), json!(config.model)),
    ]);
    if let Some(effort) = config.reasoning_effort {
        initialize.insert("reasoningEffort".to_owned(), json!(effort.as_str()));
    }
    if let Some(max_tokens) = config.max_tokens {
        initialize.insert("maxTokens".to_owned(), json!(max_tokens));
    }
    let fleet = FleetServer::new(
        composition,
        profile.deployment_id.clone(),
        profile.revision.clone(),
        token.trim(),
        initialize,
        FleetOptions {
            workflow_env_keys: profile.workflow_env_keys.clone(),
            workspace_command: profile.workspace_command.clone(),
            research_policy_sha256: profile.research_policy_sha256.clone(),
            hub_callback: profile.hub_callback.clone(),
            prompt,
        },
    )
    .await
    .map_err(|error| CliError::Runtime(error.to_string()))?;
    let listener = TcpListener::bind(profile.listen).await.map_err(|error| {
        CliError::Runtime(format!(
            "Fleet could not listen on {}: {error}",
            profile.listen
        ))
    })?;
    let address = listener
        .local_addr()
        .map_err(|error| CliError::Runtime(error.to_string()))?;
    tracing::info!(%address, deployment = fleet.deployment_id(), "Fleet HTTP ready");
    let shutdown = CancellationToken::new();
    let signal = shutdown.clone();
    let signals = tokio::spawn(async move {
        wait_for_shutdown().await;
        signal.cancel();
    });
    let result = fleet.serve(listener, shutdown).await;
    signals.abort();
    result.map_err(|error| CliError::Runtime(error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
