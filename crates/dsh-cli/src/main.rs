//! dsh-cli — headless/SDK launcher for the Rust harness core (`dsh-rs`).
//!
//! Exit codes: 0 on success (a completed headless turn, or a served SDK
//! session), 2 for usage errors (clap diagnostics and cross-field
//! rejections), 1 for configuration and runtime failures.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use dsh_config::{CredentialStore, Credentials};
use dsh_mcp::{McpManager, ProbeOptions, ServerConfig};
use dsh_tools::{CancelToken, ToolRegistry};
use tracing_subscriber::EnvFilter;

mod cli;
mod config;
mod error;
mod feedback;
mod fleet;
mod fleet_deployment;
mod headless;
mod sdk;
mod telemetry;

use cli::{Cli, Command, CredentialAction, McpAction, ResolvedInvocation};
use error::CliError;

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        use dsh_remote::ssh::helper::{LOCAL_HELPER_ARG, WorkspaceRoot, run_stdio};
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == LOCAL_HELPER_ARG) && args.next().is_none() {
            // SAFETY: this private entry runs before the async profile starts.
            return match unsafe { run_stdio(WorkspaceRoot::Inherited) } {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("workspace helper: {error}");
                    ExitCode::FAILURE
                }
            };
        }
    }
    run()
}

#[tokio::main]
async fn run() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    // clap owns --help/--version/grammar diagnostics: exit 0 for the former,
    // 2 for usage errors.
    let args = Cli::parse();
    if let Some(Command::Credential { action }) = &args.command {
        return match edit_credential(action) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report(&error),
        };
    }
    if let Some(Command::Mcp { action }) = &args.command {
        return match run_mcp(action).await {
            Ok(code) => code,
            Err(error) => report(&error),
        };
    }
    if let Some(Command::Feedback { session_id, config }) = &args.command {
        return match feedback::run(config.as_deref(), session_id).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report(&error),
        };
    }
    if let Some(Command::ImportSessions {
        from,
        to,
        attachments_from,
    }) = &args.command
    {
        return match dsh_session::import_jsonl_catalog(from, to, attachments_from.as_deref()) {
            Ok(receipt) => {
                let action = if receipt.already_imported {
                    "Verified"
                } else {
                    "Imported"
                };
                println!(
                    "{action} {} sessions and {} records",
                    receipt.sessions, receipt.records
                );
                if receipt.attachments > 0 {
                    println!("Verified {} attachment references", receipt.attachments);
                }
                for tail in receipt.recovered_tails {
                    eprintln!(
                        "Session {:?} has an incomplete Zstandard frame at byte {}. Retained {} complete trailing JSONL rows.",
                        tail.session_id.as_str(),
                        tail.frame_offset,
                        tail.recovered_rows,
                    );
                }
                ExitCode::SUCCESS
            }
            Err(error) => report(&error.into()),
        };
    }
    let config_path = args.config.clone();
    let descriptor = args.fleet_descriptor.clone();
    let invocation = match cli::resolve(args) {
        Ok(invocation) => invocation,
        Err(error) => return report(&error),
    };
    let fleet_profile = matches!(invocation, ResolvedInvocation::Fleet);
    let config = match &descriptor {
        Some(path) => fleet_deployment::load(path).map(|(config, prompt)| (config, Some(prompt))),
        None => config::load(config_path.as_deref(), fleet_profile).map(|config| (config, None)),
    };
    let (config, fleet_prompt) = match config {
        Ok(config) => config,
        Err(error) => return report(&error),
    };
    let credentials = if matches!(config.provider, config::ResolvedProvider::DeepSeek(_))
        || config.mcp.as_ref().is_some_and(|profile| {
            profile
                .servers
                .iter()
                .any(dsh_mcp::ServerConfig::uses_credentials)
        }) {
        match Credentials::load().await {
            Ok(credentials) => credentials,
            Err(error) => return report(&error.into()),
        }
    } else {
        Arc::new(Credentials::inherited())
    };
    if matches!(config.provider, config::ResolvedProvider::DeepSeek(_))
        && credentials.snapshot().resolve(error::API_KEY_ENV).is_none()
    {
        return report(&CliError::MissingCredential);
    }
    let registry = ToolRegistry::new();
    let mcp = if let Some(profile) = &config.mcp {
        let manager = Arc::new(McpManager::with_credentials(
            registry.clone(),
            None,
            Arc::clone(&credentials),
        ));
        if let Err(error) = manager.connect_all(profile.servers.clone()).await {
            return report(&error.into());
        }
        Some(manager)
    } else {
        None
    };
    let result: Result<ExitCode, CliError> = match &invocation {
        ResolvedInvocation::Headless(headless) => {
            match headless::run(&config, headless, registry, mcp.clone(), credentials).await {
                Ok(code) => Ok(ExitCode::from(code as u8)),
                Err(error) => Err(error),
            }
        }
        ResolvedInvocation::Sdk => sdk::run(&config, registry, mcp.clone(), credentials).await,
        ResolvedInvocation::Fleet => {
            fleet::run(&config, fleet_prompt, registry, mcp.clone(), credentials).await
        }
    };
    if let Some(mcp) = mcp {
        mcp.disconnect_all().await;
    }
    if matches!(invocation, ResolvedInvocation::Sdk) && result.is_ok() {
        // Tokio's blocking stdin reader may remain parked after SDK shutdown.
        std::process::exit(0);
    }
    match result {
        Ok(code) => code,
        Err(error) => report(&error),
    }
}

fn mcp_server(config_path: &Path, name: &str) -> Result<ServerConfig, CliError> {
    let profile = config::load(Some(config_path), false)?;
    let mut matches = profile
        .mcp
        .into_iter()
        .flat_map(|mcp| mcp.servers)
        .filter(|server| server.server_name() == name);
    let selected = matches.next().ok_or_else(|| {
        CliError::usage(format!("MCP server {name:?} is missing from this profile"))
    })?;
    if matches.next().is_some() {
        return Err(dsh_mcp::McpError::DuplicateServerName {
            name: name.to_owned(),
        }
        .into());
    }
    Ok(selected)
}

async fn run_mcp(action: &McpAction) -> Result<ExitCode, CliError> {
    match action {
        McpAction::Authorize { server, config } => {
            let selected = mcp_server(config, server)?;
            dsh_mcp::authorize(&selected, Credentials::load().await?, |url| {
                let mut output = std::io::stdout().lock();
                writeln!(output, "Open this URL in a browser on the same machine")?;
                writeln!(output, "{url}")?;
                output.flush()
            })
            .await?;
            println!("Saved authorization for {server}");
            Ok(ExitCode::SUCCESS)
        }
        McpAction::Probe {
            server,
            config,
            timeout_ms,
            max_pages,
            max_tool_names,
        } => {
            let server = mcp_server(config, server)?;
            let credentials = if server.uses_credentials() {
                Credentials::load().await?
            } else {
                Arc::new(Credentials::inherited())
            };
            let mut options = ProbeOptions::default();
            if let Some(timeout) = timeout_ms {
                options.timeout = Duration::from_millis(timeout.get());
            }
            if let Some(pages) = max_pages {
                options.max_pages = pages.get();
            }
            if let Some(names) = max_tool_names {
                options.max_tool_names = names.get();
            }
            let cancel = CancelToken::new();
            let pending = dsh_mcp::probe(&server, credentials, options, &cancel);
            tokio::pin!(pending);
            let result = tokio::select! {
                result = &mut pending => result?,
                interrupt = tokio::signal::ctrl_c() => {
                    interrupt.map_err(|error| CliError::Runtime(error.to_string()))?;
                    cancel.cancel();
                    pending.await?
                }
            };
            let mut output = std::io::stdout().lock();
            serde_json::to_writer(&mut output, &result)
                .map_err(|error| CliError::Runtime(error.to_string()))?;
            writeln!(output).map_err(|error| CliError::Runtime(error.to_string()))?;
            Ok(
                if result.ok && result.close_confirmed && result.cleanup_error.is_none() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                },
            )
        }
    }
}

fn edit_credential(action: &CredentialAction) -> Result<(), CliError> {
    let store = CredentialStore::for_profile()?;
    match action {
        CredentialAction::Set { name } => {
            let stdin = std::io::stdin();
            if stdin.is_terminal() {
                return Err(CliError::usage(
                    "provide the credential through redirected standard input",
                ));
            }
            store.set_reference_from_input(name, stdin.lock())?;
        }
        CredentialAction::Unset { name } => store.unset_reference(name)?,
    }
    Ok(())
}

fn report(error: &CliError) -> ExitCode {
    eprintln!("{error}");
    ExitCode::from(error.exit_code())
}
