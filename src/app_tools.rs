use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
#[cfg(feature = "probe")]
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(feature = "probe")]
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(feature = "probe")]
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::config::AppConfig;
#[cfg(feature = "probe")]
use crate::config::ResolvedPaths;
use crate::history;

const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const STATUS_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_BUSY: i32 = 231;
const MAX_THREAD_HISTORY_PAGES: usize = 10_000;
const DISCORD_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const APP_TOOLS_VALIDATION_BUNDLE: &str = "26.1106.51428";
const APP_TOOLS_VALIDATION_DATE: &str = "2026-11-14";
const REQUIRED_TOOLS: [&str; 5] = [
    "list_projects",
    "list_threads",
    "read_thread",
    "send_message_to_thread",
    "create_thread",
];

#[derive(Debug, Deserialize)]
struct ToolCatalog {
    tools: Vec<ToolDefinition>,
}

#[derive(Debug, Deserialize)]
struct ToolDefinition {
    name: String,
    namespace: String,
    #[serde(rename = "inputSchema", default)]
    input_schema: Value,
}

#[derive(Debug, Deserialize)]
struct RpcResponse {
    jsonrpc: String,
    id: Value,
    result: Option<Value>,
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    code: i64,
    #[allow(dead_code)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct NativeToolResult {
    success: bool,
    #[serde(rename = "contentItems", default)]
    content_items: Vec<NativeContentItem>,
}

#[derive(Debug, Deserialize)]
struct NativeContentItem {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

struct DesktopClient {
    config_path: PathBuf,
    pipe_path: String,
    caller_thread_id: String,
    caller_host_id: Option<String>,
    pipe: Option<NamedPipeClient>,
    decoder: FrameDecoder,
    request_id: u64,
    namespaces: HashMap<String, String>,
}

/// A serialized, reconnecting App Tools client shared by Discord event handlers.
#[derive(Clone)]
pub struct AppToolsClient {
    inner: Arc<AsyncMutex<DesktopClient>>,
}

#[derive(Clone, Debug)]
pub struct AppToolsCallTrace {
    pub call_id: String,
    pub caller_turn_id: String,
}

#[derive(Debug)]
struct BeforeSendError(String);

impl std::fmt::Display for BeforeSendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "App Tools call was not sent: {}", self.0)
    }
}

impl std::error::Error for BeforeSendError {}

pub fn is_before_send_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<BeforeSendError>().is_some())
}

fn before_send_error(error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(BeforeSendError(format!("{error:#}")))
}

fn thread_status_arguments(thread_id: &str, host_id: Option<&str>) -> Value {
    let mut arguments = json!({
        "threadId": thread_id,
        "turnLimit": 1,
        "maxOutputCharsPerItem": 100,
        "includeOutputs": false,
    });
    if let Some(host_id) = host_id {
        arguments["hostId"] = Value::String(host_id.to_owned());
    }
    arguments
}

#[derive(Default)]
struct ThreadHistoryCollector {
    threads: Vec<Value>,
    thread_ids: HashSet<String>,
    cursors: HashSet<String>,
    pages: usize,
}

impl ThreadHistoryCollector {
    fn append_page(&mut self, page: Value) -> Result<Option<String>> {
        let threads = page
            .get("threads")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("App Tools history page has no threads array"))?;
        self.pages += 1;
        for thread in threads {
            let thread_id = thread
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow!("App Tools history page has a thread without an ID"))?;
            if self.thread_ids.insert(thread_id.to_owned()) {
                let mut summary = Map::new();
                for field in ["id", "cwd", "hostId", "title", "status"] {
                    if let Some(value) = thread.get(field).filter(|value| value.is_string()) {
                        summary.insert(field.to_owned(), value.clone());
                    }
                }
                self.threads.push(Value::Object(summary));
            }
        }
        let cursor = match page.get("nextCursor") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::String(cursor)) if cursor.is_empty() => return Ok(None),
            Some(Value::String(cursor)) => cursor,
            Some(_) => bail!("App Tools history page has an invalid nextCursor"),
        };
        if !self.cursors.insert(cursor.to_owned()) {
            bail!("App Tools history pagination repeated a cursor");
        }
        Ok(Some(cursor.to_owned()))
    }
}

impl AppToolsClient {
    pub fn new(config: &AppConfig, config_path: &Path) -> Self {
        Self {
            inner: Arc::new(AsyncMutex::new(DesktopClient::new(config, config_path))),
        }
    }

    pub async fn validate_catalog(&self) -> Result<()> {
        let mut client = self.inner.lock().await;
        let tools = client.list_tools().await?;
        check_catalog(&tools)
    }

    pub async fn list_threads(&self) -> Result<Value> {
        self.list_threads_with_host()
            .await
            .map(|(listing, _)| listing)
    }

    pub async fn list_threads_with_host(&self) -> Result<(Value, Option<String>)> {
        let mut collector = ThreadHistoryCollector::default();
        let mut cursor: Option<String> = None;
        let (mut arguments, history_host_id) = {
            let mut client = self.inner.lock().await;
            client
                .connect()
                .await
                .context("could not connect before reading App Tools session history")?;
            let mut arguments = json!({
                "mode": "history",
                "source": "codex",
                "archived": false,
                "limit": 50,
            });
            let history_host_id = client
                .caller_host_id
                .as_deref()
                .filter(|host_id| !host_id.trim().is_empty())
                .map(ToOwned::to_owned);
            if let Some(host_id) = history_host_id.as_deref() {
                arguments["hostId"] = Value::String(host_id.to_owned());
            }
            (arguments, history_host_id)
        };

        for _ in 0..MAX_THREAD_HISTORY_PAGES {
            if let Some(cursor) = cursor.as_deref() {
                arguments["cursor"] = Value::String(cursor.to_owned());
            } else if let Some(object) = arguments.as_object_mut() {
                object.remove("cursor");
            }
            let page = {
                let mut client = self.inner.lock().await;
                client
                    .call_tool("list_threads", arguments.clone())
                    .await
                    .context("could not read a page of App Tools session history")?
            };
            cursor = collector.append_page(page)?;
            if cursor.is_none() {
                return Ok((
                    json!({
                        "threads": collector.threads,
                        "historyPages": collector.pages,
                    }),
                    history_host_id,
                ));
            }
        }
        bail!(
            "App Tools session history exceeded the {}-page safety limit",
            MAX_THREAD_HISTORY_PAGES
        )
    }

    pub async fn list_recent_threads(&self, limit: usize) -> Result<Value> {
        if !(1..=50).contains(&limit) {
            bail!("recent App Tools thread limit must be between 1 and 50");
        }
        self.inner
            .lock()
            .await
            .call_tool("list_threads", json!({ "mode": "recent", "limit": limit }))
            .await
    }

    pub async fn list_projects(&self) -> Result<Value> {
        self.inner
            .lock()
            .await
            .call_tool("list_projects", json!({}))
            .await
    }

    pub async fn read_thread_status(
        &self,
        thread_id: &str,
        host_id: Option<&str>,
    ) -> Result<Option<Value>> {
        let arguments = thread_status_arguments(thread_id, host_id);
        let mut client = match self.inner.try_lock() {
            Ok(client) => client,
            Err(_) => return Ok(None),
        };
        client
            .call_tool_with_timeout("read_thread", arguments, STATUS_REQUEST_TIMEOUT)
            .await
            .map(Some)
    }

    pub async fn read_thread_status_from_caller(&self, thread_id: &str) -> Result<Option<Value>> {
        let mut client = match self.inner.try_lock() {
            Ok(client) => client,
            Err(_) => return Ok(None),
        };
        client
            .connect()
            .await
            .context("could not connect before reading the caller host's thread status")?;
        let host_id = client
            .caller_host_id
            .clone()
            .filter(|host_id| !host_id.trim().is_empty());
        let arguments = thread_status_arguments(thread_id, host_id.as_deref());
        client
            .call_tool_with_timeout(
                "read_thread",
                arguments,
                STATUS_REQUEST_TIMEOUT,
            )
            .await
            .map(Some)
    }

    pub async fn send_message<F, Fut>(
        &self,
        thread_id: &str,
        host_id: Option<&str>,
        prompt: &str,
        before_send: F,
    ) -> Result<Value>
    where
        F: FnOnce(AppToolsCallTrace) -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        let mut arguments = json!({ "threadId": thread_id, "prompt": prompt });
        if let Some(host_id) = host_id {
            arguments["hostId"] = Value::String(host_id.to_owned());
        }
        self.inner
            .lock()
            .await
            .call_tool_with_trace("send_message_to_thread", arguments, before_send)
            .await
    }

    pub async fn create_thread<F, Fut>(&self, arguments: Value, before_send: F) -> Result<Value>
    where
        F: FnOnce(AppToolsCallTrace) -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        self.inner
            .lock()
            .await
            .call_tool_with_trace("create_thread", arguments, before_send)
            .await
    }
}

#[derive(Default)]
struct FrameDecoder {
    buffered: Vec<u8>,
    frames: VecDeque<Vec<u8>>,
}

impl DesktopClient {
    fn new(config: &AppConfig, config_path: &Path) -> Self {
        Self {
            config_path: config_path.to_path_buf(),
            pipe_path: config.desktop.app_tools_pipe_path.clone(),
            caller_thread_id: config.desktop.caller_thread_id.clone(),
            caller_host_id: config.desktop.caller_host_id.clone(),
            pipe: None,
            decoder: FrameDecoder::default(),
            request_id: 0,
            namespaces: HashMap::new(),
        }
    }

    async fn connect(&mut self) -> Result<()> {
        if self.pipe.is_some() {
            return Ok(());
        }

        // Re-read the sole source of connection settings whenever a new connection is made.
        let config = AppConfig::load(&self.config_path)
            .context("could not reload settings before reconnecting to ChatGPT Desktop")?;
        config.validate_app_context()?;
        self.pipe_path = config.desktop.app_tools_pipe_path;
        self.caller_thread_id = config.desktop.caller_thread_id;
        self.caller_host_id = config.desktop.caller_host_id;

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            match ClientOptions::new().open(self.pipe_path.as_str()) {
                Ok(pipe) => {
                    self.pipe = Some(pipe);
                    self.decoder = FrameDecoder::default();
                    return Ok(());
                }
                Err(error)
                    if error.raw_os_error() == Some(PIPE_BUSY) && Instant::now() < deadline =>
                {
                    sleep(Duration::from_millis(50)).await;
                }
                Err(error) => {
                    let kind = error.kind();
                    let code = error.raw_os_error();
                    bail!(
                        "could not connect to the configured ChatGPT Desktop App Tools pipe (kind={kind:?}, os_code={code:?})"
                    );
                }
            }
        }
    }

    async fn list_tools(&mut self) -> Result<Vec<ToolDefinition>> {
        self.list_tools_with_timeout(REQUEST_TIMEOUT).await
    }

    async fn list_tools_with_timeout(
        &mut self,
        request_timeout: Duration,
    ) -> Result<Vec<ToolDefinition>> {
        let id = self.next_request_id()?;
        let result = self
            .exchange_with_timeout(
                id,
                "tools/list",
                json!({ "threadStartKind": "all" }),
                request_timeout,
            )
            .await?;
        let catalog: ToolCatalog = serde_json::from_value(result)
            .context("ChatGPT Desktop returned an incompatible tools/list response")?;
        self.namespaces = catalog
            .tools
            .iter()
            .map(|tool| (tool.name.clone(), tool.namespace.clone()))
            .collect();
        Ok(catalog.tools)
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool_with_trace(name, arguments, |_| async { Ok(()) })
            .await
    }

    async fn call_tool_with_timeout(
        &mut self,
        name: &str,
        arguments: Value,
        request_timeout: Duration,
    ) -> Result<Value> {
        self.call_tool_with_trace_timeout(
            name,
            arguments,
            |_| async { Ok(()) },
            request_timeout,
        )
        .await
    }

    async fn call_tool_with_trace<F, Fut>(
        &mut self,
        name: &str,
        arguments: Value,
        before_send: F,
    ) -> Result<Value>
    where
        F: FnOnce(AppToolsCallTrace) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        self.call_tool_with_trace_timeout(name, arguments, before_send, REQUEST_TIMEOUT)
            .await
    }

    async fn call_tool_with_trace_timeout<F, Fut>(
        &mut self,
        name: &str,
        arguments: Value,
        before_send: F,
        request_timeout: Duration,
    ) -> Result<Value>
    where
        F: FnOnce(AppToolsCallTrace) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        if !self.namespaces.contains_key(name) {
            self.list_tools_with_timeout(request_timeout)
                .await
                .map_err(before_send_error)?;
        }
        let namespace = self
            .namespaces
            .get(name)
            .cloned()
            .ok_or_else(|| {
                before_send_error(anyhow!("the app did not advertise required tool {name}"))
            })?;
        self.connect().await.map_err(before_send_error)?;
        let id = self.next_request_id().map_err(before_send_error)?;
        let call_id = format!("mcp-call-{}", Uuid::new_v4());
        let caller_turn_id = format!("mcp-turn-{id}");
        let mut envelope = Map::new();
        envelope.insert("arguments".to_owned(), arguments);
        envelope.insert("callerSource".to_owned(), Value::String("codex".to_owned()));
        envelope.insert("callId".to_owned(), Value::String(call_id.clone()));
        if let Some(host_id) = self
            .caller_host_id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
        {
            envelope.insert("hostId".to_owned(), Value::String(host_id.clone()));
        }
        envelope.insert("namespace".to_owned(), Value::String(namespace));
        envelope.insert(
            "threadId".to_owned(),
            Value::String(self.caller_thread_id.clone()),
        );
        envelope.insert("tool".to_owned(), Value::String(name.to_owned()));
        envelope.insert(
            "turnId".to_owned(),
            Value::String(caller_turn_id.clone()),
        );

        let frame = encode_frame(&json!({
            "id": id,
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": Value::Object(envelope),
        }))
        .map_err(before_send_error)?;
        before_send(AppToolsCallTrace {
            call_id,
            caller_turn_id,
        })
        .await
        .map_err(before_send_error)?;

        let raw = self
            .exchange_frame_with_timeout(id, "tools/call", frame, request_timeout)
            .await?;
        let response: NativeToolResult = serde_json::from_value(raw)
            .with_context(|| format!("ChatGPT Desktop returned an incompatible {name} response"))?;
        if !response.success {
            bail!("ChatGPT Desktop reported that the {name} tool call failed");
        }
        let result = content_to_value(response.content_items)?;
        Ok(result)
    }

    fn next_request_id(&mut self) -> Result<u64> {
        self.request_id = self
            .request_id
            .checked_add(1)
            .ok_or_else(|| anyhow!("App Tools request ID space was exhausted"))?;
        Ok(self.request_id)
    }

    async fn exchange(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.exchange_with_timeout(id, method, params, REQUEST_TIMEOUT)
            .await
    }

    async fn exchange_with_timeout(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<Value> {
        let request = json!({
            "id": id,
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let frame = encode_frame(&request)?;
        self.exchange_frame_with_timeout(id, method, frame, request_timeout)
            .await
    }

    async fn exchange_frame_with_timeout(
        &mut self,
        id: u64,
        method: &str,
        frame: Vec<u8>,
        request_timeout: Duration,
    ) -> Result<Value> {
        let result =
            request_with_timeout(method, request_timeout, self.exchange_inner(id, frame)).await;
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    async fn exchange_inner(&mut self, id: u64, frame: Vec<u8>) -> Result<Value> {
        self.connect().await?;
        let pipe = self
            .pipe
            .as_mut()
            .ok_or_else(|| anyhow!("App Tools pipe is disconnected"))?;
        pipe.write_all(&frame)
            .await
            .context("could not write the App Tools request frame")?;
        pipe.flush()
            .await
            .context("could not flush the App Tools request frame")?;

        let response_payload = read_frame(pipe, &mut self.decoder).await?;
        parse_rpc_response(&response_payload, id)
    }

    fn disconnect(&mut self) {
        self.pipe = None;
        self.decoder = FrameDecoder::default();
        self.namespaces.clear();
    }
}

pub async fn doctor(config: &AppConfig, config_path: &Path) -> Result<()> {
    let paths = config.resolved(config_path)?;
    let pipe_configured = !config.desktop.app_tools_pipe_path.trim().is_empty();
    let caller_thread_configured = !config.desktop.caller_thread_id.trim().is_empty();
    println!("Settings: {}", config_path.display());
    println!("Project root: {}", paths.project_root.display());
    println!("Data directory: {}", paths.data_dir.display());
    println!("Codex home: {}", paths.codex_home.display());
    println!("App Tools pipe path configured: {pipe_configured}");
    println!("App Tools caller thread ID configured: {caller_thread_configured}");
    println!(
        "App Tools live validation baseline: bundle {}, date {}",
        APP_TOOLS_VALIDATION_BUNDLE, APP_TOOLS_VALIDATION_DATE
    );
    println!(
        "App Tools current bundle version: not exposed by the native pipe; compare catalog and schema with the recorded baseline"
    );
    println!(
        "Desktop start context: same Windows user session with app-provided pipe and executor-thread metadata"
    );
    println!(
        "Discord token configured: {}",
        !config.discord.token.trim().is_empty()
    );
    let project_directory_exists = paths.project_root.is_dir();
    println!("Project directory exists: {project_directory_exists}");

    let schema = history::inspect_schema(&paths.codex_home);
    println!(
        "App state database read-only: {}",
        schema.state_database_readable
    );
    println!(
        "App history database read-only: {}",
        schema.history_database_readable
    );
    println!(
        "App history schema: turns={}, items={}",
        schema.turn_table_present, schema.item_table_present
    );
    let history_observer_ready = schema.history_database_readable
        && schema.turn_table_present
        && schema.item_table_present;
    println!("App history observer schema supported: {history_observer_ready}");

    if !pipe_configured || !caller_thread_configured {
        println!("App Tools live checks: skipped (connection context is incomplete)");
        println!("App project registration: not checked (App Tools connection context is incomplete)");
        println!("Actual caller thread is readable: not checked");
        let discord_ready = check_discord_read_only(config).await;
        let mut failures = Vec::new();
        if !pipe_configured {
            failures.push("desktop.app_tools_pipe_path is empty");
        }
        if !caller_thread_configured {
            failures.push("desktop.caller_thread_id is empty");
        }
        if !discord_ready {
            failures.push("Discord read-only checks failed");
        }
        if !history_observer_ready {
            failures.push("app history database or required tables are unavailable");
        }
        if !project_directory_exists {
            failures.push("configured project directory does not exist");
        }
        bail!("doctor checks are incomplete: {}", failures.join("; "));
    }

    let mut client = DesktopClient::new(config, config_path);
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;
    println!("App Tools native pipe: connected");
    println!(
        "App Tools catalog: {} tools; threadStartKind=all",
        tools.len()
    );
    if let Some(create_thread) = tools.iter().find(|tool| tool.name == "create_thread") {
        let mut fields = create_thread
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        fields.sort();
        println!(
            "App Tools create_thread schema fields: {}",
            fields.join(", ")
        );
        let mut required = create_thread
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|fields| {
                fields
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        required.sort();
        println!(
            "App Tools create_thread required fields: {}",
            required.join(", ")
        );
    } else {
        println!("App Tools create_thread tool: unavailable");
    }
    if let Some(list_threads) = tools.iter().find(|tool| tool.name == "list_threads") {
        let properties = list_threads
            .input_schema
            .get("properties")
            .and_then(Value::as_object);
        let mut fields = properties
            .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        fields.sort();
        println!(
            "App Tools list_threads schema fields: {}",
            fields.join(", ")
        );
        for field in [
            "limit",
            "cursor",
            "offset",
            "pageToken",
            "mode",
            "source",
            "archived",
            "hostId",
        ] {
            if let Some(schema) = properties.and_then(|properties| properties.get(field)) {
                println!(
                    "App Tools list_threads {field} schema: {}",
                    serde_json::to_string(schema).unwrap_or_else(|_| "unavailable".to_owned())
                );
            }
        }
    } else {
        println!("App Tools list_threads tool: unavailable");
    }

    let history_client = AppToolsClient::new(config, config_path);
    let history_listing = tokio::spawn(async move { history_client.list_threads().await })
        .await
        .context("App Tools history listing task failed")??;
    let history_pages = history_listing
        .get("historyPages")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let history_threads = history_listing
        .get("threads")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("App Tools history listing has no threads array"))?;
    let projects = client.call_tool("list_projects", json!({})).await?;
    let threads = client
        .call_tool("list_threads", json!({ "limit": 20 }))
        .await?;
    let current = client
        .call_tool(
            "read_thread",
            json!({
                "threadId": config.desktop.caller_thread_id,
                "turnLimit": 1,
                "maxOutputCharsPerItem": 200,
                "includeOutputs": false,
            }),
        )
        .await?;

    let caller_read_ok = current.pointer("/thread/id").and_then(Value::as_str)
        == Some(config.desktop.caller_thread_id.as_str());
    let project_registered = contains_normalized_path(&projects, &paths.project_root);
    let thread_count = threads
        .get("threads")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut listing_metadata = threads
        .as_object()
        .map(|object| {
            object
                .keys()
                .filter(|key| key.as_str() != "threads")
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    listing_metadata.sort();
    let project_thread_count = threads
        .get("threads")
        .and_then(Value::as_array)
        .map(|threads| {
            threads
                .iter()
                .filter(|thread| {
                    thread
                        .get("cwd")
                        .and_then(Value::as_str)
                        .is_some_and(|cwd| {
                            normalize_windows_path(cwd)
                                == normalize_windows_path(&paths.project_root.to_string_lossy())
                        })
                })
                .count()
        })
        .unwrap_or_default();
    if let Some(first_thread) = threads
        .get("threads")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(Value::as_object)
    {
        let mut fields = first_thread.keys().cloned().collect::<Vec<_>>();
        fields.sort();
        println!("App Tools thread summary fields: {}", fields.join(", "));
    }
    println!("App project registration matches configured root: {project_registered}");
    println!("App Tools returned thread summaries: {thread_count}");
    println!(
        "App Tools list_threads pagination metadata fields: {}",
        listing_metadata.join(", ")
    );
    println!("App Tools Codex history pages: {history_pages}");
    println!(
        "App Tools Codex history thread summaries: {}",
        history_threads.len()
    );
    println!(
        "App Tools Codex history summaries matching configured project cwd: {}",
        history_threads
            .iter()
            .filter(|thread| {
                thread
                    .get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|cwd| {
                        normalize_windows_path(cwd)
                            == normalize_windows_path(&paths.project_root.to_string_lossy())
                    })
            })
            .count()
    );
    println!("App Tools summaries matching configured project cwd: {project_thread_count}");
    println!("Actual caller thread is readable: {caller_read_ok}");
    println!(
        "Desktop target-session Full Access: not exposed by the read-only App Tools interface; verify in ChatGPT Desktop"
    );

    let discord_ready = check_discord_read_only(config).await;
    let mut failures = Vec::new();
    if !caller_read_ok {
        failures.push("read_thread did not return the configured executor caller thread");
    }
    if !discord_ready {
        failures.push("Discord read-only checks failed");
    }
    if !history_observer_ready {
        failures.push("app history database or required thread_turns/thread_items tables are unavailable");
    }
    if !project_directory_exists {
        failures.push("configured project directory does not exist");
    }
    if !project_registered {
        failures.push("configured project root is not registered in ChatGPT Desktop");
    }
    if !failures.is_empty() {
        bail!("doctor checks failed: {}", failures.join("; "));
    }
    Ok(())
}

async fn check_discord_read_only(config: &AppConfig) -> bool {
    let token = config.discord.token.trim();
    if token.is_empty() {
        println!("Discord bot authentication: skipped (token is empty)");
        return false;
    }

    let http = serenity::http::Http::new(token);
    let bot_user = match timeout(DISCORD_CHECK_TIMEOUT, http.get_current_user()).await {
        Ok(Ok(user)) if user.bot => {
            println!("Discord bot authentication: passed");
            Some(user)
        }
        Ok(Ok(_)) => {
            println!("Discord bot authentication: failed (token is not a bot token)");
            None
        }
        Ok(Err(error)) => {
            println!(
                "Discord bot authentication: failed ({})",
                discord_error_summary(&error)
            );
            None
        }
        Err(_) => {
            println!("Discord bot authentication: failed (request timed out)");
            None
        }
    };
    let Some(bot_user) = bot_user else {
        println!("Discord allowed channel access: skipped (bot authentication failed)");
        println!("Discord Gateway intents: not verified by read-only HTTP checks");
        return false;
    };

    let mut healthy = true;
    match timeout(DISCORD_CHECK_TIMEOUT, http.get_bot_gateway()).await {
        Ok(Ok(gateway)) => println!(
            "Discord bot Gateway endpoint: passed; recommended shards={}, session starts remaining={}/{}",
            gateway.shards,
            gateway.session_start_limit.remaining,
            gateway.session_start_limit.total
        ),
        Ok(Err(error)) => {
            healthy = false;
            println!(
                "Discord bot Gateway endpoint: failed ({})",
                discord_error_summary(&error)
            );
        }
        Err(_) => {
            healthy = false;
            println!("Discord bot Gateway endpoint: failed (request timed out)");
        }
    }

    if config.discord.allowed_channel_ids.is_empty()
        && config.discord.allowed_dm_user_ids.is_empty()
    {
        healthy = false;
        println!("Discord allowed recipients: none configured");
    }

    if config.discord.allowed_channel_ids.is_empty() {
        println!("Discord allowed guild channels: none configured");
    } else {
        for configured_id in &config.discord.allowed_channel_ids {
            let channel_id = match configured_id.parse::<u64>() {
                Ok(channel_id) => serenity::model::id::ChannelId::new(channel_id),
                Err(_) => {
                    healthy = false;
                    println!("Discord allowed channel entry: invalid unsigned ID");
                    continue;
                }
            };

            match timeout(DISCORD_CHECK_TIMEOUT, http.get_channel(channel_id)).await {
                Ok(Ok(serenity::model::channel::Channel::Guild(channel))) => {
                    match effective_channel_permissions(&http, &channel, bot_user.id).await {
                        Ok(permissions) => {
                            let missing = missing_channel_permissions(channel.kind, permissions);
                            if missing.is_empty() {
                                println!(
                                    "Discord allowed channel {}: visible; send and file-upload permissions passed (type={:?})",
                                    channel.id.get(),
                                    channel.kind
                                );
                            } else {
                                healthy = false;
                                println!(
                                    "Discord allowed channel {}: missing required permissions [{}] (type={:?})",
                                    channel.id.get(),
                                    missing.join(", "),
                                    channel.kind
                                );
                            }
                        }
                        Err(reason) => {
                            healthy = false;
                            println!(
                                "Discord allowed channel {}: effective send permissions could not be checked ({reason})",
                                channel.id.get()
                            );
                        }
                    }
                }
                Ok(Ok(serenity::model::channel::Channel::Private(_))) => {
                    healthy = false;
                    println!(
                        "Discord allowed channel {}: points to a private channel; configure the recipient under allowed_dm_user_ids",
                        channel_id.get()
                    );
                }
                Ok(Ok(_)) => {
                    healthy = false;
                    println!(
                        "Discord allowed channel {}: unsupported channel response",
                        channel_id.get()
                    );
                }
                Ok(Err(error)) => {
                    healthy = false;
                    println!(
                        "Discord allowed channel {}: inaccessible ({})",
                        channel_id.get(),
                        discord_error_summary(&error)
                    );
                }
                Err(_) => {
                    healthy = false;
                    println!(
                        "Discord allowed channel {}: inaccessible (request timed out)",
                        channel_id.get()
                    );
                }
            }
        }
    }

    println!(
        "Discord allowed DM recipients configured: {}; DM access is not tested because the check does not open a DM or send a message",
        config.discord.allowed_dm_user_ids.len()
    );
    if config
        .discord
        .allowed_dm_user_ids
        .iter()
        .any(|id| id.parse::<u64>().is_err())
    {
        healthy = false;
        println!("Discord allowed DM recipients: one or more entries are invalid unsigned IDs");
    }
    println!(
        "Discord Gateway intents required by run: GUILDS, GUILD_MESSAGES, DIRECT_MESSAGES, MESSAGE_CONTENT"
    );
    println!(
        "Discord MESSAGE_CONTENT privileged-intent setting: cannot be verified by this read-only check; Gateway Identify was not attempted"
    );
    healthy
}

async fn effective_channel_permissions(
    http: &serenity::http::Http,
    channel: &serenity::model::channel::GuildChannel,
    bot_user_id: serenity::model::id::UserId,
) -> std::result::Result<serenity::model::permissions::Permissions, String> {
    let guild_id = channel.guild_id;
    match timeout(DISCORD_CHECK_TIMEOUT, async {
        let guild = http.get_guild(guild_id).await?;
        let member = http.get_member(guild_id, bot_user_id).await?;
        Ok::<_, serenity::Error>((guild, member))
    })
    .await
    {
        Err(_) => Err("request timed out".to_owned()),
        Ok(Err(error)) => Err(discord_error_summary(&error)),
        Ok(Ok((guild, member))) => Ok(guild.user_permissions_in(channel, &member)),
    }
}

fn missing_channel_permissions(
    channel_type: serenity::model::channel::ChannelType,
    permissions: serenity::model::permissions::Permissions,
) -> Vec<&'static str> {
    use serenity::model::channel::ChannelType;
    use serenity::model::permissions::Permissions;

    let send_permission = match channel_type {
        ChannelType::NewsThread | ChannelType::PublicThread | ChannelType::PrivateThread => {
            Permissions::SEND_MESSAGES_IN_THREADS
        }
        _ => Permissions::SEND_MESSAGES,
    };
    let send_name = if send_permission == Permissions::SEND_MESSAGES_IN_THREADS {
        "SEND_MESSAGES_IN_THREADS"
    } else {
        "SEND_MESSAGES"
    };
    let mut missing = Vec::new();
    if !permissions.contains(Permissions::VIEW_CHANNEL) {
        missing.push("VIEW_CHANNEL");
    }
    if !permissions.contains(send_permission) {
        missing.push(send_name);
    }
    if !permissions.contains(Permissions::ATTACH_FILES) {
        missing.push("ATTACH_FILES");
    }
    missing
}

fn discord_error_summary(error: &serenity::Error) -> String {
    match error {
        serenity::Error::Http(error) => match error.status_code().map(|status| status.as_u16()) {
            Some(401) => "HTTP 401 (Discord rejected bot authentication)".to_owned(),
            Some(403) => "HTTP 403 (bot lacks access)".to_owned(),
            Some(404) => "HTTP 404 (resource is missing or hidden from the bot)".to_owned(),
            Some(429) => "HTTP 429 (Discord rate limit)".to_owned(),
            Some(status) => format!("HTTP {status}"),
            None => "HTTP request failed".to_owned(),
        },
        serenity::Error::Json(_) => "Discord response could not be decoded".to_owned(),
        _ => "Discord request failed".to_owned(),
    }
}

#[cfg(feature = "probe")]
pub async fn probe_echo(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let fixture_path = paths.project_root.join("tests/evidence/test-session.json");
    let fixture_text = fs::read_to_string(&fixture_path).with_context(|| {
        format!(
            "could not read approved test-session fixture at {}",
            fixture_path.display()
        )
    })?;
    let fixture: Value = serde_json::from_str(&fixture_text)
        .context("approved test-session fixture is invalid JSON")?;
    let target_thread_id = required_string(&fixture, "threadId")?;
    let expected_cwd = required_string(&fixture, "cwd")?;
    let target_host_id = fixture.get("hostId").and_then(Value::as_str);
    if target_thread_id == config.desktop.caller_thread_id {
        bail!("the approved test session must be separate from the caller thread");
    }

    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let mut client = DesktopClient::new(config, config_path);
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;

    let listing = client
        .call_tool("list_threads", json!({ "limit": 50 }))
        .await?;
    let target = listing
        .get("threads")
        .and_then(Value::as_array)
        .and_then(|threads| {
            threads
                .iter()
                .find(|thread| thread.get("id").and_then(Value::as_str) == Some(target_thread_id))
        })
        .ok_or_else(|| anyhow!("the app did not return the approved test session"))?;
    let app_cwd = target
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if normalize_windows_path(app_cwd) != normalize_windows_path(expected_cwd) {
        bail!("the approved test session workspace does not match its fixture");
    }
    let initial_status = target
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !matches!(initial_status, "idle" | "notLoaded") {
        bail!("the approved test session must be idle before the echo probe");
    }
    let target_host_id = target
        .get("hostId")
        .and_then(Value::as_str)
        .or(target_host_id);
    let baseline = history::max_rollout_ordinal(&history_path, target_thread_id)?;

    let marker = format!(
        "DISCODEX_RUST_PONG_{}",
        &Uuid::new_v4().simple().to_string()[..12]
    );
    let prompt = format!(
        "사용자가 승인한 discodex Rust 직접 연결 테스트입니다. 도구 호출이나 파일 변경 없이 아래 응답 문자열만 최종 답변으로 출력하세요.\n입력 보존 검사: 한글 / \"큰따옴표\" / '작은따옴표' / `backtick` / $literal / \\\\path\n응답 문자열: {marker}"
    );
    let started = Instant::now();
    let mut arguments = json!({ "threadId": target_thread_id, "prompt": prompt });
    if let Some(host_id) = target_host_id {
        arguments["hostId"] = Value::String(host_id.to_owned());
    }

    // Do not retry this call: after a transport error, the app may have accepted it.
    let ack = client
        .call_tool("send_message_to_thread", arguments)
        .await
        .context("Rust direct App Tools send failed; the target session may still have accepted the input")?;
    let mut observed = None;
    let deadline = Instant::now() + Duration::from_secs(150);
    while Instant::now() < deadline {
        observed = history::observe_prompt(
            &history_path,
            target_thread_id,
            &prompt,
            baseline,
            None,
            None,
        )?;
        if observed.as_ref().is_some_and(|turn| {
            matches!(turn.status.as_str(), "completed" | "failed" | "interrupted")
        }) {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    let observed = observed.ok_or_else(|| {
        anyhow!("timed out waiting for the Rust probe input in read-only app history")
    })?;
    let native_text = if let Some(final_item_id) = observed.final_item_id.as_deref() {
        read_native_final(&mut client, target_thread_id, target_host_id, final_item_id).await?
    } else {
        None
    };
    let final_answer_matches = observed.final_text.as_deref() == Some(marker.as_str());
    let native_history_matches = native_text.as_deref() == observed.final_text.as_deref();
    let passed = observed.status == "completed" && final_answer_matches && native_history_matches;
    let elapsed_ms = started.elapsed().as_millis();
    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_native_pipe_echo",
        "appToolsBundleVersion": "26.1106.51428",
        "targetThreadId": target_thread_id,
        "targetHostId": target_host_id,
        "targetCwd": expected_cwd,
        "baselineRolloutOrdinal": baseline,
        "observedInputKind": observed.input_kind,
        "turnId": observed.turn_id,
        "inputItemId": observed.input_item_id,
        "turnStatus": observed.status,
        "finalItemId": observed.final_item_id,
        "expectedFinalText": marker,
        "observedFinalText": observed.final_text,
        "nativeReadMatchesHistory": native_history_matches,
        "finalAnswerMatches": final_answer_matches,
        "ackContainsTarget": serialized_contains(&ack, target_thread_id),
        "elapsedMs": elapsed_ms,
        "spawnsNodePythonCliOrAppServer": false,
        "passed": passed,
    });
    write_evidence(&paths, "rust-gate-a-echo.json", &result)?;
    println!(
        "Rust App Tools echo probe: {}",
        if passed { "passed" } else { "failed" }
    );
    println!(
        "Observed input: {}; turn status: {}",
        observed.input_kind, observed.status
    );
    println!("Native history agrees with the referenced final item: {native_history_matches}");
    println!(
        "Evidence: {}",
        paths
            .project_root
            .join("tests/evidence/rust-gate-a-echo.json")
            .display()
    );
    if !passed {
        bail!("Rust App Tools echo did not match the expected completed response");
    }
    Ok(())
}

#[cfg(feature = "probe")]
pub async fn probe_context(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let mut client = DesktopClient::new(config, config_path);
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;
    let target = prepare_probe_target(config, &paths, &mut client).await?;

    let remembered_value = format!(
        "DISCODEX_RUST_CONTEXT_{}",
        &Uuid::new_v4().simple().to_string()[..12]
    );
    let first_expected = "DISCODEX_RUST_CONTEXT_SAVED";
    let first_prompt = format!(
        "사용자가 승인한 합성 세션 맥락 테스트입니다. 테스트 기억값은 {remembered_value} 입니다. 파일이나 도구를 사용하지 말고 대화 맥락에만 기억하세요. 지금은 {first_expected} 한 줄만 답하세요."
    );
    let first = send_echo_case(
        &mut client,
        &history_path,
        &target,
        &first_prompt,
        first_expected,
        Duration::from_secs(150),
    )
    .await?;

    let second_prompt =
        "직전 요청에 담긴 테스트 기억값을 도구나 파일 조회 없이 그대로 한 줄로 답하세요.";
    let second = send_echo_case(
        &mut client,
        &history_path,
        &target,
        second_prompt,
        &remembered_value,
        Duration::from_secs(150),
    )
    .await?;
    let passed = first.passed() && second.passed();
    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_native_pipe_context",
        "appToolsBundleVersion": "26.1106.51428",
        "targetThreadId": target.thread_id,
        "targetHostId": target.host_id,
        "targetCwd": target.cwd,
        "rememberedValue": remembered_value,
        "seed": case_evidence("context_seed", &target, &first),
        "recall": case_evidence("context_recall", &target, &second),
        "passed": passed,
        "spawnsNodePythonCliOrAppServer": false,
    });
    write_evidence(&paths, "rust-gate-a-context.json", &result)?;
    println!(
        "Rust App Tools context probe: {}",
        if passed { "passed" } else { "failed" }
    );
    println!(
        "Recall matched the prior synthetic value: {}",
        second.final_answer_matches
    );
    println!(
        "Evidence: {}",
        paths
            .project_root
            .join("tests/evidence/rust-gate-a-context.json")
            .display()
    );
    if !passed {
        bail!("Rust App Tools context probe did not preserve and recall the synthetic value");
    }
    Ok(())
}

#[cfg(feature = "probe")]
#[derive(Clone)]
struct ProbeTarget {
    thread_id: String,
    host_id: Option<String>,
    cwd: String,
}

#[cfg(feature = "probe")]
struct EchoCase {
    baseline: i64,
    expected: String,
    observed: history::ObservedTurn,
    native_history_matches: bool,
    final_answer_matches: bool,
    ack_contains_target: bool,
    elapsed_ms: u128,
}

#[cfg(feature = "probe")]
impl EchoCase {
    fn passed(&self) -> bool {
        self.observed.status == "completed"
            && self.final_answer_matches
            && self.native_history_matches
    }
}

#[cfg(feature = "probe")]
async fn prepare_probe_target(
    config: &AppConfig,
    paths: &ResolvedPaths,
    client: &mut DesktopClient,
) -> Result<ProbeTarget> {
    let fixture_target = load_probe_target_fixture(config, paths)?;
    let listing = client
        .call_tool("list_threads", json!({ "limit": 50 }))
        .await?;
    let summary = listing
        .get("threads")
        .and_then(Value::as_array)
        .and_then(|threads| {
            threads.iter().find(|thread| {
                thread.get("id").and_then(Value::as_str) == Some(fixture_target.thread_id.as_str())
            })
        })
        .ok_or_else(|| anyhow!("the app did not return the approved test session"))?;
    let cwd = summary
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if normalize_windows_path(&cwd) != normalize_windows_path(&fixture_target.cwd) {
        bail!("the approved test session workspace does not match its fixture");
    }
    let status = summary
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !matches!(status, "idle" | "notLoaded") {
        bail!("the approved test session must be idle before a probe starts");
    }
    let host_id = summary
        .get("hostId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(fixture_target.host_id);
    Ok(ProbeTarget {
        thread_id: fixture_target.thread_id,
        host_id,
        cwd,
    })
}

#[cfg(feature = "probe")]
fn load_probe_target_fixture(config: &AppConfig, paths: &ResolvedPaths) -> Result<ProbeTarget> {
    let fixture_path = paths.project_root.join("tests/evidence/test-session.json");
    let fixture_text = fs::read_to_string(&fixture_path).with_context(|| {
        format!(
            "could not read approved test-session fixture at {}",
            fixture_path.display()
        )
    })?;
    let fixture: Value = serde_json::from_str(&fixture_text)
        .context("approved test-session fixture is invalid JSON")?;
    let thread_id = required_string(&fixture, "threadId")?.to_owned();
    let cwd = required_string(&fixture, "cwd")?.to_owned();
    let host_id = fixture
        .get("hostId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if thread_id == config.desktop.caller_thread_id {
        bail!("the approved test session must be separate from the caller thread");
    }
    Ok(ProbeTarget {
        thread_id,
        host_id,
        cwd,
    })
}

#[cfg(feature = "probe")]
async fn send_echo_case(
    client: &mut DesktopClient,
    history_path: &Path,
    target: &ProbeTarget,
    prompt: &str,
    expected: &str,
    turn_timeout: Duration,
) -> Result<EchoCase> {
    let baseline = history::max_rollout_ordinal(history_path, &target.thread_id)?;
    send_echo_case_from_baseline(
        client,
        history_path,
        target,
        prompt,
        expected,
        turn_timeout,
        baseline,
    )
    .await
}

#[cfg(feature = "probe")]
async fn send_echo_case_from_baseline(
    client: &mut DesktopClient,
    history_path: &Path,
    target: &ProbeTarget,
    prompt: &str,
    expected: &str,
    turn_timeout: Duration,
    baseline: i64,
) -> Result<EchoCase> {
    let started = Instant::now();
    let ack = send_to_target(client, target, prompt).await.context(
        "Rust direct App Tools send failed; the test session may have accepted the input",
    )?;
    let deadline = Instant::now() + turn_timeout;
    let observed = loop {
        if let Some(turn) = history::observe_prompt(
            history_path,
            &target.thread_id,
            prompt,
            baseline,
            None,
            None,
        )?
        .filter(|turn| matches!(turn.status.as_str(), "completed" | "failed" | "interrupted"))
        {
            break turn;
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for the Rust probe input in read-only app history");
        }
        sleep(Duration::from_millis(200)).await;
    };
    let native_text = if let Some(final_item_id) = observed.final_item_id.as_deref() {
        read_native_final(
            client,
            &target.thread_id,
            target.host_id.as_deref(),
            final_item_id,
        )
        .await?
    } else {
        None
    };
    Ok(EchoCase {
        baseline,
        final_answer_matches: observed.final_text.as_deref() == Some(expected),
        native_history_matches: native_text.as_deref() == observed.final_text.as_deref(),
        ack_contains_target: serialized_contains(&ack, &target.thread_id),
        elapsed_ms: started.elapsed().as_millis(),
        expected: expected.to_owned(),
        observed,
    })
}

#[cfg(feature = "probe")]
async fn send_to_target(
    client: &mut DesktopClient,
    target: &ProbeTarget,
    prompt: &str,
) -> Result<Value> {
    let mut arguments = json!({ "threadId": target.thread_id, "prompt": prompt });
    if let Some(host_id) = target.host_id.as_deref() {
        arguments["hostId"] = Value::String(host_id.to_owned());
    }
    client.call_tool("send_message_to_thread", arguments).await
}

#[cfg(feature = "probe")]
fn case_evidence(mode: &str, target: &ProbeTarget, case: &EchoCase) -> Value {
    json!({
        "mode": mode,
        "targetThreadId": target.thread_id,
        "targetHostId": target.host_id,
        "targetCwd": target.cwd,
        "baselineRolloutOrdinal": case.baseline,
        "observedInputKind": case.observed.input_kind,
        "turnId": case.observed.turn_id,
        "inputItemId": case.observed.input_item_id,
        "turnStatus": case.observed.status,
        "finalItemId": case.observed.final_item_id,
        "expectedFinalText": case.expected,
        "observedFinalText": case.observed.final_text,
        "nativeReadMatchesHistory": case.native_history_matches,
        "finalAnswerMatches": case.final_answer_matches,
        "ackContainsTarget": case.ack_contains_target,
        "elapsedMs": case.elapsed_ms,
        "passed": case.passed(),
    })
}

#[cfg(feature = "probe")]
pub async fn probe_steer(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let mut client = DesktopClient::new(config, config_path);
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;
    let target = prepare_probe_target(config, &paths, &mut client).await?;
    let baseline = history::max_rollout_ordinal(&history_path, &target.thread_id)?;

    let case_id = Uuid::new_v4().simple().to_string();
    let progress_marker = format!("DISCODEX_RUST_STEER_STARTED_{}", &case_id[..12]);
    let original_marker = format!("DISCODEX_RUST_STEER_ORIGINAL_{}", &case_id[..12]);
    let changed_marker = format!("DISCODEX_RUST_STEER_CHANGED_{}", &case_id[..12]);
    let first_prompt = format!(
        "사용자가 승인한 합성 steer 테스트입니다. 파일을 만들거나 변경하지 마세요.\n먼저 진행 상황 메시지로 {progress_marker} 를 알리세요.\n그 다음 exec_command 도구에서 PowerShell Start-Sleep -Seconds 8 을 실행해 8초 대기하세요. 이 명령은 파일을 변경하지 않습니다.\n추가 입력이 없으면 대기 후 최종 답변으로 {original_marker} 한 줄만 출력하세요. 대기 중 추가 입력이 오면 그 지시를 반영하세요."
    );
    let additional_prompt = format!(
        "현재 진행 중인 합성 steer 테스트의 방향 변경입니다. 진행 중인 대기는 완료해도 됩니다.\n최종 응답 문자열을 {changed_marker} 로 바꿔 이 문자열 한 줄만 출력하세요. 파일 변경이나 별도 추가 작업은 하지 마세요."
    );
    let started = Instant::now();
    let first_ack = send_to_target(&mut client, &target, &first_prompt)
        .await
        .context("first Rust steer probe send failed; the test session may have accepted it")?;

    let active_deadline = Instant::now() + Duration::from_secs(45);
    let mut first_observation = None;
    let mut progress_seen_before_steer = false;
    while Instant::now() < active_deadline {
        first_observation = history::observe_prompt(
            &history_path,
            &target.thread_id,
            &first_prompt,
            baseline,
            None,
            None,
        )?;
        if let Some(turn) = first_observation.as_ref() {
            if matches!(turn.status.as_str(), "completed" | "failed" | "interrupted") {
                bail!("the first steer test turn ended before the active-work gate");
            }
            if turn.status == "inProgress"
                && history::has_commentary_marker(
                    &history_path,
                    &target.thread_id,
                    &turn.turn_id,
                    &progress_marker,
                )?
            {
                progress_seen_before_steer = true;
                break;
            }
        }
        sleep(Duration::from_millis(200)).await;
    }
    let first_active = first_observation
        .as_ref()
        .filter(|turn| turn.status == "inProgress" && progress_seen_before_steer)
        .ok_or_else(|| anyhow!("did not observe the active steer progress marker"))?;
    let first_turn_id = first_active.turn_id.clone();
    let first_input_item_id = first_active.input_item_id.clone();

    // Send exactly once, only after history confirms this turn is in progress.
    let additional_ack = send_to_target(&mut client, &target, &additional_prompt)
        .await
        .context("additional Rust steer send failed; the test session may have accepted it")?;
    let completion_deadline = Instant::now() + Duration::from_secs(90);
    let mut additional_observation = None;
    while Instant::now() < completion_deadline {
        additional_observation = history::observe_prompt(
            &history_path,
            &target.thread_id,
            &additional_prompt,
            baseline,
            None,
            None,
        )?;
        if additional_observation.as_ref().is_some_and(|turn| {
            matches!(turn.status.as_str(), "completed" | "failed" | "interrupted")
        }) {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    let additional_observation = additional_observation
        .ok_or_else(|| anyhow!("timed out waiting for the persisted steer input"))?;
    let same_turn = additional_observation.turn_id == first_turn_id;
    let native_text = if let Some(final_item_id) = additional_observation.final_item_id.as_deref() {
        read_native_final(
            &mut client,
            &target.thread_id,
            target.host_id.as_deref(),
            final_item_id,
        )
        .await?
    } else {
        None
    };
    let final_answer_matches =
        additional_observation.final_text.as_deref() == Some(changed_marker.as_str());
    let native_history_matches =
        native_text.as_deref() == additional_observation.final_text.as_deref();
    let passed = same_turn
        && progress_seen_before_steer
        && additional_observation.status == "completed"
        && final_answer_matches
        && native_history_matches;
    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_native_pipe_steer",
        "appToolsBundleVersion": "26.1106.51428",
        "targetThreadId": target.thread_id,
        "targetHostId": target.host_id,
        "targetCwd": target.cwd,
        "progressMarkerObservedBeforeAdditionalInput": progress_seen_before_steer,
        "firstInputTurnId": first_turn_id,
        "additionalInputTurnId": additional_observation.turn_id,
        "firstInputItemId": first_input_item_id,
        "additionalInputItemId": additional_observation.input_item_id,
        "sameTurn": same_turn,
        "turnStatus": additional_observation.status,
        "finalItemId": additional_observation.final_item_id,
        "expectedFinalText": changed_marker,
        "observedFinalText": additional_observation.final_text,
        "nativeReadMatchesHistory": native_history_matches,
        "finalAnswerMatches": final_answer_matches,
        "firstAckContainsTarget": serialized_contains(&first_ack, &target.thread_id),
        "additionalAckContainsTarget": serialized_contains(&additional_ack, &target.thread_id),
        "elapsedMs": started.elapsed().as_millis(),
        "spawnsNodePythonCliOrAppServer": false,
        "passed": passed,
    });
    write_evidence(&paths, "rust-gate-a-steer.json", &result)?;
    println!(
        "Rust App Tools steer probe: {}",
        if passed { "passed" } else { "failed" }
    );
    println!("Both inputs mapped to one completed turn: {same_turn}");
    println!("Progress preceded the additional input: {progress_seen_before_steer}");
    println!(
        "Evidence: {}",
        paths
            .project_root
            .join("tests/evidence/rust-gate-a-steer.json")
            .display()
    );
    if !passed {
        bail!("Rust App Tools steer probe did not preserve same-turn input and final response");
    }
    Ok(())
}

#[cfg(feature = "probe")]
pub async fn probe_after_turn(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let mut client = DesktopClient::new(config, config_path);
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;

    println!("Cross-turn probe is waiting for the current caller thread to become idle.");
    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut reconnect_attempts = 0u32;
    let mut idle_observed = false;
    while Instant::now() < deadline {
        let current_caller = client.caller_thread_id.clone();
        let read = client
            .call_tool(
                "read_thread",
                json!({
                    "threadId": current_caller,
                    "turnLimit": 1,
                    "maxOutputCharsPerItem": 100,
                    "includeOutputs": false,
                }),
            )
            .await;
        match read {
            Ok(value) => {
                idle_observed =
                    value.pointer("/thread/status/type").and_then(Value::as_str) == Some("idle");
                if idle_observed {
                    break;
                }
            }
            Err(_) => {
                reconnect_attempts = reconnect_attempts.saturating_add(1);
            }
        }
        sleep(Duration::from_secs(2)).await;
    }

    if !idle_observed {
        let result = json!({
            "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
            "mode": "rust_native_pipe_after_turn",
            "appToolsBundleVersion": "26.1106.51428",
            "callerIdleObserved": false,
            "reconnectAttempts": reconnect_attempts,
            "elapsedMs": started.elapsed().as_millis(),
            "messageSent": false,
            "passed": false,
        });
        write_evidence(&paths, "rust-gate-a-lifetime.json", &result)?;
        bail!("timed out waiting for the caller thread to become idle; no test message was sent");
    }

    // Force a fresh named-pipe connection after caller idle, then send only to the approved fixture.
    client.disconnect();
    let tools = client.list_tools().await?;
    check_catalog(&tools)?;
    let target = prepare_probe_target(config, &paths, &mut client).await?;
    let marker = format!(
        "DISCODEX_RUST_AFTER_TURN_{}",
        &Uuid::new_v4().simple().to_string()[..12]
    );
    let prompt = format!(
        "사용자가 승인한 Rust 연결 수명 시험입니다. 도구나 파일을 사용하지 말고 {marker} 한 줄만 최종 답변으로 출력하세요."
    );
    let case = send_echo_case(
        &mut client,
        &history_path,
        &target,
        &prompt,
        &marker,
        Duration::from_secs(150),
    )
    .await?;
    let passed = case.passed();
    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_native_pipe_after_turn",
        "appToolsBundleVersion": "26.1106.51428",
        "callerIdleObserved": idle_observed,
        "pipeReopenedAfterIdle": true,
        "reconnectAttempts": reconnect_attempts,
        "targetThreadId": target.thread_id,
        "targetHostId": target.host_id,
        "turnId": case.observed.turn_id,
        "inputItemId": case.observed.input_item_id,
        "turnStatus": case.observed.status,
        "finalItemId": case.observed.final_item_id,
        "expectedFinalText": marker,
        "observedFinalText": case.observed.final_text,
        "nativeReadMatchesHistory": case.native_history_matches,
        "elapsedMs": started.elapsed().as_millis(),
        "messageSent": true,
        "spawnsNodePythonCliOrAppServer": false,
        "passed": passed,
    });
    write_evidence(&paths, "rust-gate-a-lifetime.json", &result)?;
    println!("Caller idle observed: {idle_observed}");
    println!("Rust reconnected and sent the approved test message: {passed}");
    println!(
        "Evidence: {}",
        paths
            .project_root
            .join("tests/evidence/rust-gate-a-lifetime.json")
            .display()
    );
    if !passed {
        bail!("Rust reconnect after caller idle did not complete the expected test response");
    }
    Ok(())
}

#[cfg(feature = "probe")]
pub async fn probe_wait_idle(
    config: &AppConfig,
    config_path: &Path,
    timeout_seconds: u64,
    poll_interval_ms: u64,
    restart_echo: bool,
) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let caller_thread_id = config.desktop.caller_thread_id.as_str();
    println!("Waiting read-only for the caller thread to become idle.");

    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let poll_interval = Duration::from_millis(poll_interval_ms);
    let mut status_reads = 0u32;
    let mut status_read_errors = 0u32;
    let mut last_status: Option<String> = None;
    while Instant::now() < deadline {
        match history::latest_turn_status(&history_path, caller_thread_id) {
            Ok(status) => {
                status_reads = status_reads.saturating_add(1);
                if let Some(status) = status {
                    last_status = Some(status.clone());
                    if is_terminal_caller_turn(&status) {
                        let result = json!({
                            "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
                            "mode": "rust_read_only_history_wait_idle",
                            "statusSource": "thread_history_1.sqlite",
                            "waitTimeoutSeconds": timeout_seconds,
                            "pollIntervalMs": poll_interval_ms,
                            "freshEchoRequested": restart_echo,
                            "appToolsBundleVersion": "26.1106.51428",
                            "callerIdleObserved": true,
                            "lastStatus": last_status,
                            "statusReads": status_reads,
                            "statusReadErrors": status_read_errors,
                            "elapsedMs": started.elapsed().as_millis(),
                            "messageSent": false,
                            "passed": true,
                        });
                        write_evidence(&paths, "rust-gate-a-idle.json", &result)?;
                        println!(
                            "Caller turn is terminal in read-only history; no message was sent."
                        );
                        if restart_echo {
                            println!(
                                "Starting a fresh Rust echo process immediately after idle observation."
                            );
                            let executable = std::env::current_exe()
                                .context("could not locate the current Rust executable")?;
                            let output = Command::new(executable)
                                .arg("--config")
                                .arg(config_path)
                                .arg("probe-restart-echo")
                                .output()
                                .context("could not start the fresh Rust echo process")?;
                            let stdout = String::from_utf8_lossy(&output.stdout);
                            let stderr = String::from_utf8_lossy(&output.stderr);
                            if !stdout.is_empty() {
                                print!("{stdout}");
                            }
                            if !stderr.is_empty() {
                                eprint!("{stderr}");
                            }
                            if !output.status.success() {
                                bail!("fresh Rust echo process exited with {}", output.status);
                            }
                        }
                        return Ok(());
                    }
                }
                sleep(poll_interval).await;
            }
            Err(_) => {
                status_read_errors = status_read_errors.saturating_add(1);
                sleep(poll_interval).await;
            }
        }
    }

    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_read_only_history_wait_idle",
        "statusSource": "thread_history_1.sqlite",
        "waitTimeoutSeconds": timeout_seconds,
        "pollIntervalMs": poll_interval_ms,
        "freshEchoRequested": restart_echo,
        "appToolsBundleVersion": "26.1106.51428",
        "callerIdleObserved": false,
        "lastStatus": last_status,
        "statusReads": status_reads,
        "statusReadErrors": status_read_errors,
        "elapsedMs": started.elapsed().as_millis(),
        "messageSent": false,
        "passed": false,
    });
    write_evidence(&paths, "rust-gate-a-idle.json", &result)?;
    bail!(
        "caller turn did not become terminal before the bounded wait expired; no message was sent"
    )
}

#[cfg(feature = "probe")]
pub async fn probe_restart_echo(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    let paths = config.resolved(config_path)?;
    let history_path = paths.codex_home.join("thread_history_1.sqlite");
    let caller_status =
        history::latest_turn_status(&history_path, &config.desktop.caller_thread_id)?.ok_or_else(
            || anyhow!("caller thread has no persisted turn status; no test message was sent"),
        )?;
    if !is_terminal_caller_turn(&caller_status) {
        bail!(
            "fresh-process restart probe requires a terminal caller turn; no test message was sent"
        );
    }

    let mut client = DesktopClient::new(config, config_path);
    client.connect().await?;
    // The installed catalog was validated by doctor; keep this one-shot restart
    // probe to a single RPC so the caller idle window is not spent on discovery.
    client
        .namespaces
        .insert("send_message_to_thread".to_owned(), "codex_app".to_owned());

    let target = load_probe_target_fixture(config, &paths)?;
    let target_status = history::latest_turn_status(&history_path, &target.thread_id)?
        .ok_or_else(|| anyhow!("the approved test session has no persisted turn status"))?;
    if !is_terminal_caller_turn(&target_status) {
        bail!("the approved test session must be idle before the restart echo");
    }
    let baseline = history::max_rollout_ordinal(&history_path, &target.thread_id)?;
    let marker = format!(
        "DISCODEX_RUST_RESTART_{}",
        &Uuid::new_v4().simple().to_string()[..12]
    );
    let prompt = format!(
        "사용자가 승인한 Rust 프로세스 재시작 시험입니다. 도구나 파일을 사용하지 말고 {marker} 한 줄만 최종 답변으로 출력하세요."
    );
    let caller_status_before_send =
        history::latest_turn_status(&history_path, &config.desktop.caller_thread_id)?.ok_or_else(
            || anyhow!("caller thread lost its persisted turn status; no test message was sent"),
        )?;
    if !is_terminal_caller_turn(&caller_status_before_send) {
        bail!("caller became active before the restart echo; no test message was sent");
    }

    let case = send_echo_case_from_baseline(
        &mut client,
        &history_path,
        &target,
        &prompt,
        &marker,
        Duration::from_secs(150),
        baseline,
    )
    .await?;
    let passed = case.passed();
    let result = json!({
        "recordedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "mode": "rust_native_pipe_fresh_process_after_idle",
        "appToolsBundleVersion": "26.1106.51428",
        "callerIdleConfirmedAtProcessStart": true,
        "callerTurnStatusAtProcessStart": caller_status,
        "callerTurnStatusBeforeSend": caller_status_before_send,
        "callerIdleConfirmedBeforeSend": true,
        "callerStatusSource": "thread_history_1.sqlite_read_only",
        "targetThreadId": target.thread_id,
        "targetHostId": target.host_id,
        "targetCwd": target.cwd,
        "turnId": case.observed.turn_id,
        "inputItemId": case.observed.input_item_id,
        "turnStatus": case.observed.status,
        "finalItemId": case.observed.final_item_id,
        "expectedFinalText": marker,
        "observedFinalText": case.observed.final_text,
        "nativeReadMatchesHistory": case.native_history_matches,
        "finalAnswerMatches": case.final_answer_matches,
        "elapsedMs": case.elapsed_ms,
        "messageSent": true,
        "passed": passed,
    });
    write_evidence(&paths, "rust-gate-a-restart.json", &result)?;
    println!("Fresh Rust process connected while caller was idle: {passed}");
    println!(
        "Evidence: {}",
        paths
            .project_root
            .join("tests/evidence/rust-gate-a-restart.json")
            .display()
    );
    if !passed {
        bail!("fresh Rust process after caller idle did not complete the expected response");
    }
    Ok(())
}

#[cfg(feature = "probe")]
fn is_terminal_caller_turn(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "interrupted")
}

fn check_catalog(tools: &[ToolDefinition]) -> Result<()> {
    let by_name: HashMap<&str, &ToolDefinition> = tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect();
    for name in REQUIRED_TOOLS {
        let tool = by_name
            .get(name)
            .ok_or_else(|| anyhow!("the installed app does not advertise required tool {name}"))?;
        if tool.namespace != "codex_app" {
            bail!("required App Tools entry {name} has an unexpected namespace");
        }
    }
    ensure_required_fields_supported(by_name["list_projects"], &[], &[])?;
    ensure_required_fields_supported(by_name["list_threads"], &[], &["limit"])?;
    ensure_schema_fields(
        by_name["send_message_to_thread"],
        &[
            ("threadId", "string"),
            ("hostId", "string"),
            ("prompt", "string"),
        ],
    )?;
    ensure_required_fields(by_name["send_message_to_thread"], &["threadId", "prompt"])?;
    ensure_required_fields_supported(
        by_name["send_message_to_thread"],
        &[],
        &["threadId", "prompt"],
    )?;
    ensure_schema_fields(
        by_name["read_thread"],
        &[
            ("threadId", "string"),
            ("hostId", "string"),
            ("turnLimit", "integer"),
            ("includeOutputs", "boolean"),
            ("maxOutputCharsPerItem", "integer"),
        ],
    )?;
    ensure_required_fields(by_name["read_thread"], &["threadId"])?;
    ensure_required_fields_supported(
        by_name["read_thread"],
        &[],
        &[
            "threadId",
            "turnLimit",
            "includeOutputs",
            "maxOutputCharsPerItem",
        ],
    )?;
    ensure_schema_fields(
        by_name["list_threads"],
        &[
            ("mode", "string"),
            ("source", "string"),
            ("hostId", "string"),
            ("archived", "boolean"),
            ("cursor", "string"),
            ("limit", "integer"),
        ],
    )?;
    ensure_schema_fields(
        by_name["create_thread"],
        &[
            ("prompt", "string"),
            ("title", "string"),
            ("target", "object"),
        ],
    )?;
    ensure_required_fields(by_name["create_thread"], &["prompt", "target"])?;
    ensure_required_fields_supported(
        by_name["create_thread"],
        &[],
        &["prompt", "target"],
    )?;
    ensure_nested_schema_type(by_name["create_thread"], &["target", "type"], "string")?;
    ensure_nested_schema_type(
        by_name["create_thread"],
        &["target", "projectId"],
        "string",
    )?;
    ensure_nested_schema_type(
        by_name["create_thread"],
        &["target", "environment"],
        "object",
    )?;
    ensure_nested_schema_type(
        by_name["create_thread"],
        &["target", "environment", "type"],
        "string",
    )?;
    ensure_required_fields_supported(
        by_name["create_thread"],
        &["target"],
        &["type", "projectId", "environment"],
    )?;
    ensure_required_fields_supported(
        by_name["create_thread"],
        &["target", "environment"],
        &["type"],
    )?;
    Ok(())
}

fn ensure_required_fields_supported(
    tool: &ToolDefinition,
    path: &[&str],
    supported: &[&str],
) -> Result<()> {
    let schemas = schema_path_candidates(&tool.input_schema, path, &tool.input_schema);
    if schemas.is_empty() {
        bail!(
            "required tool {} is missing the {} input schema",
            tool.name,
            path.join(".")
        );
    }
    if !schemas
        .iter()
        .any(|schema| schema_required_fields_supported(schema, supported, &tool.input_schema, 0))
    {
        let location = if path.is_empty() {
            "root".to_owned()
        } else {
            path.join(".")
        };
        bail!(
            "required tool {} has no compatible required-input schema at {}",
            tool.name,
            location
        );
    }
    Ok(())
}

fn ensure_schema_fields(tool: &ToolDefinition, expected: &[(&str, &str)]) -> Result<()> {
    for (key, expected_type) in expected {
        let schemas = schema_path_candidates(&tool.input_schema, &[*key], &tool.input_schema);
        if schemas.is_empty() {
            bail!("required tool {} is missing the {} input", tool.name, key);
        }
        if !schemas.iter().any(|schema| {
            schema_supports_type(schema, expected_type, &tool.input_schema, 0)
        }) {
            bail!(
                "required tool {} has an incompatible {} input type (expected {})",
                tool.name,
                key,
                expected_type
            );
        }
    }
    Ok(())
}

fn ensure_required_fields(tool: &ToolDefinition, expected: &[&str]) -> Result<()> {
    if !schema_requires_fields(&tool.input_schema, expected, &tool.input_schema, 0) {
        for key in expected {
            if !schema_requires_fields(&tool.input_schema, &[*key], &tool.input_schema, 0) {
                bail!(
                    "required tool {} does not require the {} input",
                    tool.name,
                    key
                );
            }
        }
        bail!(
            "required tool {} has no compatible required-input schema",
            tool.name
        );
    }
    Ok(())
}

fn schema_requires_fields(schema: &Value, fields: &[&str], root: &Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    let required: &[Value] = match schema.get("required") {
        Some(required) => {
            let Some(required) = required.as_array() else {
                return false;
            };
            required
        }
        None => &[],
    };
    let mut missing = fields
        .iter()
        .copied()
        .filter(|field| !required.iter().any(|required| required.as_str() == Some(*field)))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return true;
    }
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        missing.retain(|field| {
            !parts
                .iter()
                .any(|part| schema_requires_fields(part, &[*field], root, depth + 1))
        });
    }
    if let Some(referenced) = resolve_schema_ref(root, schema) {
        missing.retain(|field| {
            !schema_requires_fields(referenced, &[*field], root, depth + 1)
        });
    }
    if missing.is_empty() {
        return true;
    }
    let mut has_disjunction = false;
    for keyword in ["anyOf", "oneOf"] {
        if let Some(parts) = schema.get(keyword).and_then(Value::as_array) {
            has_disjunction = true;
            if parts.is_empty()
                || !parts
                    .iter()
                    .all(|part| schema_requires_fields(part, &missing, root, depth + 1))
            {
                return false;
            }
        }
    }
    has_disjunction
}

fn ensure_nested_schema_type(
    tool: &ToolDefinition,
    path: &[&str],
    expected_type: &str,
) -> Result<()> {
    let schemas = schema_path_candidates(&tool.input_schema, path, &tool.input_schema);
    if schemas.is_empty() {
        bail!(
            "required tool {} is missing the nested {} input",
            tool.name,
            path.join(".")
        );
    }
    if !schemas
        .iter()
        .any(|schema| schema_supports_type(schema, expected_type, &tool.input_schema, 0))
    {
        bail!(
            "required tool {} has an incompatible nested {} input type (expected {})",
            tool.name,
            path.join("."),
            expected_type
        );
    }
    Ok(())
}

fn schema_path_candidates<'a>(schema: &'a Value, path: &[&str], root: &'a Value) -> Vec<&'a Value> {
    fn collect<'a>(
        schema: &'a Value,
        path: &[&str],
        root: &'a Value,
        depth: usize,
        candidates: &mut Vec<&'a Value>,
    ) {
        if depth > 64 {
            return;
        }
        if path.is_empty() {
            candidates.push(schema);
            return;
        }
        if let Some(property) = schema
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|properties| properties.get(path[0]))
        {
            collect(property, &path[1..], root, depth + 1, candidates);
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            if let Some(parts) = schema.get(keyword).and_then(Value::as_array) {
                for part in parts {
                    collect(part, path, root, depth + 1, candidates);
                }
            }
        }
        if let Some(referenced) = resolve_schema_ref(root, schema) {
            collect(referenced, path, root, depth + 1, candidates);
        }
    }

    let mut candidates = Vec::new();
    collect(schema, path, root, 0, &mut candidates);
    candidates
}

fn schema_supports_type(schema: &Value, expected_type: &str, root: &Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    if let Some(schema_type) = schema.get("type") {
        let matches = match schema_type {
            Value::String(schema_type) => schema_type == expected_type,
            Value::Array(types) => types
                .iter()
                .any(|schema_type| schema_type.as_str() == Some(expected_type)),
            _ => false,
        };
        if !matches {
            return false;
        }
    }
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        if parts
            .iter()
            .any(|part| !schema_supports_type(part, expected_type, root, depth + 1))
        {
            return false;
        }
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(parts) = schema.get(keyword).and_then(Value::as_array) {
            if !parts.is_empty()
                && !parts
                    .iter()
                    .any(|part| schema_supports_type(part, expected_type, root, depth + 1))
            {
                return false;
            }
        }
    }
    if schema.get("$ref").is_some() {
        return resolve_schema_ref(root, schema).is_some_and(|referenced| {
            schema_supports_type(referenced, expected_type, root, depth + 1)
        });
    }
    true
}

fn schema_required_fields_supported(
    schema: &Value,
    supported: &[&str],
    root: &Value,
    depth: usize,
) -> bool {
    if depth > 64 {
        return false;
    }
    if let Some(required) = schema.get("required") {
        let Some(required) = required.as_array() else {
            return false;
        };
        if required.iter().any(|field| {
            field
                .as_str()
                .is_none_or(|field| !supported.contains(&field))
        }) {
            return false;
        }
    }
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        if parts.iter().any(|part| {
            !schema_required_fields_supported(part, supported, root, depth + 1)
        }) {
            return false;
        }
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(parts) = schema.get(keyword).and_then(Value::as_array) {
            if !parts.iter().any(|part| {
                schema_required_fields_supported(part, supported, root, depth + 1)
            }) {
                return false;
            }
        }
    }
    if schema.get("$ref").is_some() {
        return resolve_schema_ref(root, schema).is_some_and(|referenced| {
            schema_required_fields_supported(referenced, supported, root, depth + 1)
        });
    }
    true
}

fn resolve_schema_ref<'a>(root: &'a Value, schema: &Value) -> Option<&'a Value> {
    let reference = schema.get("$ref")?.as_str()?.strip_prefix('#')?;
    root.pointer(reference)
}

fn content_to_value(items: Vec<NativeContentItem>) -> Result<Value> {
    let text = items
        .into_iter()
        .filter(|item| item.kind == "inputText")
        .filter_map(|item| item.text)
        .collect::<Vec<_>>();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    if text.len() == 1 {
        let only = text.into_iter().next().unwrap_or_default();
        return Ok(serde_json::from_str(&only).unwrap_or(Value::String(only)));
    }
    let combined = text.join("\n");
    Ok(serde_json::from_str(&combined).unwrap_or(Value::String(combined)))
}

fn contains_normalized_path(value: &Value, expected: &Path) -> bool {
    let expected = normalize_windows_path(&expected.to_string_lossy());
    match value {
        Value::String(candidate) => normalize_windows_path(candidate) == expected,
        Value::Array(values) => values
            .iter()
            .any(|value| contains_normalized_path(value, Path::new(&expected))),
        Value::Object(values) => values
            .values()
            .any(|value| contains_normalized_path(value, Path::new(&expected))),
        _ => false,
    }
}

fn normalize_windows_path(value: &str) -> String {
    value
        .trim()
        .trim_start_matches("\\\\?\\")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

#[cfg(feature = "probe")]
fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("test-session fixture is missing {key}"))
}

#[cfg(feature = "probe")]
async fn read_native_final(
    client: &mut DesktopClient,
    thread_id: &str,
    host_id: Option<&str>,
    final_item_id: &str,
) -> Result<Option<String>> {
    let mut cursor: Option<String> = None;
    for _ in 0..6 {
        let mut arguments = json!({
            "threadId": thread_id,
            "turnLimit": 3,
            "maxOutputCharsPerItem": 10000,
            "includeOutputs": false,
        });
        if let Some(host_id) = host_id {
            arguments["hostId"] = Value::String(host_id.to_owned());
        }
        if let Some(cursor_value) = cursor.as_deref() {
            arguments["cursor"] = Value::String(cursor_value.to_owned());
        }
        let page = client.call_tool("read_thread", arguments).await?;
        if let Some(text) = find_item_text(&page, final_item_id) {
            return Ok(Some(text));
        }
        cursor = page
            .pointer("/page/nextCursor")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok(None)
}

#[cfg(feature = "probe")]
fn find_item_text(value: &Value, item_id: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if map.get("id").and_then(Value::as_str) == Some(item_id) {
                return map
                    .get("text")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            map.values()
                .find_map(|child| find_item_text(child, item_id))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_item_text(child, item_id)),
        _ => None,
    }
}

#[cfg(feature = "probe")]
fn serialized_contains(value: &Value, expected: &str) -> bool {
    value.to_string().contains(expected)
}

#[cfg(feature = "probe")]
fn write_evidence(paths: &ResolvedPaths, filename: &str, value: &Value) -> Result<()> {
    let path = paths.project_root.join("tests/evidence").join(filename);
    let evidence_root = paths.project_root.join("tests/evidence");
    if !path.starts_with(&evidence_root) {
        bail!("evidence path is outside the project evidence directory");
    }
    let body = serde_json::to_vec_pretty(value).context("could not serialize probe evidence")?;
    fs::write(&path, body)
        .with_context(|| format!("could not write probe evidence {}", path.display()))
}

fn encode_frame(value: &Value) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value).context("could not serialize App Tools request")?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!("App Tools request exceeds the 8 MiB native frame limit");
    }
    let length = u32::try_from(payload.len()).context("App Tools request frame is too large")?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

fn parse_rpc_response(payload: &[u8], expected_id: u64) -> Result<Value> {
    let response: RpcResponse = serde_json::from_slice(payload)
        .context("ChatGPT Desktop returned invalid JSON in its App Tools frame")?;
    let response_id_matches = response.id.as_u64() == Some(expected_id)
        || response.id.as_str().and_then(|id| id.parse::<u64>().ok()) == Some(expected_id);
    if response.jsonrpc != "2.0" || !response_id_matches {
        bail!("ChatGPT Desktop returned an unexpected App Tools response ID or protocol version");
    }
    if let Some(error) = response.error {
        bail!(
            "ChatGPT Desktop returned App Tools RPC error {}",
            error.code
        );
    }
    response
        .result
        .ok_or_else(|| anyhow!("ChatGPT Desktop App Tools response had no result"))
}

async fn request_with_timeout<F>(method: &str, duration: Duration, operation: F) -> Result<Value>
where
    F: std::future::Future<Output = Result<Value>>,
{
    match timeout(duration, operation).await {
        Ok(result) => result,
        Err(_) => {
            bail!("App Tools {method} request timed out; whether the app received it is unknown")
        }
    }
}

impl FrameDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.buffered.extend_from_slice(bytes);
        loop {
            if self.buffered.len() < 4 {
                return Ok(());
            }
            let length = u32::from_le_bytes(
                self.buffered[..4]
                    .try_into()
                    .map_err(|_| anyhow!("invalid App Tools frame header"))?,
            ) as usize;
            if length > MAX_FRAME_BYTES {
                bail!("App Tools response exceeds the 8 MiB native frame limit");
            }
            let total = 4usize
                .checked_add(length)
                .ok_or_else(|| anyhow!("App Tools frame length overflow"))?;
            if self.buffered.len() < total {
                return Ok(());
            }
            let payload = self.buffered[4..total].to_vec();
            self.buffered.drain(..total);
            self.frames.push_back(payload);
        }
    }

    fn take(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }
}

async fn read_frame<R: AsyncRead + Unpin>(
    pipe: &mut R,
    decoder: &mut FrameDecoder,
) -> Result<Vec<u8>> {
    let mut incoming = [0u8; 16 * 1024];
    loop {
        if let Some(frame) = decoder.take() {
            return Ok(frame);
        }
        let count = pipe
            .read(&mut incoming)
            .await
            .context("could not read the App Tools response frame")?;
        if count == 0 {
            bail!("ChatGPT Desktop closed the App Tools pipe before replying");
        }
        decoder.push(&incoming[..count])?;
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "probe")]
    use super::is_terminal_caller_turn;
    use super::{
        FrameDecoder, MAX_FRAME_BYTES, ThreadHistoryCollector, encode_frame,
        missing_channel_permissions, parse_rpc_response, read_frame, request_with_timeout,
    };
    use serde_json::{Value, json};
    use serenity::model::channel::ChannelType;
    use serenity::model::permissions::Permissions;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn doctor_checks_send_and_upload_permissions_for_text_channels() {
        let permissions = Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES;
        assert_eq!(
            missing_channel_permissions(ChannelType::Text, permissions),
            vec!["ATTACH_FILES"]
        );
        let permissions = permissions | Permissions::ATTACH_FILES;
        assert!(missing_channel_permissions(ChannelType::Text, permissions).is_empty());
    }

    #[test]
    fn doctor_checks_thread_send_permission_separately() {
        let permissions =
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES | Permissions::ATTACH_FILES;
        assert_eq!(
            missing_channel_permissions(ChannelType::PublicThread, permissions),
            vec!["SEND_MESSAGES_IN_THREADS"]
        );
        let permissions = permissions | Permissions::SEND_MESSAGES_IN_THREADS;
        assert!(missing_channel_permissions(ChannelType::PublicThread, permissions).is_empty());
    }

    #[test]
    fn frame_decoder_handles_partial_header_and_payload() {
        let frame = encode_frame(&json!({ "method": "tools/list" })).expect("frame");
        let mut decoder = FrameDecoder::default();
        decoder.push(&frame[..2]).expect("first fragment");
        assert!(decoder.take().is_none());
        decoder.push(&frame[2..7]).expect("second fragment");
        assert!(decoder.take().is_none());
        decoder.push(&frame[7..]).expect("final fragment");
        let payload = decoder.take().expect("decoded frame");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&payload).expect("json"),
            json!({ "method": "tools/list" })
        );
    }

    #[test]
    fn frame_decoder_emits_multiple_frames_from_one_read() {
        let first = encode_frame(&json!({ "id": 1 })).expect("first frame");
        let second = encode_frame(&json!({ "id": 2 })).expect("second frame");
        let mut combined = first;
        combined.extend(second);
        let mut decoder = FrameDecoder::default();
        decoder.push(&combined).expect("combined frames");
        assert_eq!(decoder.take().expect("first payload"), br#"{"id":1}"#);
        assert_eq!(decoder.take().expect("second payload"), br#"{"id":2}"#);
        assert!(decoder.take().is_none());
    }

    #[test]
    fn frame_decoder_rejects_oversized_length_before_payload_arrives() {
        let mut decoder = FrameDecoder::default();
        let oversized = u32::try_from(MAX_FRAME_BYTES + 1)
            .expect("length")
            .to_le_bytes();
        assert!(decoder.push(&oversized).is_err());
    }

    #[test]
    fn rpc_response_rejects_invalid_utf8_and_json() {
        assert!(parse_rpc_response(&[0xff, 0xfe], 1).is_err());
        assert!(parse_rpc_response(b"{broken", 1).is_err());
    }

    #[test]
    fn rpc_response_rejects_wrong_id_and_rpc_errors() {
        assert!(parse_rpc_response(br#"{"jsonrpc":"2.0","id":2,"result":{}}"#, 1).is_err());
        assert!(
            parse_rpc_response(
                br#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"failed"}}"#,
                1
            )
            .is_err()
        );
    }

    #[test]
    fn rpc_response_returns_result_for_matching_id() {
        let result = parse_rpc_response(br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#, 1)
            .expect("valid response");
        assert_eq!(result, json!({ "ok": true }));

        let string_id_result =
            parse_rpc_response(br#"{"jsonrpc":"2.0","id":"1","result":{"ok":true}}"#, 1)
                .expect("matching string ID response");
        assert_eq!(string_id_result, json!({ "ok": true }));
    }

    #[tokio::test]
    async fn read_frame_reports_disconnect_before_complete_response() {
        let (mut writer, mut reader) = tokio::io::duplex(16);
        writer.write_all(&9u32.to_le_bytes()).await.expect("header");
        writer.write_all(b"{}").await.expect("partial payload");
        writer.shutdown().await.expect("close writer");

        let error = read_frame(&mut reader, &mut FrameDecoder::default())
            .await
            .expect_err("incomplete response should fail");
        assert!(error.to_string().contains("closed the App Tools pipe"));
    }

    #[tokio::test]
    async fn request_timeout_marks_delivery_as_unknown() {
        let error = request_with_timeout(
            "tools/call",
            Duration::from_millis(5),
            std::future::pending::<anyhow::Result<serde_json::Value>>(),
        )
        .await
        .expect_err("pending request should time out");
        assert!(
            error
                .to_string()
                .contains("whether the app received it is unknown")
        );
    }

    #[test]
    fn thread_history_collector_walks_cursors_and_deduplicates_threads() {
        let mut collector = ThreadHistoryCollector::default();
        assert_eq!(
            collector
                .append_page(json!({
                    "threads": [{
                        "id": "thread-a",
                        "cwd": "C:\\project",
                        "title": "Review session",
                        "summary": "large opaque summary"
                    }],
                    "nextCursor": "cursor-a"
                }))
                .expect("first history page"),
            Some("cursor-a".to_owned())
        );
        assert_eq!(
            collector
                .append_page(json!({
                    "threads": [{ "id": "thread-a" }, { "id": "thread-b" }],
                    "nextCursor": "cursor-b"
                }))
                .expect("second history page"),
            Some("cursor-b".to_owned())
        );
        assert_eq!(
            collector
                .append_page(json!({ "threads": [{ "id": "thread-c" }] }))
                .expect("last history page"),
            None
        );
        assert_eq!(collector.threads.len(), 3);
        assert_eq!(collector.pages, 3);
        assert_eq!(
            collector.threads[0].get("cwd").and_then(Value::as_str),
            Some("C:\\project")
        );
        assert!(collector.threads[0].get("summary").is_none());
    }

    #[test]
    fn thread_history_collector_rejects_repeated_cursors_and_missing_ids() {
        let mut repeated = ThreadHistoryCollector::default();
        repeated
            .append_page(json!({
                "threads": [{ "id": "thread-a" }],
                "nextCursor": "cursor-a"
            }))
            .expect("first cursor");
        assert!(
            repeated
                .append_page(json!({
                    "threads": [{ "id": "thread-b" }],
                    "nextCursor": "cursor-a"
                }))
                .is_err()
        );
        assert!(
            ThreadHistoryCollector::default()
                .append_page(json!({ "threads": [{ "title": "missing ID" }] }))
                .is_err()
        );
    }

    #[cfg(feature = "probe")]
    #[test]
    fn caller_idle_gate_accepts_only_terminal_turn_statuses() {
        assert!(is_terminal_caller_turn("completed"));
        assert!(is_terminal_caller_turn("failed"));
        assert!(is_terminal_caller_turn("interrupted"));
        assert!(!is_terminal_caller_turn("inProgress"));
        assert!(!is_terminal_caller_turn("waitingOnApproval"));
    }
}
