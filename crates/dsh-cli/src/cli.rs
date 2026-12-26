//! Command-line surface of `dsh-rs` (clap derive): the launcher flags plus
//! the headless profile's task positional.
//!
//! Unlike the TS launcher (`apps/cli/src/args.ts`), the argument grammar is
//! fixed and statically checked: the two profiles are a closed enum, there is
//! no plugin command (no Cordis plugin loader exists in the Rust core), and
//! clap owns `--help`/`--version`/usage diagnostics (exit code 2).

use std::io::IsTerminal;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use dsh_protocol::ids::{FLEET_RUN_PREFIX, SessionId};

use crate::error::CliError;

/// The launchable profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    /// Answer one task and exit.
    Headless,
    /// Serve the SDK JSON-RPC protocol on stdio.
    Sdk,
    /// Serve the authenticated Fleet HTTP and SSE protocol.
    Fleet,
}

/// dsh-rs: the DeepSeek Harness Rust core — one-shot headless runs and the
/// SDK JSON-RPC server.
#[derive(Debug, Parser)]
#[command(name = "dsh-rs", version, about, long_about = None,
    args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    /// Profile to launch.
    #[arg(long, value_enum, required = true)]
    pub profile: Option<Profile>,
    /// Validated TOML config file. Without an explicit path, discover
    /// ./dsh-rs.toml or use the documented defaults.
    #[arg(long, env = "DSH_CONFIG_FILE")]
    pub config: Option<PathBuf>,
    /// Fleet Control's mounted deployment descriptor.
    #[arg(long, conflicts_with = "config")]
    pub fleet_descriptor: Option<PathBuf>,
    /// (headless) Write the newline-delimited run event stream to stdout
    /// instead of the final answer text.
    #[arg(long)]
    pub json: bool,
    /// (headless) Adopt an existing session without changing its identity.
    #[arg(long)]
    pub session_id: Option<String>,
    /// (headless) Include an operator-selected file verbatim. Repeat for more files.
    #[arg(long, value_name = "PATH")]
    pub attach_file: Vec<PathBuf>,
    /// (headless) The task text; multiple words are joined by spaces, and `-`
    /// reads the task from stdin.
    pub task: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Set or remove an operator credential in the harness home.
    Credential {
        #[command(subcommand)]
        action: CredentialAction,
    },
    /// Check or authorize an operator-configured MCP server.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Convert an offline DSH session store to a separate Rust session store.
    ImportSessions {
        /// Existing session catalog directory.
        #[arg(long)]
        from: PathBuf,
        /// Destination of the verified JSONL catalog.
        #[arg(long)]
        to: PathBuf,
        /// Copy referenced objects from this source attachments/v1 directory.
        #[arg(long)]
        attachments_from: Option<PathBuf>,
    },
    /// Record text feedback from stdin and send its prefix if OTLP is configured.
    Feedback {
        #[arg(long)]
        session_id: String,
        #[arg(long, env = "DSH_CONFIG_FILE")]
        config: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CredentialAction {
    /// Read the exact credential value from standard input.
    Set { name: String },
    /// Remove a reference from the credential store.
    Unset { name: String },
}

#[derive(Debug, Subcommand)]
pub enum McpAction {
    /// Connect, list tools, and close one configured server.
    Probe {
        /// Name of the MCP server in the profile.
        server: String,
        /// Trusted TOML configuration outside the workspace.
        #[arg(long, env = "DSH_CONFIG_FILE")]
        config: PathBuf,
        /// Whole connection and listing budget in milliseconds (default 10000).
        #[arg(long)]
        timeout_ms: Option<NonZeroU64>,
        /// Maximum number of tool-list pages (default 16).
        #[arg(long)]
        max_pages: Option<NonZeroUsize>,
        /// Maximum number of returned tool names (default 512).
        #[arg(long)]
        max_tool_names: Option<NonZeroUsize>,
    },
    /// Authorize one Streamable HTTP server through a loopback callback.
    Authorize {
        /// Name of the MCP server in the profile.
        server: String,
        /// Trusted TOML configuration outside the workspace.
        #[arg(long, env = "DSH_CONFIG_FILE")]
        config: PathBuf,
    },
}

/// The validated headless invocation.
pub struct HeadlessInvocation {
    /// The task text (never blank).
    pub task: String,
    /// Whether stdout carries the JSON event stream.
    pub json: bool,
    /// Existing durable identity to resume, when explicitly requested.
    pub session_id: Option<SessionId>,
    /// Operator-selected file attachments in their supplied order.
    pub attach_file: Vec<PathBuf>,
}

/// Resolve the parsed invocation into per-profile arguments, rejecting
/// combinations the selected profile does not accept (exit code 2).
pub fn resolve(cli: Cli) -> Result<ResolvedInvocation, CliError> {
    if cli.fleet_descriptor.is_some() && cli.profile != Some(Profile::Fleet) {
        return Err(CliError::usage(
            "--fleet-descriptor belongs to the Fleet profile",
        ));
    }
    match cli
        .profile
        .ok_or_else(|| CliError::usage("--profile is required"))?
    {
        Profile::Sdk => {
            if cli.json {
                return Err(CliError::usage(
                    "--json belongs to the headless profile; the sdk profile speaks JSON-RPC on stdio",
                ));
            }
            if cli.session_id.is_some() {
                return Err(CliError::usage(
                    "--session-id belongs to the headless profile; use session/resume in SDK",
                ));
            }
            if !cli.attach_file.is_empty() {
                return Err(CliError::usage(
                    "--attach-file belongs to the headless profile",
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
        Profile::Fleet => {
            if cli.json
                || cli.session_id.is_some()
                || !cli.attach_file.is_empty()
                || !cli.task.is_empty()
            {
                return Err(CliError::usage("the Fleet profile receives runs over HTTP"));
            }
            Ok(ResolvedInvocation::Fleet)
        }
        Profile::Headless => {
            if let Some(id) = &cli.session_id {
                if id.trim().is_empty() {
                    return Err(CliError::usage("--session-id must not be blank"));
                }
                if id.starts_with(FLEET_RUN_PREFIX) {
                    return Err(CliError::usage(
                        "Fleet run sessions require the Fleet run API",
                    ));
                }
            }
            let task = resolve_task(&cli.task)?;
            Ok(ResolvedInvocation::Headless(HeadlessInvocation {
                task,
                json: cli.json,
                session_id: cli.session_id.map(SessionId::new),
                attach_file: cli.attach_file,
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
    /// Authenticated Fleet HTTP and SSE.
    Fleet,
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
