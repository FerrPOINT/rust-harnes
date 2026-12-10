//! dsh-cli — headless/SDK launcher for the Rust harness core (`dsh-rs`).
//!
//! Exit codes: 0 on success (a completed headless turn, or a served SDK
//! session), 2 for usage errors (clap diagnostics and cross-field
//! rejections), 1 for configuration and runtime failures.

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

mod cli;
mod config;
mod error;
mod headless;
mod sdk;

use cli::{Cli, ResolvedInvocation};
use error::CliError;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    // clap owns --help/--version/grammar diagnostics: exit 0 for the former,
    // 2 for usage errors.
    let args = Cli::parse();
    let config_path = args.config.clone();
    let invocation = match cli::resolve(args) {
        Ok(invocation) => invocation,
        Err(error) => return report(&error),
    };
    let config = match config::load(config_path.as_deref()) {
        Ok(config) => config,
        Err(error) => return report(&error),
    };
    if let Err(error) = config::require_api_key() {
        return report(&error);
    }
    let result: Result<ExitCode, CliError> = match &invocation {
        ResolvedInvocation::Headless(headless) => match headless::run(&config, headless).await {
            Ok(code) => Ok(ExitCode::from(code as u8)),
            Err(error) => Err(error),
        },
        ResolvedInvocation::Sdk => sdk::run(&config).await,
    };
    match result {
        Ok(code) => code,
        Err(error) => report(&error),
    }
}

fn report(error: &CliError) -> ExitCode {
    eprintln!("{error}");
    ExitCode::from(error.exit_code())
}
