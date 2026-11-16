#![cfg_attr(not(windows), allow(dead_code))]

mod app_tools;
mod cli;
mod config;
mod discord;
mod files;
mod history;
#[cfg(windows)]
mod process_lock;
mod store;

use anyhow::{Context, Result};
use clap::Parser;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command};
use crate::config::AppConfig;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = resolve_config_path(cli.config.as_deref())?;
    let _log_guard = match &cli.command {
        Command::Init | Command::Doctor => initialize_tracing(None)?,
        _ => {
            let config = AppConfig::load(&config_path)?;
            let paths = config.resolved(&config_path)?;
            initialize_tracing(Some(&paths.data_dir.join("logs")))?
        }
    };

    match cli.command {
        Command::Init => config::initialize(&config_path),
        Command::Doctor => {
            let config = AppConfig::load(&config_path)?;
            app_tools::doctor(&config, &config_path).await
        }
        #[cfg(feature = "probe")]
        Command::ProbeEcho => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_echo(&config, &config_path).await
        }
        #[cfg(feature = "probe")]
        Command::ProbeContext => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_context(&config, &config_path).await
        }
        #[cfg(feature = "probe")]
        Command::ProbeSteer => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_steer(&config, &config_path).await
        }
        #[cfg(feature = "probe")]
        Command::ProbeAfterTurn => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_after_turn(&config, &config_path).await
        }
        #[cfg(feature = "probe")]
        Command::ProbeWaitIdle {
            timeout_seconds,
            poll_interval_ms,
            restart_echo,
        } => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_wait_idle(
                &config,
                &config_path,
                timeout_seconds,
                poll_interval_ms,
                restart_echo,
            )
            .await
        }
        #[cfg(feature = "probe")]
        Command::ProbeRestartEcho => {
            let config = AppConfig::load(&config_path)?;
            app_tools::probe_restart_echo(&config, &config_path).await
        }
        Command::Run => {
            let config = AppConfig::load(&config_path)?;
            discord::run(config, &config_path).await
        }
    }
}

fn initialize_tracing(log_dir: Option<&Path>) -> Result<Option<WorkerGuard>> {
    let filter = EnvFilter::new("info");
    let Some(log_dir) = log_dir else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .without_time()
            .try_init()
            .map_err(|error| anyhow::anyhow!("could not initialize console logging: {error}"))?;
        return Ok(None);
    };

    fs::create_dir_all(log_dir)
        .with_context(|| format!("could not create log directory {}", log_dir.display()))?;
    let appender = tracing_appender::rolling::daily(log_dir, "discodex.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(writer)
        .try_init()
        .map_err(|error| anyhow::anyhow!("could not initialize file logging: {error}"))?;
    Ok(Some(guard))
}

fn resolve_config_path(explicit: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .context("could not determine the working directory")?
                .join(path)
        };
        return Ok(absolute);
    }

    let executable = std::env::current_exe().context("could not determine executable path")?;
    let directory = executable
        .parent()
        .context("executable path has no parent directory")?;
    Ok(directory.join("discodex.toml"))
}
