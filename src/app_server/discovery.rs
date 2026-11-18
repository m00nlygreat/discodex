use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

use crate::app_server::SUPPORTED_SERVER_VERSION;
use crate::config::{AppConfig, ResolvedConfig};

#[derive(Clone, Debug)]
pub struct DaemonInfo {
    pub executable: PathBuf,
    pub socket_path: PathBuf,
    pub server_version: String,
    pub backend: Option<String>,
}

pub async fn discover(config: &AppConfig, resolved: &ResolvedConfig) -> Result<DaemonInfo> {
    discover_paths(
        &resolved.codex_executable,
        &resolved.codex_home,
        resolved.socket_path.as_deref(),
        config.app_server.connect_timeout_seconds,
    )
    .await
}

pub async fn discover_paths(
    executable: &Path,
    codex_home: &Path,
    configured_socket: Option<&Path>,
    timeout_seconds: u64,
) -> Result<DaemonInfo> {
    validate_native_executable(executable)?;
    if !codex_home.is_dir() {
        bail!(
            "configured Codex home does not exist: {}",
            codex_home.display()
        );
    }
    let executable = executable.canonicalize().with_context(|| {
        format!(
            "could not resolve codex executable {}",
            executable.display()
        )
    })?;
    let output = timeout(
        Duration::from_secs(timeout_seconds),
        Command::new(&executable)
            .args(["app-server", "daemon", "version"])
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out while reading the App Server daemon version")?
    .context("could not run `codex.exe app-server daemon version`")?;
    if !output.status.success() {
        bail!(
            "`codex.exe app-server daemon version` failed with status {}",
            output.status
        );
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .context("daemon version did not return valid JSON")?;
    let server_version = validate_daemon_identity(&value)?;
    let socket = string_field(&value, &["socketPath", "controlSocketPath"])
        .context("daemon version did not include its control socket path")?;
    let socket_path = PathBuf::from(socket);
    if !socket_path.is_absolute() {
        bail!("daemon control socket path is not absolute");
    }
    if let Some(configured_socket) = configured_socket
        && !same_normalized_path(configured_socket, &socket_path)
    {
        bail!("configured app_server.socket_path does not match the running daemon socket");
    }
    if !socket_path.exists() {
        bail!(
            "daemon control socket does not exist: {}",
            socket_path.display()
        );
    }
    if let Some(cli_version) = native_cli_version(&executable, codex_home, timeout_seconds).await?
        && cli_version != server_version
    {
        bail!(
            "native codex.exe version {cli_version} does not match daemon version {server_version}"
        );
    }
    Ok(DaemonInfo {
        executable,
        socket_path,
        server_version: server_version.to_owned(),
        backend: value
            .get("backend")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

pub async fn generate_protocol_schema(
    executable: &Path,
    protocol_root: &Path,
    server_version: &str,
    timeout_seconds: u64,
) -> Result<PathBuf> {
    if server_version != SUPPORTED_SERVER_VERSION {
        bail!("cannot generate a schema for unsupported App Server version {server_version}");
    }
    validate_native_executable(executable)?;
    let output_dir = protocol_root.join(server_version);
    tokio::fs::create_dir_all(&output_dir)
        .await
        .with_context(|| {
            format!(
                "could not create protocol schema directory {}",
                output_dir.display()
            )
        })?;
    let output = timeout(
        Duration::from_secs(timeout_seconds),
        Command::new(executable)
            .args(["app-server", "generate-json-schema", "--out"])
            .arg(&output_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out while generating the local App Server schema")?
    .context("could not run codex app-server generate-json-schema")?;
    if !output.status.success() {
        bail!(
            "codex app-server generate-json-schema failed with status {}",
            output.status
        );
    }
    let schema = output_dir.join("codex_app_server_protocol.schemas.json");
    if !schema.is_file() {
        bail!("schema generator did not create {}", schema.display());
    }
    Ok(schema)
}

pub fn validate_native_executable(executable: &Path) -> Result<()> {
    if !executable.is_absolute() {
        bail!("app_server.codex_executable must be an absolute path to native codex.exe");
    }
    if !executable
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        bail!("app_server.codex_executable must name a native .exe file");
    }
    if !executable.is_file() {
        bail!(
            "native codex executable does not exist: {}",
            executable.display()
        );
    }
    Ok(())
}

async fn native_cli_version(
    executable: &Path,
    codex_home: &Path,
    timeout_seconds: u64,
) -> Result<Option<String>> {
    let output = timeout(
        Duration::from_secs(timeout_seconds),
        Command::new(executable)
            .arg("--version")
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out while checking native codex.exe version")?
    .context("could not check native codex.exe version")?;
    if !output.status.success() {
        bail!(
            "native codex.exe --version failed with status {}",
            output.status
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().find(|part| {
        let mut pieces = part.trim_start_matches('v').split('.');
        pieces
            .next()
            .is_some_and(|value| value.chars().all(|c| c.is_ascii_digit()))
            && pieces
                .next()
                .is_some_and(|value| value.chars().all(|c| c.is_ascii_digit()))
            && pieces
                .next()
                .is_some_and(|value| value.chars().all(|c| c.is_ascii_digit()))
    });
    Ok(version.map(|value| value.trim_start_matches('v').to_owned()))
}

fn string_field<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a str> {
    fields.iter().find_map(|field| {
        value
            .get(*field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    })
}

fn validate_daemon_identity(value: &Value) -> Result<&str> {
    let status = string_field(value, &["status", "daemonStatus"])
        .context("daemon version did not include status")?;
    if status != "running" {
        bail!("Codex App Server daemon is not running (status: {status})");
    }
    let server_version = string_field(value, &["serverVersion", "appServerVersion", "version"])
        .context("daemon version did not include the running server version")?;
    if server_version != SUPPORTED_SERVER_VERSION {
        bail!(
            "unsupported App Server version {server_version}; this bridge supports {SUPPORTED_SERVER_VERSION}"
        );
    }
    Ok(server_version)
}

fn same_normalized_path(left: &Path, right: &Path) -> bool {
    normalize_path(left) == normalize_path(right)
}

fn normalize_path(path: &Path) -> String {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut value = path.to_string_lossy().replace('/', "\\").to_lowercase();
    if let Some(rest) = value.strip_prefix("\\\\?\\unc\\") {
        value = format!("\\\\{rest}");
    } else if let Some(rest) = value.strip_prefix("\\\\?\\") {
        value = rest.to_owned();
    }
    value.trim_end_matches('\\').to_owned()
}

#[cfg(test)]
mod tests {
    use super::{validate_daemon_identity, validate_native_executable};
    use serde_json::json;

    #[test]
    fn refuses_stopped_or_unverified_daemon_versions() {
        let stopped = validate_daemon_identity(&json!({
            "status": "stopped",
            "serverVersion": "0.169.0"
        }))
        .expect_err("stopped daemon must be rejected");
        assert!(stopped.to_string().contains("not running"));

        let unsupported = validate_daemon_identity(&json!({
            "status": "running",
            "serverVersion": "0.170.0"
        }))
        .expect_err("unverified server version must be rejected");
        assert!(
            unsupported
                .to_string()
                .contains("unsupported App Server version")
        );
    }

    #[test]
    fn refuses_a_missing_native_codex_executable() {
        let path = std::env::temp_dir().join(format!(
            "discodex-missing-codex-{}.exe",
            uuid::Uuid::new_v4()
        ));
        let error = validate_native_executable(&path)
            .expect_err("a missing codex.exe must fail before daemon access");
        assert!(error.to_string().contains("does not exist"));
    }
}
