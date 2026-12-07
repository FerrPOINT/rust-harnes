//! dsh-cli — headless/SDK launcher for the Rust harness core.

use clap::Parser;

#[derive(Parser)]
#[command(name = "dsh-rs", about = "DeepSeek Harness Rust core")]
struct Cli {
    /// Profile to launch (headless, sdk)
    #[arg(long, default_value = "headless")]
    profile: String,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    anyhow::bail!("profile {:?} is not implemented yet", cli.profile)
}
