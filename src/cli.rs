use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "discodex", version, about)]
pub struct Cli {
    /// Read settings from this file. Paths inside it are resolved relative to the settings file.
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create the default settings file without overwriting an existing file.
    Init,
    /// Read-only checks of settings, the app pipe, and required App Tools.
    Doctor,
    /// Run the Discord bridge.
    Run,
    /// Send one synthetic echo prompt to the approved test session (development probe only).
    #[cfg(feature = "probe")]
    ProbeEcho,
    /// Check prior-message recall in the approved test session (development probe only).
    #[cfg(feature = "probe")]
    ProbeContext,
    /// Check same-turn steering in the approved test session (development probe only).
    #[cfg(feature = "probe")]
    ProbeSteer,
    /// Reconnect and send after the current caller turn becomes idle (probe only).
    #[cfg(feature = "probe")]
    ProbeAfterTurn,
    /// Wait read-only for caller idle and optionally launch a fresh probe process.
    #[cfg(feature = "probe")]
    ProbeWaitIdle {
        /// Maximum seconds to wait for the caller turn to become terminal.
        #[arg(long, default_value_t = 900, value_parser = clap::value_parser!(u64).range(1..=7200))]
        timeout_seconds: u64,
        /// Milliseconds between read-only caller status checks.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(10..=10000))]
        poll_interval_ms: u64,
        /// Launch probe-restart-echo as a new process immediately after observing idle.
        #[arg(long, default_value_t = false)]
        restart_echo: bool,
    },
    /// Start a new probe process while caller is idle and echo to the approved test session.
    #[cfg(feature = "probe")]
    ProbeRestartEcho,
}
