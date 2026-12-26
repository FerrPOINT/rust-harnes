//! `dsh-sdk-server` binary: JSON-RPC over stdio (default) or WebSocket
//! (`--listen`), backed by the live DeepSeek provider or a deterministic
//! replay script (`--replay`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use dsh_config::Credentials;
use dsh_llm::deepseek::{DeepSeekConfig, DeepSeekProvider};
use dsh_protocol::events::SandboxMode;
use dsh_sdk_server::composition::SdkComposition;
use dsh_sdk_server::replay;
use dsh_sdk_server::server::SdkServer;
use dsh_sdk_server::websocket;
use dsh_session::{JsonlStore, SessionError, default_sessions_dir};
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// DeepSeek Harness SDK JSON-RPC server.
#[derive(Parser)]
#[command(name = "dsh-sdk-server", version, about)]
struct Cli {
    /// Session store root (default: $DSH_HOME/rust-sessions or ~/.dsh-rs/sessions).
    #[arg(long)]
    sessions: Option<PathBuf>,
    /// File policy for fresh sessions: read-only, workspace-write, or danger-full-access.
    #[arg(long, default_value = "workspace-write", value_parser = parse_permission_mode)]
    permission_mode: SandboxMode,
    /// Serve one WebSocket client on this address instead of stdio.
    #[arg(long)]
    listen: Option<String>,
    /// Deterministic replay script (`{"streams": [[record, ...], ...]}`)
    /// replacing the live provider.
    #[arg(long)]
    replay: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let sessions = match sessions_root(cli.sessions) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let composition =
        SdkComposition::new(JsonlStore::new(sessions)).with_sandbox_mode(cli.permission_mode);
    let composition = match &cli.replay {
        Some(script) => match replay::load_replay_script(script) {
            Ok(provider) => composition.with_provider(Arc::new(provider)),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        },
        None => {
            let credentials = match Credentials::load().await {
                Ok(credentials) => credentials,
                Err(error) => {
                    eprintln!("deepseek provider: {error}");
                    return ExitCode::FAILURE;
                }
            };
            match DeepSeekProvider::new(DeepSeekConfig::default()) {
                Ok(provider) => {
                    let provider = provider
                        .with_credential_store(credentials)
                        .with_attachments(composition.attachments.clone());
                    composition.with_provider(Arc::new(provider))
                }
                Err(error) => {
                    eprintln!("deepseek provider: {error}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    let server = SdkServer::new(composition);
    match &cli.listen {
        Some(address) => {
            let listener = match TcpListener::bind(address).await {
                Ok(listener) => listener,
                Err(error) => {
                    eprintln!("websocket listen on {address}: {error}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(error) = websocket::serve_websocket(&server, listener).await {
                eprintln!("websocket: {error}");
                return ExitCode::FAILURE;
            }
        }
        None => {
            let stdin = tokio::io::stdin();
            let stdout = tokio::io::stdout();
            server.serve_stdio(BufReader::new(stdin), stdout).await;
            // tokio reads stdin on a blocking thread that stays parked while
            // the client holds stdin open, and the runtime waits for blocking
            // threads on drop — the process would never exit. Leave
            // explicitly instead, as the TS server does (process.exit(0)
            // after shutdown); the shutdown response was already flushed by
            // the drained writer.
            std::process::exit(0);
        }
    }
    ExitCode::SUCCESS
}

fn parse_permission_mode(value: &str) -> Result<SandboxMode, serde_json::Error> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
}

fn sessions_root(configured: Option<PathBuf>) -> Result<PathBuf, SessionError> {
    if let Some(path) = configured {
        return Ok(path);
    }
    let previous = PathBuf::from(".dsh-sdk/sessions");
    if previous.try_exists()? {
        return Err(SessionError::InvalidInput(format!(
            "existing session directory {} needs relocation; move it outside the workspace \
             and pass its location through --sessions",
            previous.display()
        )));
    }
    default_sessions_dir()
}
