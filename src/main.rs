mod app_server;
mod bridge;
mod cli;
mod config;
mod discord;
mod files;
#[cfg(windows)]
mod process_lock;
mod progress;
mod store;

use anyhow::{Context, Result};
use clap::Parser;
use std::fs;
use std::path::Path;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init(args) => {
            initialize_tracing(None)?;
            let root = match args.default_project_root {
                Some(path) => path,
                None => config::prompt_default_project_root()?,
            };
            config::initialize(&root).await
        }
        Command::Doctor => {
            let settings = config::AppConfig::load()?;
            let resolved = settings.resolved()?;
            initialize_tracing(None)?;
            app_server::doctor(&settings, &resolved).await
        }
        Command::Run => {
            let settings = config::AppConfig::load()?;
            let resolved = settings.resolved()?;
            config::create_operational_directories(&resolved.data_dir)?;
            let _log_guard = initialize_tracing(Some(&resolved.data_dir.join("logs")))?;
            discord::run(settings, &resolved).await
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
