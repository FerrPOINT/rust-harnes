//! The sdk profile: serve the SDK JSON-RPC protocol on stdio through
//! `dsh-sdk-server`'s public API — the same composition the standalone
//! `dsh-sdk-server` binary serves, configured by the CLI's validated config.

use std::process::ExitCode;
use std::sync::Arc;

use dsh_llm::deepseek::DeepSeekProvider;
use dsh_sdk_server::composition::SdkComposition;
use dsh_sdk_server::server::SdkServer;
use dsh_session::JsonlStore;
use tokio::io::BufReader;

use crate::config::ResolvedConfig;
use crate::error::CliError;

/// Serve until the input ends or a `shutdown` request closes the transport.
/// Never returns: like the `dsh-sdk-server` binary, the process exits
/// explicitly after `serve_stdio` drains, because tokio's blocking stdin
/// thread would otherwise hold the runtime open while the client keeps stdin
/// parked.
pub async fn run(config: &ResolvedConfig) -> Result<ExitCode, CliError> {
    let provider = DeepSeekProvider::new(config.deepseek.clone())?;
    let composition = SdkComposition::new(JsonlStore::new(&config.sessions_dir))
        .with_provider(Arc::new(provider));
    let server = SdkServer::new(composition);
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    server.serve_stdio(BufReader::new(stdin), stdout).await;
    std::process::exit(0);
}
