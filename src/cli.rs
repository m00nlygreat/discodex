use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "discodex",
    version,
    about = "Discord bridge for the local Codex App Server"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create %LOCALAPPDATA%/discodex/config.toml without replacing it.
    Init(InitArgs),
    /// Run read-only checks against the local daemon and Discord.
    Doctor,
    /// Start the Discord bridge.
    Run,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Absolute default project directory. If omitted, init prompts for it.
    #[arg(long, value_name = "PATH")]
    pub default_project_root: Option<PathBuf>,
}
