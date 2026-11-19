use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::app_server::discovery::DaemonInfo;
use crate::app_server::transport::ProxyTransport;
use crate::config::AppConfig;

const EVENT_QUEUE_CAPACITY: usize = 256;
const RPC_QUEUE_CAPACITY: usize = 128;
const MAX_RPC_ERROR_TEXT_CHARS: usize = 1024;

#[derive(Clone, Debug)]
pub struct AppServerEvent {
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(super) struct WireObservation {
    pub sequence: u64,
    pub id: Option<String>,
    pub event: Option<AppServerEvent>,
}

#[derive(Clone, Debug)]
pub struct ServerRequestNotice {
    pub method: String,
    pub thread_id: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Incoming {
    Notification(AppServerEvent),
    ServerRequest(ServerRequestNotice),
}

#[derive(Clone, Debug, Eq)]
enum RpcId {
    Number(i64),
    String(String),
}

impl PartialEq for RpcId {
    fn eq(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Number(a),Self::Number(b)) if a == b)
            || matches!((self, other), (Self::String(a),Self::String(b)) if a == b)
    }
}

impl Hash for RpcId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Number(value) => {
                0u8.hash(state);
                value.hash(state);
            }
            Self::String(value) => {
                1u8.hash(state);
                value.hash(state);
            }
        }
    }
}

impl RpcId {
    fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::Number(value) => value.as_i64().map(Self::Number),
            Value::String(value) => Some(Self::String(value.clone())),
            _ => None,
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Number(value) => json!(value),
            Self::String(value) => json!(value),
        }
    }
}

type PendingMap = HashMap<RpcId, oneshot::Sender<std::result::Result<Value, RpcFailure>>>;

#[derive(Debug)]
pub struct RpcFailure {
    pub code: i64,
    pub category: String,
    message: String,
}

impl RpcFailure {
    pub fn is_unmaterialized_thread(&self) -> bool {
        self.code == -32600
            && (self.message.contains("no rollout found for thread id")
                || self.message.contains("not materialized yet"))
    }

    pub fn is_thread_not_loaded(&self) -> bool {
        self.code == -32600 && self.message.starts_with("thread not loaded:")
    }
}

impl std::fmt::Display for RpcFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "App Server rejected the RPC (code {})",
            self.code
        )
    }
}

impl std::error::Error for RpcFailure {}

struct Shared {
    outbound: mpsc::Sender<Message>,
    pending: Mutex<PendingMap>,
    next_rpc_id: AtomicU64,
    generation: String,
    request_timeout: Duration,
    connected: AtomicBool,
    closed: watch::Receiver<bool>,
    close_signal: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct AppServerClient {
    shared: Arc<Shared>,
}

#[derive(Clone, Debug)]
pub struct RpcCommand {
    raw_id: i64,
    pub id: String,
    pub generation: String,
}

impl AppServerClient {
    pub async fn connect(
        daemon: &DaemonInfo,
        config: &AppConfig,
    ) -> Result<(Self, mpsc::Receiver<Incoming>)> {
        let (client, events, _) = Self::connect_inner(daemon, config, false).await?;
        Ok((client, events))
    }

    #[cfg(test)]
    pub(super) async fn connect_with_wire_observer(
        daemon: &DaemonInfo,
        config: &AppConfig,
    ) -> Result<(
        Self,
        mpsc::Receiver<Incoming>,
        mpsc::UnboundedReceiver<WireObservation>,
    )> {
        let (client, events, Some(observations)) =
            Self::connect_inner(daemon, config, true).await?
        else {
            bail!("wire observer was not initialized");
        };
        Ok((client, events, observations))
    }

    async fn connect_inner(
        daemon: &DaemonInfo,
        config: &AppConfig,
        observe_wire: bool,
    ) -> Result<(
        Self,
        mpsc::Receiver<Incoming>,
        Option<mpsc::UnboundedReceiver<WireObservation>>,
    )> {
        let connect_timeout = Duration::from_secs(config.app_server.connect_timeout_seconds);
        let mut transport = ProxyTransport::open(daemon, connect_timeout).await?;
        let websocket = transport.take_websocket()?;
        let (writer, reader) = websocket.split();
        let (outbound, outgoing) = mpsc::channel(RPC_QUEUE_CAPACITY);
        let (incoming, events) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (wire_observer, wire_observations) = if observe_wire {
            let (sender, receiver) = mpsc::unbounded_channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let (closed_tx, closed) = watch::channel(false);
        let shared = Arc::new(Shared {
            outbound,
            pending: Mutex::new(HashMap::new()),
            next_rpc_id: AtomicU64::new(1),
            generation: Uuid::new_v4().to_string(),
            request_timeout: Duration::from_secs(config.app_server.request_timeout_seconds),
            connected: AtomicBool::new(true),
            closed,
            close_signal: closed_tx.clone(),
        });
        tokio::spawn(writer_loop(
            writer,
            outgoing,
            Arc::clone(&shared),
            closed_tx.clone(),
        ));
        tokio::spawn(reader_loop(
            reader,
            incoming,
            Arc::clone(&shared),
            closed_tx,
            wire_observer,
        ));
        // Holding the transport in this spawned guard ties the proxy process to the WebSocket pumps.
        let mut lifetime = shared.closed.clone();
        tokio::spawn(async move {
            let _transport_guard = transport;
            if !*lifetime.borrow() {
                let _ = lifetime.changed().await;
            }
            drop(_transport_guard);
        });
        Ok((Self { shared }, events, wire_observations))
    }

    pub async fn initialize(&self) -> Result<()> {
        self.call(
            "initialize",
            json!({
                "clientInfo": {"name":"discodex","title":"discodex","version":env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi":false}
            }),
        )
        .await
        .context("App Server initialize failed")?;
        self.notify("initialized", json!({})).await
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let command = self.reserve_rpc_id()?;
        self.call_prepared(command, method, params).await
    }

    pub fn reserve_rpc_id(&self) -> Result<RpcCommand> {
        if !self.shared.connected.load(Ordering::Acquire) {
            bail!("App Server connection is closed");
        }
        let raw_id = self.shared.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let raw_id = i64::try_from(raw_id).context("RPC ID space exhausted")?;
        Ok(RpcCommand {
            raw_id,
            id: raw_id.to_string(),
            generation: self.shared.generation.clone(),
        })
    }

    pub async fn call_prepared(
        &self,
        command: RpcCommand,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let id = RpcId::Number(command.raw_id);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .await
            .insert(id.clone(), reply_tx);
        let request = json!({"id":id.to_json(),"method":method,"params":params});
        let text =
            serde_json::to_string(&request).context("could not serialize App Server request")?;
        if self
            .shared
            .outbound
            .send(Message::Text(text.into()))
            .await
            .is_err()
        {
            self.shared.pending.lock().await.remove(&id);
            bail!("App Server writer is closed");
        }
        let response = match timeout(self.shared.request_timeout, reply_rx).await {
            Ok(Ok(Ok(response))) => response,
            Ok(Ok(Err(failure))) => {
                if method == "thread/resume" && failure.is_unmaterialized_thread() {
                    tracing::info!(
                        rpc_method = method,
                        rpc_code = failure.code,
                        rpc_category = %failure.category,
                        rpc_message = %failure.message,
                        "App Server thread has no materialized rollout yet"
                    );
                } else if method == "thread/read" && failure.is_thread_not_loaded() {
                    tracing::info!(
                        rpc_method = method,
                        rpc_code = failure.code,
                        rpc_category = %failure.category,
                        rpc_message = %failure.message,
                        "App Server thread is not loaded"
                    );
                } else if failure.category == "connection_closed" {
                    tracing::warn!(
                        rpc_method = method,
                        rpc_category = %failure.category,
                        rpc_message = %failure.message,
                        "App Server RPC connection closed"
                    );
                } else {
                    tracing::warn!(
                        rpc_method = method,
                        rpc_code = failure.code,
                        rpc_category = %failure.category,
                        rpc_message = %failure.message,
                        "App Server RPC rejected"
                    );
                }
                return Err(anyhow::Error::new(failure)
                    .context(format!("App Server RPC `{method}` failed")));
            }
            Ok(Err(_)) => bail!("App Server connection closed while waiting for `{method}`"),
            Err(_) => {
                self.shared.pending.lock().await.remove(&id);
                bail!("App Server RPC `{method}` timed out; write outcome may be uncertain")
            }
        };
        if response.get("result").is_none() {
            bail!("App Server RPC `{method}` response has no result");
        }
        Ok(response["result"].clone())
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let text = serde_json::to_string(&json!({"method":method,"params":params}))?;
        self.shared
            .outbound
            .send(Message::Text(text.into()))
            .await
            .with_context(|| format!("could not send App Server notification `{method}`"))
    }

    pub async fn list_threads(&self, project_root: &std::path::Path) -> Result<Vec<Value>> {
        let cwd = project_root.to_string_lossy();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut all = Vec::new();
        loop {
            let mut params = json!({
                "archived":false,
                "currentAccountOnly":true,
                "cwd":cwd,
                "limit":100,
                "sourceKinds":["cli","vscode","appServer"],
                "sortKey":"recency_at",
                "sortDirection":"desc"
            });
            if let Some(value) = cursor.as_deref() {
                params["cursor"] = json!(value);
            }
            let page = self.call("thread/list", params).await?;
            let threads = page
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("thread/list response has no data array"))?;
            all.extend(threads.iter().cloned());
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            if cursor.is_none() {
                break;
            }
            if !seen_cursors.insert(cursor.clone().unwrap_or_default()) {
                bail!("thread/list repeated a pagination cursor");
            }
        }
        Ok(all)
    }

    pub async fn read_thread(&self, thread_id: &str) -> Result<Value> {
        self.call(
            "thread/read",
            json!({"threadId":thread_id,"includeTurns":false}),
        )
        .await
    }

    pub async fn close(&self) {
        self.shared.connected.store(false, Ordering::Release);
        if timeout(
            Duration::from_secs(1),
            self.shared.outbound.send(Message::Close(None)),
        )
        .await
        .is_ok()
        {
            let mut closed = self.shared.closed.clone();
            if timeout(Duration::from_secs(2), closed.changed())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = self.shared.close_signal.send(true);
    }

    pub fn generation(&self) -> &str {
        &self.shared.generation
    }

    pub async fn wait_closed(&self) {
        let mut closed = self.shared.closed.clone();
        if *closed.borrow() {
            return;
        }
        let _ = closed.changed().await;
    }

    pub async fn thread_is_in_project(
        &self,
        thread_id: &str,
        project_root: &std::path::Path,
    ) -> Result<bool> {
        let result = match self.read_thread(thread_id).await {
            Ok(result) => result,
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<RpcFailure>()
                        .is_some_and(RpcFailure::is_thread_not_loaded)
                }) =>
            {
                let threads = self.list_threads(project_root).await?;
                return Ok(threads.iter().any(|thread| {
                    thread.get("id").and_then(Value::as_str) == Some(thread_id)
                        && thread
                            .get("cwd")
                            .and_then(Value::as_str)
                            .is_some_and(|cwd| crate::bridge::same_project_path(cwd, project_root))
                }));
            }
            Err(error) => return Err(error),
        };
        let thread = result.get("thread").unwrap_or(&result);
        let cwd = thread.get("cwd").and_then(Value::as_str);
        Ok(cwd.is_some_and(|cwd| crate::bridge::same_project_path(cwd, project_root)))
    }
}

async fn writer_loop(
    mut writer: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
        Message,
    >,
    mut outgoing: mpsc::Receiver<Message>,
    shared: Arc<Shared>,
    closed: watch::Sender<bool>,
) {
    let mut close_rx = shared.closed.clone();
    loop {
        tokio::select! {
            _ = close_rx.changed() => break,
            message = outgoing.recv() => {
                let Some(message) = message else { break; };
                if matches!(message,Message::Close(_)) {
                    let _=writer.send(message).await;
                    let _=writer.close().await;
                    break;
                }
                if writer.send(message).await.is_err() { break; }
            }
        }
    }
    shared.connected.store(false, Ordering::Release);
    fail_pending(&shared, "App Server WebSocket closed").await;
    let _ = closed.send(true);
}

async fn reader_loop(
    mut reader: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    >,
    incoming: mpsc::Sender<Incoming>,
    shared: Arc<Shared>,
    closed: watch::Sender<bool>,
    wire_observer: Option<mpsc::UnboundedSender<WireObservation>>,
) {
    let mut wire_sequence = 0u64;
    while let Some(frame) = reader.next().await {
        let message = match frame {
            Ok(message) => message,
            Err(_) => break,
        };
        match message {
            Message::Text(text) => {
                let value: Value = match serde_json::from_str::<Value>(&text) {
                    Ok(value) if value.is_object() => value,
                    _ => break,
                };
                if let Some(id_value) = value.get("id") {
                    let Some(id) = RpcId::from_json(id_value) else {
                        break;
                    };
                    if let Some(method) = value.get("method").and_then(Value::as_str) {
                        if respond_to_server_request(&shared, &id, method)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let notice = Incoming::ServerRequest(ServerRequestNotice {
                            method: method.to_owned(),
                            thread_id: value
                                .pointer("/params/threadId")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned),
                        });
                        if incoming.try_send(notice).is_err() {
                            break;
                        }
                    } else {
                        wire_sequence = wire_sequence.saturating_add(1);
                        if let Some(observer) = &wire_observer {
                            let _ = observer.send(WireObservation {
                                sequence: wire_sequence,
                                id: value.get("id").and_then(rpc_id_string),
                                event: None,
                            });
                        }
                        let sender = shared.pending.lock().await.remove(&id);
                        if let Some(sender) = sender {
                            let result = if let Some(error) = value.get("error") {
                                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-1);
                                let category = error
                                    .pointer("/data/codexErrorInfo")
                                    .and_then(Value::as_str)
                                    .or_else(|| error.pointer("/data/code").and_then(Value::as_str))
                                    .map(sanitize_rpc_error_text)
                                    .unwrap_or_default();
                                let message = error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .map(sanitize_rpc_error_text)
                                    .unwrap_or_else(|| "(no error message provided)".to_owned());
                                Err(RpcFailure {
                                    code,
                                    category,
                                    message,
                                })
                            } else {
                                Ok(value)
                            };
                            let _ = sender.send(result);
                        }
                    }
                } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                    let event = AppServerEvent {
                        method: method.to_owned(),
                        params: value.get("params").cloned().unwrap_or_else(|| json!({})),
                    };
                    wire_sequence = wire_sequence.saturating_add(1);
                    if let Some(observer) = &wire_observer {
                        let _ = observer.send(WireObservation {
                            sequence: wire_sequence,
                            id: None,
                            event: Some(event.clone()),
                        });
                    }
                    // Backpressure is a reconnect signal; recovery uses the official history API.
                    if incoming.try_send(Incoming::Notification(event)).is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
            Message::Ping(payload) => {
                if shared.outbound.try_send(Message::Pong(payload)).is_err() {
                    break;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => break,
            Message::Binary(_) | Message::Frame(_) => break,
        }
    }
    shared.connected.store(false, Ordering::Release);
    fail_pending(&shared, "App Server WebSocket closed").await;
    let _ = closed.send(true);
}

fn rpc_id_string(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => number.as_i64().map(|value| value.to_string()),
        Value::String(value) => Some(value.clone()),
        _ => None,
    }
}

async fn respond_to_server_request(shared: &Shared, id: &RpcId, method: &str) -> Result<()> {
    let result = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            Some(json!({"decision":"decline"}))
        }
        "mcpServer/elicitation/request" => Some(json!({"action":"decline"})),
        _ => None,
    };
    let response = if let Some(result) = result {
        json!({"id":id.to_json(),"result":result})
    } else {
        json!({"id":id.to_json(),"error":{"code":-32000,"message":"This App Server request is not supported by discodex."}})
    };
    let text = serde_json::to_string(&response)?;
    shared
        .outbound
        .send(Message::Text(text.into()))
        .await
        .context("could not answer an App Server server request")
}

async fn fail_pending(shared: &Shared, _reason: &str) {
    let mut pending = shared.pending.lock().await;
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(RpcFailure {
            code: -1,
            category: "connection_closed".to_owned(),
            message: "App Server connection closed".to_owned(),
        }));
    }
}

fn sanitize_rpc_error_text(value: &str) -> String {
    let mut sanitized = String::new();
    let mut characters = value.chars();
    for character in characters.by_ref().take(MAX_RPC_ERROR_TEXT_CHARS) {
        sanitized.push(if character.is_control() {
            ' '
        } else {
            character
        });
    }
    if characters.next().is_some() {
        sanitized.push('…');
    }
    sanitized.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
pub(crate) async fn mock_rpc_client() -> (
    AppServerClient,
    mpsc::Receiver<Incoming>,
    tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
) {
    use tokio::io::duplex;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let (client_io, server_io) = duplex(16 * 1024);
    let client_ws =
        tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let server_ws =
        tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let (writer, reader) = client_ws.split();
    let (outbound, outgoing) = mpsc::channel(RPC_QUEUE_CAPACITY);
    let (incoming, events) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let (close_signal, closed) = watch::channel(false);
    let shared = Arc::new(Shared {
        outbound,
        pending: Mutex::new(HashMap::new()),
        next_rpc_id: AtomicU64::new(1),
        generation: "mock-generation".into(),
        request_timeout: Duration::from_secs(3),
        connected: AtomicBool::new(true),
        closed,
        close_signal: close_signal.clone(),
    });
    tokio::spawn(writer_loop(
        writer,
        outgoing,
        Arc::clone(&shared),
        close_signal.clone(),
    ));
    tokio::spawn(reader_loop(
        reader,
        incoming,
        Arc::clone(&shared),
        close_signal,
        None,
    ));
    (AppServerClient { shared }, events, server_ws)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::{DuplexStream, duplex};
    use tokio::time::timeout;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::tungstenite::protocol::frame::Frame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};

    async fn fake_client() -> (
        AppServerClient,
        mpsc::Receiver<Incoming>,
        WebSocketStream<DuplexStream>,
    ) {
        fake_client_with_timeout(Duration::from_secs(2)).await
    }

    async fn fake_client_with_timeout(
        request_timeout: Duration,
    ) -> (
        AppServerClient,
        mpsc::Receiver<Incoming>,
        WebSocketStream<DuplexStream>,
    ) {
        let (client_io, server_io) = duplex(16 * 1024);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (writer, reader) = client_ws.split();
        let (outbound, outgoing) = mpsc::channel(RPC_QUEUE_CAPACITY);
        let (incoming, events) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (close_signal, closed) = watch::channel(false);
        let shared = Arc::new(Shared {
            outbound,
            pending: Mutex::new(HashMap::new()),
            next_rpc_id: AtomicU64::new(1),
            generation: "test-generation".into(),
            request_timeout,
            connected: AtomicBool::new(true),
            closed,
            close_signal: close_signal.clone(),
        });
        tokio::spawn(writer_loop(
            writer,
            outgoing,
            Arc::clone(&shared),
            close_signal.clone(),
        ));
        tokio::spawn(reader_loop(
            reader,
            incoming,
            Arc::clone(&shared),
            close_signal,
            None,
        ));
        (AppServerClient { shared }, events, server_ws)
    }

    #[test]
    fn rpc_ids_keep_number_and_string_types_distinct() {
        assert_eq!(RpcId::from_json(&json!(7)), Some(RpcId::Number(7)));
        assert_eq!(
            RpcId::from_json(&json!("7")),
            Some(RpcId::String("7".into()))
        );
        assert_ne!(RpcId::from_json(&json!(7)), RpcId::from_json(&json!("7")));
    }

    #[tokio::test]
    async fn notification_can_arrive_before_its_rpc_response() {
        let (client, mut events, mut server) = fake_client().await;
        let caller = {
            let client = client.clone();
            tokio::spawn(async move { client.call("test/method", json!({})).await })
        };
        let request = timeout(Duration::from_secs(1), server.next())
            .await
            .expect("request timeout")
            .expect("server stream closed")
            .expect("websocket frame")
            .into_text()
            .expect("text request");
        let request: Value = serde_json::from_str(&request).expect("JSON request");
        let id = request.get("id").cloned().expect("request ID");
        let notification =
            json!({"method":"item/started","params":{"threadId":"thread-1"}}).to_string();
        let split_at = notification.len() / 2;
        server
            .send(Message::Frame(Frame::message(
                notification.as_bytes()[..split_at].to_vec(),
                OpCode::Data(Data::Text),
                false,
            )))
            .await
            .expect("send first notification frame");
        server
            .send(Message::Frame(Frame::message(
                notification.as_bytes()[split_at..].to_vec(),
                OpCode::Data(Data::Continue),
                true,
            )))
            .await
            .expect("send final notification frame");
        server
            .send(Message::Text(
                json!({"id":id,"result":{"accepted":true}})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send response");

        let event = timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("notification timeout")
            .expect("event stream closed");
        assert!(matches!(
            event,
            Incoming::Notification(AppServerEvent { method, .. }) if method == "item/started"
        ));
        assert_eq!(
            caller.await.expect("RPC task").expect("RPC response"),
            json!({"accepted":true})
        );
        client.close().await;
    }

    #[tokio::test]
    async fn peer_close_settles_an_inflight_rpc() {
        let (client, _events, mut server) = fake_client().await;
        let caller = {
            let client = client.clone();
            tokio::spawn(async move { client.call("test/method", json!({})).await })
        };
        timeout(Duration::from_secs(1), server.next())
            .await
            .expect("request timeout")
            .expect("server stream closed")
            .expect("websocket frame");
        server
            .send(Message::Close(None))
            .await
            .expect("send close frame");

        let result = timeout(Duration::from_secs(1), caller)
            .await
            .expect("inflight RPC was not settled")
            .expect("RPC task");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn rpc_timeout_reports_an_uncertain_write_outcome() {
        let (client, _events, mut server) =
            fake_client_with_timeout(Duration::from_millis(30)).await;
        let caller = {
            let client = client.clone();
            tokio::spawn(async move { client.call("test/method", json!({})).await })
        };
        timeout(Duration::from_secs(1), server.next())
            .await
            .expect("request timeout")
            .expect("server stream closed")
            .expect("websocket frame");

        let error = timeout(Duration::from_secs(1), caller)
            .await
            .expect("RPC timeout was not enforced")
            .expect("RPC task")
            .expect_err("RPC without a response must time out");
        assert!(error.to_string().contains("write outcome may be uncertain"));
        drop(server);
        client.close().await;
    }

    #[tokio::test]
    async fn ping_gets_a_pong_and_server_requests_preserve_string_ids() {
        let (client, mut events, mut server) = fake_client().await;
        server
            .send(Message::Ping(vec![1, 2, 3].into()))
            .await
            .expect("send ping");
        let pong = timeout(Duration::from_secs(1), server.next())
            .await
            .expect("pong timeout")
            .expect("server stream closed")
            .expect("websocket frame");
        assert!(matches!(pong, Message::Pong(payload) if payload.as_ref() == [1, 2, 3]));

        server
            .send(Message::Text(
                json!({"id":"server-request-7","method":"mcpServer/elicitation/request","params":{"threadId":"thread-1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send server request");
        let response = timeout(Duration::from_secs(1), async {
            loop {
                let message = server
                    .next()
                    .await
                    .expect("server stream closed")
                    .expect("websocket frame");
                if let Message::Text(text) = message {
                    break text;
                }
            }
        })
        .await
        .expect("server response timeout");
        let response: Value = serde_json::from_str(&response).expect("JSON response");
        assert_eq!(response.get("id"), Some(&json!("server-request-7")));
        assert_eq!(response.pointer("/result/action"), Some(&json!("decline")));
        assert!(matches!(
            events.recv().await,
            Some(Incoming::ServerRequest(ServerRequestNotice { method, .. }))
                if method == "mcpServer/elicitation/request"
        ));
        client.close().await;
    }
}
