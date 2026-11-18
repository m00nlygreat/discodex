pub mod client;
pub mod discovery;
pub mod transport;

use anyhow::{Context, Result, bail};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

use crate::config::{AppConfig, ResolvedConfig};
use client::AppServerClient;
use discovery::DaemonInfo;

pub const SUPPORTED_SERVER_VERSION: &str = "0.169.0";

pub fn backend_identity(resolved: &ResolvedConfig, daemon: &DaemonInfo) -> String {
    let home = resolved
        .codex_home
        .canonicalize()
        .unwrap_or_else(|_| resolved.codex_home.clone());
    let socket = daemon
        .socket_path
        .canonicalize()
        .unwrap_or_else(|_| daemon.socket_path.clone());
    let identity = format!(
        "{}|{}",
        home.to_string_lossy().to_lowercase(),
        socket.to_string_lossy().to_lowercase()
    );
    Sha256::digest(identity.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub async fn connect(
    config: &AppConfig,
    resolved: &ResolvedConfig,
) -> Result<(
    DaemonInfo,
    AppServerClient,
    tokio::sync::mpsc::Receiver<client::Incoming>,
)> {
    let daemon = discovery::discover(config, resolved).await?;
    let (client, events) = AppServerClient::connect(&daemon, config).await?;
    client.initialize().await?;
    Ok((daemon, client, events))
}

pub async fn doctor(config: &AppConfig, resolved: &ResolvedConfig) -> Result<()> {
    if !resolved.project_root.is_dir() {
        bail!(
            "default project root is not an existing directory: {}",
            resolved.project_root.display()
        );
    }
    let mut checks = Vec::new();

    let (daemon, client, mut events) = connect(config, resolved).await?;
    let event_drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let app_result = async {
        let schema_path = resolved.data_dir
            .join("protocol")
            .join(&daemon.server_version)
            .join("codex_app_server_protocol.schemas.json");
        let schema_sha256 = if schema_path.is_file() {
            Some(schema_hash(&resolved.data_dir, &daemon.server_version)?)
        } else {
            None
        };
        checks.push(json!({"name":"app-server-proxy","status":"passed","version":daemon.server_version,"backend":daemon.backend,"schema":schema_path,"schemaSha256":schema_sha256}));
        let account = client
            .call("account/read", json!({"refreshToken":false}))
            .await?;
        if account.get("account").is_none() && account.get("id").is_none() {
            bail!("App Server account/read returned no current account");
        }
        checks.push(json!({"name":"account/read","status":"passed"}));
        let threads = client.list_threads(&resolved.project_root).await?;
        checks.push(
            json!({"name":"thread/list","status":"passed","projectSessionCount":threads.len()}),
        );
        Ok::<Option<String>, anyhow::Error>(schema_sha256)
    }
    .await;
    client.close().await;
    let schema_sha256 = app_result?;
    let _ = event_drain.await;

    let daemon_after_close = discovery::discover(config, resolved).await?;
    if daemon_after_close.server_version != daemon.server_version {
        bail!("App Server daemon version changed while doctor was running");
    }
    checks.push(json!({"name":"shared-daemon-after-proxy-close","status":"passed","version":daemon_after_close.server_version,"backend":daemon_after_close.backend}));

    let discord_check = crate::discord::doctor_read_only(config, resolved).await;
    match discord_check {
        Ok(summary) => {
            checks.push(json!({"name":"discord-get","status":"passed","summary":summary}))
        }
        Err(error) => {
            checks.push(json!({"name":"discord-get","status":"failed","error":error.to_string()}))
        }
    }
    let bridge_executable =
        std::env::current_exe().context("could not resolve the running bridge executable")?;
    let bridge_bytes = fs::read(&bridge_executable).with_context(|| {
        format!(
            "could not read bridge executable {}",
            bridge_executable.display()
        )
    })?;
    let bridge_sha256 = Sha256::digest(bridge_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let report = json!({
        "startedAtUnix":chrono_free_timestamp(),
        "bridgeVersion":env!("CARGO_PKG_VERSION"),
        "bridgeExecutable":bridge_executable,
        "bridgeSha256":bridge_sha256,
        "projectRoot":resolved.project_root,
        "serverVersion":daemon.server_version,
        "schemaSha256":schema_sha256,
        "checks":checks
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    if let Some(failed) = report["checks"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["status"] == "failed"))
    {
        bail!(
            "doctor found a failed check: {}",
            failed["error"].as_str().unwrap_or("unknown error")
        );
    }
    println!("Read-only checks passed for App Server {SUPPORTED_SERVER_VERSION}.");
    Ok(())
}

fn schema_hash(data_dir: &Path, version: &str) -> Result<String> {
    let path = data_dir
        .join("protocol")
        .join(version)
        .join("codex_app_server_protocol.schemas.json");
    let bytes = fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
    let hash = Sha256::digest(bytes);
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn chrono_free_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "unknown".to_owned())
}

#[cfg(test)]
mod live_session_test {
    use super::*;
    use anyhow::{Context, Result, anyhow, bail};
    use serde_json::Value;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::{Instant, sleep, timeout, timeout_at};
    use uuid::Uuid;

    #[tokio::test]
    #[ignore = "creates a synthetic session and sends test-only inputs to the running daemon"]
    async fn live_session_context_and_steer() -> Result<()> {
        let config = crate::config::AppConfig::load()?;
        let resolved = config.resolved()?;
        let (daemon, client, mut events) = connect(&config, &resolved).await?;
        if daemon.server_version != SUPPORTED_SERVER_VERSION {
            bail!("live test connected to an unexpected App Server version");
        }
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(event).is_err() {
                    break;
                }
            }
        });

        let run_id = Uuid::new_v4().to_string();
        let marker = format!("DISCODEX-SYNTHETIC-{}", Uuid::new_v4().simple());
        let thread_response = client
            .call(
                "thread/start",
                json!({
                    "cwd":resolved.project_root.to_string_lossy(),
                    "ephemeral":false,
                    "approvalPolicy":"never",
                    "sandbox":"danger-full-access"
                }),
            )
            .await?;
        let thread_id = thread_response
            .pointer("/thread/id")
            .or_else(|| thread_response.get("threadId"))
            .or_else(|| thread_response.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("thread/start returned no thread ID"))?
            .to_owned();
        println!("Created synthetic App Server session: {thread_id}");
        client
            .call(
                "thread/name/set",
                json!({"threadId":thread_id,"name":format!("discodex-test-{run_id}")}),
            )
            .await?;

        let first_client_id = Uuid::new_v4().to_string();
        let first_turn = start_turn(
            &client,
            &resolved.project_root,
            &thread_id,
            &first_client_id,
            format!("Reply with exactly this synthetic marker and no other text: {marker}"),
            config.app_server.model.as_str(),
        )
        .await?;
        let first_terminal = wait_for_terminal(&client, &thread_id, &first_turn, 120).await?;
        let first_items = list_turn_items(&client, &thread_id, &first_turn).await?;
        let first_user_item = find_user_item(&first_items, &first_client_id)?;
        let first_answer = agent_text(&first_items);
        if !first_answer.contains(&marker) {
            bail!("the first synthetic input did not return its marker");
        }

        let contextual_client_id = Uuid::new_v4().to_string();
        let contextual_turn = start_turn(
            &client,
            &resolved.project_root,
            &thread_id,
            &contextual_client_id,
            format!("Repeat the marker from the prior turn exactly: {marker}"),
            config.app_server.model.as_str(),
        )
        .await?;
        let contextual_terminal =
            wait_for_terminal(&client, &thread_id, &contextual_turn, 120).await?;
        let contextual_items = list_turn_items(&client, &thread_id, &contextual_turn).await?;
        let contextual_user_item = find_user_item(&contextual_items, &contextual_client_id)?;
        let contextual_answer = agent_text(&contextual_items);
        if !contextual_answer.contains(&marker) {
            bail!("the follow-up turn did not retain the synthetic context");
        }

        let steer_client_id = Uuid::new_v4().to_string();
        let steer_marker = format!("DISCODEX-STEER-{}", Uuid::new_v4().simple());
        let steer_turn = start_turn(
            &client,
            &resolved.project_root,
            &thread_id,
            &steer_client_id,
            "Use the PowerShell tool to run exactly `Start-Sleep -Seconds 30; Write-Output 'DISCODEX-SLEEP-DONE'`, then wait for it to finish and answer. Do not modify files.".into(),
            config.app_server.model.as_str(),
        )
        .await?;
        wait_for_command_started(&mut event_rx, &thread_id, &steer_turn, 25).await?;
        let second_steer_client_id = Uuid::new_v4().to_string();
        let steer_response = client
            .call(
                "turn/steer",
                json!({
                    "threadId":thread_id,
                    "expectedTurnId":steer_turn,
                    "input":[{"type":"text","text":format!("Include this exact synthetic marker in your final answer: {steer_marker}. Do not run another command.")}],
                    "clientUserMessageId":second_steer_client_id
                }),
            )
            .await?;
        let steer_response_turn = steer_response
            .pointer("/turn/id")
            .or_else(|| steer_response.get("turnId"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("turn/steer returned no turn ID"))?;
        if steer_response_turn != steer_turn {
            bail!("turn/steer response did not retain the expected turn ID");
        }
        let steer_terminal = wait_for_terminal(&client, &thread_id, &steer_turn, 150).await?;
        let steer_items = list_turn_items(&client, &thread_id, &steer_turn).await?;
        let steer_user_item = find_user_item(&steer_items, &steer_client_id)?;
        let second_steer_user_item = find_user_item(&steer_items, &second_steer_client_id)?;
        let steer_answer = agent_text(&steer_items);
        if !steer_answer.contains(&steer_marker) {
            bail!("the steer input was not reflected in the final synthetic answer");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "threadId":thread_id,
            "firstInput":{"clientUserMessageId":first_client_id,"itemId":first_user_item,"turnId":first_turn,"terminalStatus":turn_status(&first_terminal)},
            "contextualInput":{"clientUserMessageId":contextual_client_id,"itemId":contextual_user_item,"turnId":contextual_turn,"terminalStatus":turn_status(&contextual_terminal)},
            "steer":{"clientUserMessageId":steer_client_id,"itemId":steer_user_item,"steerClientUserMessageId":second_steer_client_id,"steerItemId":second_steer_user_item,"turnId":steer_turn,"responseTurnId":steer_response_turn,"terminalStatus":turn_status(&steer_terminal)},
            "verified":{"contextMarker":true,"sameSteeredTurn":true,"steerMarker":true}
        });
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("live-session.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;
        println!(
            "Live session evidence: {}",
            evidence_dir.join("live-session.json").display()
        );
        client.close().await;
        event_task.abort();
        let _ = event_task.await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "creates a synthetic session and records actual start/steer ACK and event wire order"]
    async fn live_start_and_steer_ack_event_wire_order() -> Result<()> {
        let config = crate::config::AppConfig::load()?;
        let resolved = config.resolved()?;
        let daemon = discovery::discover(&config, &resolved).await?;
        if daemon.server_version != SUPPORTED_SERVER_VERSION {
            bail!("live ACK/event test connected to an unexpected App Server version");
        }
        let (client, mut events, mut wire_observations) =
            client::AppServerClient::connect_with_wire_observer(&daemon, &config).await?;
        client.initialize().await?;
        let run_id = Uuid::new_v4().to_string();
        let thread_response = client
            .call(
                "thread/start",
                json!({
                    "cwd":resolved.project_root.to_string_lossy(),
                    "ephemeral":false,
                    "approvalPolicy":"never",
                    "sandbox":"danger-full-access"
                }),
            )
            .await?;
        let thread_id = thread_response
            .pointer("/thread/id")
            .or_else(|| thread_response.get("threadId"))
            .or_else(|| thread_response.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("thread/start returned no synthetic test thread ID"))?
            .to_owned();
        client
            .call(
                "thread/name/set",
                json!({"threadId":thread_id,"name":format!("discodex-ack-event-order-{run_id}")}),
            )
            .await?;
        if !client
            .thread_is_in_project(&thread_id, &resolved.project_root)
            .await?
        {
            bail!("created ACK/event test session did not resolve to this project");
        }
        client
            .call(
                "thread/resume",
                json!({
                    "threadId":thread_id,
                    "cwd":resolved.project_root.to_string_lossy(),
                    "excludeTurns":true,
                    "approvalPolicy":"never",
                    "sandbox":"danger-full-access"
                }),
            )
            .await?;

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(event).is_err() {
                    break;
                }
            }
        });
        let marker = format!("DISCODEX-ACK-EVENT-{}", Uuid::new_v4().simple());
        let start_client_id = Uuid::new_v4().to_string();
        let start_command = client.reserve_rpc_id()?;
        let start_response_id = start_command.id.clone();
        let mut start_params = json!({
            "threadId":thread_id,
            "input":[{"type":"text","text":format!("Use PowerShell to run exactly `Start-Sleep -Seconds 25; Write-Output '{marker}'`, wait for it to finish, and include `{marker}` in your final answer. Do not modify files.")}],
            "clientUserMessageId":start_client_id,
            "approvalPolicy":"never",
            "sandboxPolicy":{"type":"dangerFullAccess"}
        });
        if !config.app_server.model.is_empty() {
            start_params["model"] = json!(config.app_server.model);
        }
        let start_response = timeout(
            Duration::from_secs(60),
            client.call_prepared(start_command, "turn/start", start_params),
        )
        .await
        .context("timed out waiting for live turn/start ACK")??;
        let turn_id = start_response
            .pointer("/turn/id")
            .or_else(|| start_response.get("turnId"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("live turn/start ACK returned no turn ID"))?
            .to_owned();
        let (start_ack_sequence, start_event_sequence) =
            wait_for_wire_ack_event(&mut wire_observations, &start_response_id, |event| {
                event.method == "turn/started"
                    && event.params.get("threadId").and_then(Value::as_str)
                        == Some(thread_id.as_str())
                    && extract_turn_id(&event.params) == Some(turn_id.as_str())
            })
            .await?;

        wait_for_command_started(&mut event_rx, &thread_id, &turn_id, 90).await?;
        let steer_client_id = Uuid::new_v4().to_string();
        let steer_command = client.reserve_rpc_id()?;
        let steer_response_id = steer_command.id.clone();
        let steer_response = timeout(
            Duration::from_secs(60),
            client.call_prepared(
                steer_command,
                "turn/steer",
                json!({
                    "threadId":thread_id,
                    "expectedTurnId":turn_id,
                    "input":[{"type":"text","text":format!("When the current command finishes, include this exact synthetic marker in your final answer: {marker}. Do not run another command.")}],
                    "clientUserMessageId":steer_client_id
                }),
            ),
        )
        .await
        .context("timed out waiting for live turn/steer ACK")??;
        let response_turn_id = steer_response
            .pointer("/turn/id")
            .or_else(|| steer_response.get("turnId"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("live turn/steer ACK returned no turn ID"))?;
        if response_turn_id != turn_id {
            bail!("live turn/steer ACK changed the expected turn ID");
        }
        let (steer_ack_sequence, steer_event_sequence) =
            wait_for_wire_ack_event(&mut wire_observations, &steer_response_id, |event| {
                matches!(event.method.as_str(), "item/started" | "item/completed")
                    && event.params.get("threadId").and_then(Value::as_str)
                        == Some(thread_id.as_str())
                    && event
                        .params
                        .pointer("/item/clientId")
                        .and_then(Value::as_str)
                        == Some(steer_client_id.as_str())
            })
            .await?;

        let terminal = wait_for_terminal(&client, &thread_id, &turn_id, 150).await?;
        let items = list_turn_items(&client, &thread_id, &turn_id).await?;
        let start_item_id = find_user_item(&items, &start_client_id)?;
        let steer_item_id = find_user_item(&items, &steer_client_id)?;
        let answer = agent_text(&items);
        if !answer.contains(&marker) {
            bail!("the actual steer input was not reflected in the terminal answer");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "threadId":thread_id,
            "turnId":turn_id,
            "start":{"rpcId":start_response_id,"ackSequence":start_ack_sequence,"event":"turn/started","eventSequence":start_event_sequence,"clientUserMessageId":start_client_id,"itemId":start_item_id},
            "steer":{"rpcId":steer_response_id,"ackSequence":steer_ack_sequence,"event":"item/started|item/completed","eventSequence":steer_event_sequence,"clientUserMessageId":steer_client_id,"itemId":steer_item_id,"responseTurnId":response_turn_id},
            "terminalStatus":turn_status(&terminal),
            "startObservedOrder":wire_order(start_ack_sequence,start_event_sequence),
            "steerObservedOrder":wire_order(steer_ack_sequence,steer_event_sequence),
            "verified":{"sameTurnSteer":true,"actualRpcAndNotificationWireOrderRecorded":true,"inputIdsBoundToUserItems":true,"markerInFinalAnswer":true}
        });
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("live-ack-event-order.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;
        client.close().await;
        event_task.abort();
        let _ = event_task.await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "creates a synthetic active turn, closes its bridge connection, and verifies recovery"]
    async fn live_active_turn_continues_and_is_observable_after_reconnect() -> Result<()> {
        let config = crate::config::AppConfig::load()?;
        let resolved = config.resolved()?;
        let (daemon, client, mut events) = connect(&config, &resolved).await?;
        if daemon.server_version != SUPPORTED_SERVER_VERSION {
            bail!("live test connected to an unexpected App Server version");
        }
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(event).is_err() {
                    break;
                }
            }
        });

        let run_id = Uuid::new_v4().to_string();
        let thread_response = client
            .call(
                "thread/start",
                json!({
                    "cwd":resolved.project_root.to_string_lossy(),
                    "ephemeral":false,
                    "approvalPolicy":"never",
                    "sandbox":"danger-full-access"
                }),
            )
            .await?;
        let thread_id = thread_response
            .pointer("/thread/id")
            .or_else(|| thread_response.get("threadId"))
            .or_else(|| thread_response.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("thread/start returned no thread ID"))?
            .to_owned();
        client
            .call(
                "thread/name/set",
                json!({"threadId":thread_id,"name":format!("discodex-reconnect-test-{run_id}")}),
            )
            .await?;

        let client_message_id = Uuid::new_v4().to_string();
        let marker = format!("DISCODEX-RECONNECT-{}", Uuid::new_v4().simple());
        let turn_id = start_turn(
            &client,
            &resolved.project_root,
            &thread_id,
            &client_message_id,
            format!("Use PowerShell to run exactly `Start-Sleep -Seconds 15; Write-Output '{marker}'`, wait for it to finish, and include the exact marker in your final answer. Do not modify files."),
            &config.app_server.model,
        )
        .await?;
        wait_for_command_started(&mut event_rx, &thread_id, &turn_id, 45).await?;
        let before_disconnect = client
            .call(
                "thread/turns/list",
                json!({"threadId":thread_id,"limit":20,"sortDirection":"desc","itemsView":"summary"}),
            )
            .await?;
        let initial_status = before_disconnect
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|turn| extract_turn_id(turn) == Some(turn_id.as_str()))
            .and_then(turn_status)
            .ok_or_else(|| anyhow!("active synthetic turn was missing before disconnect"))?
            .to_owned();
        if !matches!(initial_status.as_str(), "inProgress" | "running") {
            bail!("synthetic command was observed but turn status was `{initial_status}`");
        }

        client.close().await;
        event_task.abort();
        let _ = event_task.await;

        let (reconnected_daemon, reconnected_client, _events) = connect(&config, &resolved).await?;
        if reconnected_daemon.server_version != daemon.server_version {
            bail!("reconnected to a different shared daemon version");
        }
        let readback = reconnected_client
            .call(
                "thread/turns/list",
                json!({"threadId":thread_id,"limit":20,"sortDirection":"desc","itemsView":"summary"}),
            )
            .await?;
        let resumed_turn = readback
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|turn| extract_turn_id(turn) == Some(turn_id.as_str()))
            .ok_or_else(|| anyhow!("synthetic turn was not observable after reconnect"))?;
        let resumed_status = turn_status(resumed_turn)
            .ok_or_else(|| anyhow!("reconnected turn status was missing"))?
            .to_owned();
        let terminal = wait_for_terminal(&reconnected_client, &thread_id, &turn_id, 120).await?;
        let items = list_turn_items(&reconnected_client, &thread_id, &turn_id).await?;
        let recovered_answer = agent_text(&items);
        if !recovered_answer.contains(&marker) {
            bail!("the active turn did not finish after the bridge reconnected");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "threadId":thread_id,
            "turnId":turn_id,
            "clientUserMessageId":client_message_id,
            "statusBeforeDisconnect":initial_status,
            "statusAfterReconnect":resumed_status,
            "terminalStatus":turn_status(&terminal),
            "reconnectedToSameDaemon":true,
            "completedMarkerRecovered":true
        });
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("active-turn-reconnect.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;
        println!(
            "Active-turn reconnect evidence: {}",
            evidence_dir.join("active-turn-reconnect.json").display()
        );
        reconnected_client.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "read-only inspection of synthetic test sessions in the local App Server"]
    async fn live_inspect_synthetic_sessions() -> Result<()> {
        let config = crate::config::AppConfig::load()?;
        let resolved = config.resolved()?;
        let (daemon, client, mut events) = connect(&config, &resolved).await?;
        let event_task = tokio::spawn(async move { while events.recv().await.is_some() {} });
        let mut sessions = Vec::new();
        for thread in client.list_threads(&resolved.project_root).await? {
            let title = thread
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !title.starts_with("discodex-test-") {
                continue;
            }
            let Some(thread_id) = thread.get("id").and_then(Value::as_str) else {
                continue;
            };
            let page = client
                .call(
                    "thread/turns/list",
                    json!({"threadId":thread_id,"limit":20,"sortDirection":"desc","itemsView":"summary"}),
                )
                .await?;
            let turns = page
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|turn| {
                    json!({
                        "turnId":extract_turn_id(turn),
                        "status":turn_status(turn),
                        "error":turn.get("error")
                    })
                })
                .collect::<Vec<_>>();
            sessions.push(json!({"threadId":thread_id,"title":title,"turns":turns}));
        }
        println!(
            "Synthetic session inspection: {}",
            serde_json::to_string_pretty(
                &json!({"serverVersion":daemon.server_version,"sessions":sessions})
            )?
        );
        client.close().await;
        event_task.abort();
        let _ = event_task.await;
        Ok(())
    }

    async fn start_turn(
        client: &client::AppServerClient,
        project_root: &std::path::Path,
        thread_id: &str,
        client_user_message_id: &str,
        text: String,
        model: &str,
    ) -> Result<String> {
        if !client.thread_is_in_project(thread_id, project_root).await? {
            bail!("synthetic thread did not resolve to the current project");
        }
        client
            .call(
                "thread/resume",
                json!({
                    "threadId":thread_id,
                    "cwd":project_root.to_string_lossy(),
                    "excludeTurns":true,
                    "approvalPolicy":"never",
                    "sandbox":"danger-full-access"
                }),
            )
            .await?;
        let mut params = json!({
            "threadId":thread_id,
            "input":[{"type":"text","text":text}],
            "clientUserMessageId":client_user_message_id,
            "approvalPolicy":"never",
            "sandboxPolicy":{"type":"dangerFullAccess"}
        });
        if !model.is_empty() {
            params["model"] = json!(model);
        }
        let response = client.call("turn/start", params).await?;
        response
            .pointer("/turn/id")
            .or_else(|| response.get("turnId"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow!("turn/start returned no turn ID"))
    }

    async fn wait_for_terminal(
        client: &client::AppServerClient,
        thread_id: &str,
        turn_id: &str,
        timeout_seconds: u64,
    ) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
        loop {
            let page = client
                .call(
                    "thread/turns/list",
                    json!({"threadId":thread_id,"limit":20,"sortDirection":"desc","itemsView":"summary"}),
                )
                .await?;
            let turns = page
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("thread/turns/list response has no data array"))?;
            if let Some(turn) = turns
                .iter()
                .find(|turn| extract_turn_id(turn) == Some(turn_id))
            {
                let status = turn_status(turn).unwrap_or_default();
                if matches!(
                    status,
                    "completed" | "complete" | "failed" | "interrupted" | "cancelled"
                ) {
                    if status != "completed" && status != "complete" {
                        bail!(
                            "synthetic turn `{turn_id}` ended in unexpected state `{status}`: {}",
                            serde_json::to_string(turn)?
                        );
                    }
                    return Ok(turn.clone());
                }
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for synthetic turn completion");
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    async fn wait_for_command_started(
        events: &mut mpsc::UnboundedReceiver<client::Incoming>,
        thread_id: &str,
        turn_id: &str,
        timeout_seconds: u64,
    ) -> Result<()> {
        timeout(Duration::from_secs(timeout_seconds), async {
            while let Some(incoming) = events.recv().await {
                if let client::Incoming::Notification(event) = incoming
                    && event.method == "item/started"
                    && event.params.get("threadId").and_then(Value::as_str) == Some(thread_id)
                    && event
                        .params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .is_none_or(|value| value == turn_id)
                    && event.params.pointer("/item/type").and_then(Value::as_str)
                        == Some("commandExecution")
                {
                    return Ok(());
                }
            }
            Err(anyhow!(
                "App Server event stream ended before command started"
            ))
        })
        .await
        .context("timed out waiting for a running synthetic command")?
    }

    async fn list_turn_items(
        client: &client::AppServerClient,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params =
                json!({"threadId":thread_id,"turnId":turn_id,"limit":100,"sortDirection":"asc"});
            if let Some(value) = cursor.as_deref() {
                params["cursor"] = json!(value);
            }
            let page = client.call("thread/items/list", params).await?;
            let entries = page
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("thread/items/list response has no data array"))?;
            items.extend(
                entries
                    .iter()
                    .map(|entry| entry.get("item").cloned().unwrap_or_else(|| entry.clone())),
            );
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            if cursor.is_none() {
                return Ok(items);
            }
        }
    }

    fn find_user_item(items: &[Value], client_id: &str) -> Result<String> {
        let matches = items
            .iter()
            .filter(|item| {
                item.get("type").and_then(Value::as_str) == Some("userMessage")
                    && item.get("clientId").and_then(Value::as_str) == Some(client_id)
            })
            .collect::<Vec<_>>();
        if matches.len() != 1 {
            bail!("clientUserMessageId did not map to exactly one userMessage item");
        }
        matches[0]
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow!("userMessage item had no ID"))
    }

    fn agent_text(items: &[Value]) -> String {
        items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage"))
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        item.get("content")
                            .and_then(Value::as_array)
                            .map(|content| {
                                content
                                    .iter()
                                    .filter_map(|entry| entry.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                    })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn extract_turn_id(value: &Value) -> Option<&str> {
        value
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .or_else(|| value.get("turnId").and_then(Value::as_str))
            .or_else(|| value.get("id").and_then(Value::as_str))
    }

    fn turn_status(value: &Value) -> Option<&str> {
        value
            .pointer("/status/type")
            .and_then(Value::as_str)
            .or_else(|| value.get("status").and_then(Value::as_str))
    }

    async fn wait_for_wire_ack_event(
        observations: &mut mpsc::UnboundedReceiver<client::WireObservation>,
        response_id: &str,
        matches_event: impl Fn(&client::AppServerEvent) -> bool,
    ) -> Result<(u64, u64)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ack_sequence = None;
        let mut event_sequence = None;
        while ack_sequence.is_none() || event_sequence.is_none() {
            let observation = timeout_at(deadline, observations.recv())
                .await
                .context("timed out observing App Server ACK/event wire order")?
                .ok_or_else(|| anyhow!("App Server wire observation stream ended"))?;
            if observation.id.as_deref() == Some(response_id) {
                ack_sequence = Some(observation.sequence);
            }
            if observation.event.as_ref().is_some_and(&matches_event) {
                event_sequence = Some(observation.sequence);
            }
        }
        Ok((ack_sequence.unwrap(), event_sequence.unwrap()))
    }

    fn wire_order(ack_sequence: u64, event_sequence: u64) -> &'static str {
        match event_sequence.cmp(&ack_sequence) {
            std::cmp::Ordering::Less => "notification-before-ack",
            std::cmp::Ordering::Equal => "same-frame-sequence",
            std::cmp::Ordering::Greater => "ack-before-notification",
        }
    }
}
