use anyhow::{Context, Result, anyhow};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, copy, duplex, split};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::app_server::discovery::DaemonInfo;

pub struct ProxyTransport {
    websocket: Option<WebSocketStream<tokio::io::DuplexStream>>,
    child: Option<Child>,
    pumps: Vec<JoinHandle<()>>,
}

impl ProxyTransport {
    pub async fn open(daemon: &DaemonInfo, connect_timeout: Duration) -> Result<Self> {
        let mut command = Command::new(&daemon.executable);
        command
            .args(["app-server", "proxy", "--sock"])
            .arg(&daemon.socket_path);
        #[cfg(windows)]
        {
            command.creation_flags(0x08000000);
        }
        Self::open_command(command, connect_timeout).await
    }

    async fn open_command(mut command: Command, connect_timeout: Duration) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .context("could not start the App Server proxy")?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("App Server proxy stdin was not piped"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("App Server proxy stdout was not piped"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("App Server proxy stderr was not piped"))?;

        let (client_stream, proxy_stream) = duplex(64 * 1024);
        let (mut client_read, mut client_write) = split(client_stream);
        let pump_out = tokio::spawn(async move {
            let _ = copy(&mut stdout, &mut client_write).await;
            let _ = client_write.shutdown().await;
        });
        let pump_in = tokio::spawn(async move {
            let _ = copy(&mut client_read, &mut stdin).await;
            let _ = stdin.shutdown().await;
        });
        let pump_err = tokio::spawn(async move {
            drain_proxy_stderr(stderr).await;
        });
        let handshake = websocket_handshake(proxy_stream, connect_timeout).await?;
        Ok(Self {
            websocket: Some(handshake),
            child: Some(child),
            pumps: vec![pump_out, pump_in, pump_err],
        })
    }

    pub fn take_websocket(&mut self) -> Result<WebSocketStream<tokio::io::DuplexStream>> {
        self.websocket
            .take()
            .ok_or_else(|| anyhow!("proxy WebSocket has already been taken"))
    }
}

async fn drain_proxy_stderr(mut stderr: impl AsyncRead + Unpin) -> bool {
    let mut buffer = [0u8; 1024];
    let mut reported = false;
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) if !reported => {
                tracing::debug!("App Server proxy emitted diagnostic output (content omitted)");
                reported = true;
            }
            Ok(_) => {}
        }
    }
    reported
}

async fn websocket_handshake(
    stream: tokio::io::DuplexStream,
    connect_timeout: Duration,
) -> Result<WebSocketStream<tokio::io::DuplexStream>> {
    let request = "ws://localhost/".into_client_request()?;
    let (websocket, _) = timeout(
        connect_timeout,
        tokio_tungstenite::client_async(request, stream),
    )
    .await
    .context("timed out during the App Server WebSocket handshake")?
    .context("App Server proxy WebSocket handshake failed")?;
    Ok(websocket)
}

impl Drop for ProxyTransport {
    fn drop(&mut self) {
        for task in &self.pumps {
            task.abort();
        }
        // Only the proxy child created by this bridge is ever stopped here. The shared daemon is untouched.
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::ProxyTransport;
    use anyhow::{Context, Result, bail};
    use futures_util::StreamExt;
    use serde_json::json;
    use std::fs;
    use std::time::Duration;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message;
    use uuid::Uuid;

    #[tokio::test]
    #[ignore = "kills only the test proxy process and checks the shared daemon remains running"]
    async fn proxy_process_eof_closes_websocket_without_stopping_shared_daemon() -> Result<()> {
        let config = crate::config::AppConfig::load()?;
        let resolved = config.resolved()?;
        let daemon = crate::app_server::discovery::discover(&config, &resolved).await?;
        let mut transport = ProxyTransport::open(
            &daemon,
            Duration::from_secs(config.app_server.connect_timeout_seconds),
        )
        .await?;
        let proxy_pid = transport
            .child
            .as_ref()
            .and_then(tokio::process::Child::id)
            .ok_or_else(|| anyhow::anyhow!("test proxy has no process ID"))?;
        let mut websocket = transport.take_websocket()?;

        {
            let child = transport
                .child
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("test proxy process was already taken"))?;
            child.start_kill().context("terminate test proxy process")?;
            timeout(Duration::from_secs(5), child.wait())
                .await
                .context("test proxy did not terminate")??;
        }

        let closed = timeout(Duration::from_secs(5), async {
            loop {
                match websocket.next().await {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return true,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .context("proxy EOF did not reach the WebSocket client")?;
        if !closed {
            bail!("proxy EOF did not close the WebSocket client");
        }
        drop(websocket);
        drop(transport);

        let (reconnected_daemon, reconnected_client, _events) =
            crate::app_server::connect(&config, &resolved).await?;
        if reconnected_daemon.server_version != daemon.server_version {
            bail!("reconnected to a different shared daemon version");
        }
        let account = reconnected_client
            .call("account/read", serde_json::json!({"refreshToken":false}))
            .await?;
        if account.get("account").is_none() && account.get("id").is_none() {
            bail!("App Server account/read returned no current account after reconnect");
        }
        let project_sessions = reconnected_client
            .list_threads(&resolved.project_root)
            .await?;
        reconnected_client.close().await;

        let daemon_after = crate::app_server::discovery::discover(&config, &resolved).await?;
        if daemon_after.server_version != daemon.server_version {
            bail!("shared daemon version changed after test proxy exit");
        }
        let run_id = Uuid::new_v4().to_string();
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        fs::create_dir_all(&evidence_dir)?;
        fs::write(
            evidence_dir.join("proxy-eof.json"),
            serde_json::to_vec_pretty(&json!({
                "runId":run_id,
                "proxyPid":proxy_pid,
                "serverVersion":daemon.server_version,
                "proxyEofClosedWebSocket":closed,
                "reconnectedToSharedDaemon":true,
                "projectSessionCountAfterReconnect":project_sessions.len(),
                "sharedDaemonAfterProxyExit":"running"
            }))?,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ProxyTransport, drain_proxy_stderr, websocket_handshake};
    use anyhow::{Context, Result};
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, duplex};
    use tokio::process::Command;
    use tokio::time::timeout;

    #[tokio::test]
    async fn drains_proxy_diagnostics_without_returning_their_content() {
        let (mut writer, reader) = duplex(64);
        let drain = tokio::spawn(drain_proxy_stderr(reader));
        writer
            .write_all(b"synthetic private proxy detail")
            .await
            .expect("write proxy stderr");
        writer.shutdown().await.expect("close proxy stderr");
        assert!(
            timeout(Duration::from_secs(1), drain)
                .await
                .expect("stderr drain timeout")
                .expect("stderr drain task")
        );
    }

    #[tokio::test]
    async fn websocket_handshake_times_out_without_a_peer_response() {
        let (stream, _peer) = duplex(16 * 1024);
        let error = match websocket_handshake(stream, Duration::from_millis(20)).await {
            Ok(_) => panic!("handshake unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("timed out during the App Server WebSocket handshake")
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn proxy_exit_with_stderr_before_websocket_handshake_returns_an_error() -> Result<()> {
        let shell = std::env::var_os("COMSPEC")
            .map(std::path::PathBuf::from)
            .context("COMSPEC is not configured")?;
        let mut command = Command::new(shell);
        command.args(["/C", "echo synthetic-proxy-diagnostic 1>&2 & exit /B 23"]);

        let result = ProxyTransport::open_command(command, Duration::from_secs(3)).await;
        let error = match result {
            Ok(_) => anyhow::bail!("a proxy without a WebSocket handshake unexpectedly opened"),
            Err(error) => error,
        };
        assert!(
            !error
                .to_string()
                .contains("timed out during the App Server WebSocket handshake"),
            "the early child exit should close the pipe before the handshake deadline"
        );
        Ok(())
    }
}
