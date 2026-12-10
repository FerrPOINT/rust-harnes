//! Command-line surface of `dsh-rs` (clap derive): the launcher flags plus
//! the headless profile's task positional.
//!
//! Unlike the TS launcher (`apps/cli/src/args.ts`), the argument grammar is
//! fixed and statically checked: the two profiles are a closed enum, there is
//! no plugin command (no Cordis plugin loader exists in the Rust core), and
//! clap owns `--help`/`--version`/usage diagnostics (exit code 2).

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};

use crate::error::CliError;

/// The launchable profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    /// Answer one task and exit.
    Headless,
    /// Serve the SDK JSON-RPC protocol on stdio.
    Sdk,
}

/// dsh-rs: the DeepSeek Harness Rust core — one-shot headless runs and the
/// SDK JSON-RPC server.
#[derive(Debug, Parser)]
#[command(name = "dsh-rs", version, about, long_about = None)]
pub struct Cli {
    /// Profile to launch.
    #[arg(long, value_enum)]
    pub profile: Profile,
    /// Validated TOML config file; without this flag, ./dsh-rs.toml is read
    /// when it exists, and the documented defaults otherwise.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// (headless) Write the newline-delimited run event stream to stdout
    /// instead of the final answer text.
    #[arg(long)]
    pub json: bool,
    /// (headless) The task text; multiple words are joined by spaces, and `-`
    /// reads the task from stdin.
    pub task: Vec<String>,
}

/// The validated headless invocation.
pub struct HeadlessInvocation {
    /// The task text (never blank).
    pub task: String,
    /// Whether stdout carries the JSON event stream.
    pub json: bool,
}

/// Resolve the parsed invocation into per-profile arguments, rejecting
/// combinations the selected profile does not accept (exit code 2).
pub fn resolve(cli: Cli) -> Result<ResolvedInvocation, CliError> {
    match cli.profile {
        Profile::Sdk => {
            if cli.json {
                return Err(CliError::usage(
                    "--json belongs to the headless profile; the sdk profile speaks JSON-RPC on stdio",
                ));
            }
            if !cli.task.is_empty() {
                return Err(CliError::usage(format!(
                    "--profile sdk takes no task arguments, got {}",
                    cli.task
                        .iter()
                        .map(|arg| format!("{arg:?}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )));
            }
            Ok(ResolvedInvocation::Sdk)
        }
        Profile::Headless => {
            let task = resolve_task(&cli.task)?;
            Ok(ResolvedInvocation::Headless(HeadlessInvocation {
                task,
                json: cli.json,
            }))
        }
    }
}

/// The profile-specific invocation.
pub enum ResolvedInvocation {
    /// One-shot headless run.
    Headless(HeadlessInvocation),
    /// SDK JSON-RPC server on stdio.
    Sdk,
}

/// Join the task positional (`dsh --profile headless` argument semantics):
/// multiple words join with spaces, `-` reads stdin, and a blank task is a
/// usage error when stdin is a terminal, a runtime refusal otherwise.
fn resolve_task(args: &[String]) -> Result<String, CliError> {
    const TASK_HINT: &str =
        "a task is required, for example: dsh-rs --profile headless \"run the tests\"";
    if args.len() > 1 && args.iter().any(|arg| arg == "-") {
        return Err(CliError::usage("`-` must be the only task argument"));
    }
    let reads_stdin = args.is_empty() || args[0] == "-";
    if !reads_stdin {
        let joined = args.join(" ");
        if joined.trim().is_empty() {
            return Err(CliError::usage(TASK_HINT));
        }
        return Ok(joined);
    }
    if args.is_empty() && std::io::stdin().is_terminal() {
        return Err(CliError::usage(TASK_HINT));
    }
    let task = std::io::read_to_string(std::io::stdin()).map_err(|error| {
        CliError::Runtime(format!("reading the task from stdin failed: {error}"))
    })?;
    if task.trim().is_empty() {
        return Err(CliError::Runtime(TASK_HINT.to_string()));
    }
    Ok(task)
}
