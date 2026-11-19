use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use serenity::builder::{CreateAllowedMentions, CreateMessage, EditMessage};
use serenity::http::Http;
use serenity::model::channel::ReactionType;
use serenity::model::id::{ChannelId, MessageId};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock};
use tokio::time::{Instant, sleep};
use tracing::{info, warn};
use uuid::Uuid;

use crate::app_server::client::{AppServerClient, AppServerEvent, Incoming, RpcFailure};
use crate::app_server::discovery::DaemonInfo;
use crate::app_server::{self, backend_identity};
use crate::config::{AppConfig, ResolvedConfig};
use crate::files::{CachedAttachment, RemoteAttachment};
use crate::progress::{CURRENT_PROGRESS_LAYOUT, dedupe_key, sanitize_commentary};
use crate::store::{
    BridgeStore, OutboxDraft, OutboxEntry, ProgressUpdateDraft, ProgressUpdateRecord, RequestInput,
    RequestRecord, ThreadPreference, ThreadPreferencePatch, ThreadPreferences, TurnProgressMessage,
};

const PAGE_SIZE: usize = 15;
const APP_SERVER_PAGE_SIZE: u64 = 100;
const SESSION_CACHE_REFRESH_AFTER: Duration = Duration::from_secs(30);
const FULL_ACCESS_POLICY: &str = "danger-full-access";
const APPROVAL_POLICY: &str = "never";
const PROGRESS_UPDATE_TIMEOUT: Duration = Duration::from_secs(3);
const UNCERTAIN_REACTION_GRACE: Duration = Duration::from_secs(1);
const MAX_THREAD_MARKDOWN_ATTACHMENTS: usize = 10;

#[derive(Clone, Debug)]
pub struct Conversation {
    pub key: String,
    pub channel_id: u64,
    pub author_id: u64,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct SubmitInput {
    pub event_key: String,
    pub conversation: Conversation,
    pub body: String,
    pub attachments: Vec<RemoteAttachment>,
    pub explicit_thread_id: Option<String>,
    pub new_session_title: Option<String>,
    pub input_kind: String,
    pub expected_project_version: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSnapshot {
    pub project_root: PathBuf,
    pub project_version: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectAssignment {
    NeedsConfirmation(PathBuf),
    Selected(PathBuf),
    Unchanged(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub preview: String,
    pub status: String,
}

impl SessionSummary {
    pub fn display_title(&self) -> &str {
        if !self.title.trim().is_empty() {
            &self.title
        } else if !self.preview.trim().is_empty() {
            &self.preview
        } else {
            "(제목 없음)"
        }
    }

    pub fn display_label(&self) -> String {
        let title = self.display_title();
        if self.preview.trim().is_empty()
            || normalize_session_text(title) == normalize_session_text(&self.preview)
        {
            clean_single_line(title, 80)
        } else {
            format!(
                "{} — {}",
                clean_single_line(title, 56),
                clean_single_line(&self.preview, 100)
            )
        }
    }
}

#[derive(Clone)]
struct SessionCacheSnapshot {
    sessions: Vec<SessionSummary>,
    refreshed_at: Instant,
}

#[derive(Clone)]
struct ConnectionState {
    client: Option<AppServerClient>,
    server_version: Option<String>,
    state: String,
}

#[derive(Default)]
struct ProgressState {
    item_phases: HashMap<String, String>,
    commentary_parts: HashMap<String, String>,
    turns: HashMap<String, TurnActivity>,
    message_reactions: HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct TurnActivity {
    started: bool,
    active_tools: HashSet<String>,
    active_answers: HashSet<String>,
}

const REACTION_RECEIVED: &str = "👋";
const REACTION_TURN_ACTIVE: &str = "👨‍💻";
const REACTION_TOOL_ACTIVE: &str = "🧠";
const REACTION_ANSWER_ACTIVE: &str = "✍️";
const REACTION_DELIVERED: &str = "✔";
const REACTION_ATTENTION: &str = "⚠️";
const STATUS_REACTIONS: [&str; 9] = [
    REACTION_RECEIVED,
    REACTION_TURN_ACTIVE,
    REACTION_TOOL_ACTIVE,
    REACTION_ANSWER_ACTIVE,
    REACTION_DELIVERED,
    REACTION_ATTENTION,
    // Remove reactions used by earlier bridge versions when a request is next synchronized.
    "👀",
    "⏳",
    "❌",
];
const REACTIONS_RECEIVED: &[&str] = &[REACTION_RECEIVED];
const REACTIONS_TURN_ACTIVE: &[&str] = &[REACTION_TURN_ACTIVE];
const REACTIONS_DELIVERED: &[&str] = &[REACTION_DELIVERED];
const REACTIONS_ATTENTION: &[&str] = &[REACTION_ATTENTION];

pub struct BridgeService {
    config: AppConfig,
    resolved: ResolvedConfig,
    store: BridgeStore,
    http: Arc<Http>,
    file_client: reqwest::Client,
    connection: RwLock<ConnectionState>,
    session_cache: RwLock<HashMap<PathBuf, SessionCacheSnapshot>>,
    session_cache_refresh_lock: Mutex<()>,
    session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    conversation_session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    project_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    outbox_lock: Mutex<()>,
    attachment_lock: Mutex<()>,
    reaction_lock: Mutex<()>,
    progress_update_lock: Mutex<()>,
    progress: Mutex<ProgressState>,
    startup_recovery_done: AtomicBool,
    accepting_callbacks: AtomicBool,
    active_callbacks: AtomicUsize,
    callbacks_drained: Notify,
    #[cfg(test)]
    pre_steer_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    #[cfg(test)]
    pre_steer_entered: Notify,
}

pub struct CallbackGuard {
    service: Arc<BridgeService>,
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        if self.service.active_callbacks.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.service.callbacks_drained.notify_one();
        }
    }
}

impl BridgeService {
    pub fn new(
        config: AppConfig,
        resolved: ResolvedConfig,
        store: BridgeStore,
        http: Arc<Http>,
    ) -> Result<Self> {
        Ok(Self {
            config,
            resolved,
            store,
            http,
            file_client: crate::files::build_http_client()?,
            connection: RwLock::new(ConnectionState {
                client: None,
                server_version: None,
                state: "reconnecting".to_owned(),
            }),
            session_cache: RwLock::new(HashMap::new()),
            session_cache_refresh_lock: Mutex::new(()),
            session_locks: Mutex::new(HashMap::new()),
            conversation_session_locks: Mutex::new(HashMap::new()),
            project_locks: Mutex::new(HashMap::new()),
            outbox_lock: Mutex::new(()),
            attachment_lock: Mutex::new(()),
            reaction_lock: Mutex::new(()),
            progress_update_lock: Mutex::new(()),
            progress: Mutex::new(ProgressState::default()),
            startup_recovery_done: AtomicBool::new(false),
            accepting_callbacks: AtomicBool::new(true),
            active_callbacks: AtomicUsize::new(0),
            callbacks_drained: Notify::new(),
            #[cfg(test)]
            pre_steer_gate: Mutex::new(None),
            #[cfg(test)]
            pre_steer_entered: Notify::new(),
        })
    }

    #[cfg(test)]
    async fn hold_next_steer(&self) -> tokio::sync::oneshot::Sender<()> {
        let (release, gate) = tokio::sync::oneshot::channel();
        *self.pre_steer_gate.lock().await = Some(gate);
        release
    }

    #[cfg(test)]
    async fn wait_for_held_steer(&self) {
        self.pre_steer_entered.notified().await;
    }

    pub fn resolved_project_root(&self) -> &Path {
        &self.resolved.project_root
    }

    pub async fn discord_thread_binding(
        &self,
        discord_thread_id: u64,
    ) -> Result<Option<crate::store::DiscordThreadBinding>> {
        self.store
            .discord_thread_binding(discord_thread_id.to_string())
            .await
    }

    async fn project_lock(&self, conversation_key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.project_locks.lock().await;
            locks
                .entry(conversation_key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    async fn load_project_snapshot(&self, conversation: &Conversation) -> Result<ProjectSnapshot> {
        let project = self
            .store
            .conversation_project(
                conversation.key.clone(),
                conversation.channel_id.to_string(),
                conversation.kind.clone(),
                self.resolved.project_root.to_string_lossy().into_owned(),
            )
            .await?;
        Ok(ProjectSnapshot {
            project_root: PathBuf::from(project.project_root),
            project_version: project.project_version,
        })
    }

    pub async fn project_snapshot(&self, conversation: &Conversation) -> Result<ProjectSnapshot> {
        let _guard = self.project_lock(&conversation.key).await;
        self.load_project_snapshot(conversation).await
    }

    pub async fn assign_project(
        &self,
        conversation: &Conversation,
        requested_path: &Path,
        expected_version: i64,
        create_missing: bool,
    ) -> Result<ProjectAssignment> {
        let _guard = self.project_lock(&conversation.key).await;
        let current = self.load_project_snapshot(conversation).await?;
        if current.project_version != expected_version {
            bail!("대화의 프로젝트가 이미 바뀌었습니다. `/project set`을 다시 실행하세요.");
        }
        let normalized = crate::config::normalize_project_path(requested_path)?;
        let metadata = tokio::fs::metadata(&normalized).await;
        let target = match metadata {
            Ok(metadata) if metadata.is_dir() => normalized.canonicalize().with_context(|| {
                format!(
                    "could not normalize project directory {}",
                    normalized.display()
                )
            })?,
            Ok(_) => bail!("project path is not a directory: {}", normalized.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create_missing => {
                return Ok(ProjectAssignment::NeedsConfirmation(normalized));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::create_dir_all(&normalized)
                    .await
                    .with_context(|| {
                        format!(
                            "could not create project directory {}",
                            normalized.display()
                        )
                    })?;
                let created = normalized.canonicalize().with_context(|| {
                    format!(
                        "could not normalize created project directory {}",
                        normalized.display()
                    )
                })?;
                if !created.is_dir() {
                    bail!("project path is not a directory: {}", created.display());
                }
                created
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not inspect project path {}", normalized.display())
                });
            }
        };
        let Some(updated) = self
            .store
            .set_conversation_project(
                conversation.key.clone(),
                conversation.channel_id.to_string(),
                conversation.kind.clone(),
                target.to_string_lossy().into_owned(),
                expected_version,
                self.resolved.project_root.to_string_lossy().into_owned(),
            )
            .await?
        else {
            bail!("대화의 프로젝트가 이미 바뀌었습니다. `/project set`을 다시 실행하세요.");
        };
        if updated.project_version == current.project_version {
            Ok(ProjectAssignment::Unchanged(target))
        } else {
            Ok(ProjectAssignment::Selected(target))
        }
    }

    pub async fn shutdown(&self) {
        if let Some(client) = self.connection.read().await.client.clone() {
            client.close().await;
        }
    }

    pub fn begin_callback(self: &Arc<Self>) -> Option<CallbackGuard> {
        if !self.accepting_callbacks.load(Ordering::Acquire) {
            return None;
        }
        self.active_callbacks.fetch_add(1, Ordering::AcqRel);
        if !self.accepting_callbacks.load(Ordering::Acquire) {
            if self.active_callbacks.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.callbacks_drained.notify_one();
            }
            return None;
        }
        Some(CallbackGuard {
            service: Arc::clone(self),
        })
    }

    pub fn stop_accepting_callbacks(&self) {
        self.accepting_callbacks.store(false, Ordering::Release);
        if self.active_callbacks.load(Ordering::Acquire) == 0 {
            self.callbacks_drained.notify_one();
        }
    }

    pub async fn drain_callbacks(&self, duration: Duration) -> bool {
        tokio::time::timeout(duration, async {
            loop {
                let notified = self.callbacks_drained.notified();
                if self.active_callbacks.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }

    pub async fn run_supervisor(self: Arc<Self>) {
        let delays = [1u64, 2, 4, 8, 15, 30];
        let mut attempt = 0usize;
        loop {
            self.set_connection(None, None, "reconnecting").await;
            match app_server::connect(&self.config, &self.resolved).await {
                Ok((daemon, client, events)) => {
                    if let Err(error) = self.accept_connection(&daemon, &client).await {
                        warn!("App Server connection setup failed: {error}");
                        client.close().await;
                    } else {
                        attempt = 0;
                        let version = daemon.server_version.clone();
                        let generation = client.generation().to_owned();
                        self.set_connection(
                            Some(client.clone()),
                            Some(version.clone()),
                            "connected",
                        )
                        .await;
                        self.recover_uncertain_work_threads().await;
                        let _ = self
                            .store
                            .record_runtime_event(
                                generation,
                                version,
                                "connected".into(),
                                "{}".into(),
                            )
                            .await;
                        let service = Arc::clone(&self);
                        let event_client = client.clone();
                        let mut event_task = tokio::spawn(async move {
                            service.process_events(event_client, events).await;
                        });
                        self.recover_requests(&client).await;
                        if let Ok(deliveries) = self.store.pending_terminal_deliveries().await {
                            for delivery in deliveries {
                                if let Err(error) = self
                                    .deliver_completed(
                                        &client,
                                        &delivery.thread_id,
                                        &delivery.turn_id,
                                    )
                                    .await
                                {
                                    warn!(%error, thread_id=%delivery.thread_id, turn_id=%delivery.turn_id, "could not recover a pending terminal turn delivery");
                                }
                            }
                        }
                        self.flush_progress_updates(None).await;
                        self.flush_outbox().await;
                        if let Ok(queued_sessions) = self.store.queued_session_pairs().await {
                            for (thread_id, conversation_key) in queued_sessions {
                                self.advance_queue_if_idle(&client, &thread_id, &conversation_key)
                                    .await;
                            }
                        }
                        info!("connected to the existing App Server daemon");
                        tokio::select! {
                            _ = client.wait_closed() => {
                                event_task.abort();
                                let _ = event_task.await;
                            },
                            _ = &mut event_task => {},
                        }
                        client.close().await;
                        self.set_connection(
                            None,
                            Some(daemon.server_version.clone()),
                            "reconnecting",
                        )
                        .await;
                        let _ = self
                            .store
                            .record_runtime_event(
                                client.generation().to_owned(),
                                daemon.server_version,
                                "disconnected".into(),
                                "{}".into(),
                            )
                            .await;
                    }
                }
                Err(error) => {
                    warn!("App Server is unavailable; Discord status remains available: {error}");
                }
            }
            self.flush_outbox().await;
            let base = delays[attempt.min(delays.len() - 1)];
            attempt = (attempt + 1).min(delays.len() - 1);
            let jitter = Uuid::new_v4().as_bytes()[0] as u64 % 500;
            sleep(Duration::from_millis(
                base.saturating_mul(1000).saturating_add(jitter),
            ))
            .await;
        }
    }

    pub async fn connection_state(&self) -> (String, Option<String>) {
        let state = self.connection.read().await;
        (state.state.clone(), state.server_version.clone())
    }

    async fn set_connection(
        &self,
        client: Option<AppServerClient>,
        server_version: Option<String>,
        state: &str,
    ) {
        *self.connection.write().await = ConnectionState {
            client,
            server_version,
            state: state.to_owned(),
        };
    }

    async fn current_client(&self) -> Result<AppServerClient> {
        self.connection.read().await.client.clone().ok_or_else(|| {
            anyhow!("App Server is reconnecting; new Codex work is not accepted right now")
        })
    }

    async fn accept_connection(&self, daemon: &DaemonInfo, client: &AppServerClient) -> Result<()> {
        self.store
            .bind_backend(backend_identity(&self.resolved, daemon))
            .await?;
        let account = client
            .call("account/read", json!({"refreshToken":false}))
            .await?;
        if account.get("account").is_none() && account.get("id").is_none() {
            bail!("App Server did not return the current account");
        }
        let threads = client.list_threads(&self.resolved.project_root).await?;
        self.replace_session_cache(
            self.resolved.project_root.clone(),
            sessions_from_threads(threads, &self.resolved.project_root),
        )
        .await;
        if !self.startup_recovery_done.load(Ordering::Acquire) {
            crate::discord::cleanup_attachment_cache(&self.store, &self.resolved).await?;
            let (failed, uncertain) = self.store.recover_after_restart().await?;
            let outbox = self.store.recover_outbox().await?;
            let files = self.store.recover_file_deliveries().await?;
            let progress_creations = self.store.recover_turn_progress_message_creations().await?;
            let thread_creations = self.store.recover_discord_thread_creations().await?;
            if failed + uncertain + outbox + files > 0 {
                warn!(
                    "startup recovered local state: {failed} not sent, {uncertain} uncertain input/session writes, {outbox} uncertain Discord messages, {files} uncertain file uploads"
                );
            }
            if progress_creations > 0 {
                warn!("recovered {progress_creations} uncertain progress message creations");
            }
            if thread_creations > 0 {
                warn!("recovered {thread_creations} uncertain Discord thread creations");
            }
            self.startup_recovery_done.store(true, Ordering::Release);
        }
        let progress_updates = self.store.recover_progress_updates().await?;
        if progress_updates > 0 {
            warn!("recovered {progress_updates} uncertain commentary update delivery outcomes");
        }
        Ok(())
    }

    async fn recover_uncertain_work_threads(&self) {
        let Ok(threads) = self.store.uncertain_discord_threads().await else {
            return;
        };
        for progress in threads {
            let (Some(channel), Some(message)) = (
                progress.channel_id.as_deref(),
                progress.message_id.as_deref(),
            ) else {
                continue;
            };
            let (Ok(channel), Ok(message)) = (channel.parse::<u64>(), message.parse::<u64>())
            else {
                continue;
            };
            match self
                .recover_work_thread(ChannelId::new(channel), MessageId::new(message))
                .await
            {
                Ok(Some(discord_thread_id)) => {
                    if let Err(error) = self
                        .store
                        .mark_discord_thread_created(
                            progress.thread_id,
                            progress.turn_id,
                            discord_thread_id.to_string(),
                        )
                        .await
                    {
                        warn!("could not persist recovered Discord work thread: {error:#}");
                    }
                }
                Ok(None) => {}
                Err(error) => warn!("could not recover Discord work thread: {error:#}"),
            }
        }
    }

    async fn session_lock(&self, thread_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.session_locks.lock().await;
            locks
                .entry(thread_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    async fn conversation_session_lock(&self, conversation_key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.conversation_session_locks.lock().await;
            locks
                .entry(conversation_key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    pub async fn list_sessions_for(
        &self,
        conversation: &Conversation,
    ) -> Result<Vec<SessionSummary>> {
        let project = self.project_snapshot(conversation).await?;
        self.refresh_session_cache(&project.project_root).await
    }

    pub async fn sessions_for_modal(
        &self,
        conversation: &Conversation,
    ) -> Result<(Vec<SessionSummary>, i64, bool)> {
        let project = self.project_snapshot(conversation).await?;
        let cached = self
            .session_cache
            .read()
            .await
            .get(&project.project_root)
            .cloned();
        let (mut sessions, stale) = if let Some(snapshot) = cached {
            (
                snapshot.sessions,
                snapshot.refreshed_at.elapsed() >= SESSION_CACHE_REFRESH_AFTER,
            )
        } else {
            (
                self.refresh_session_cache(&project.project_root).await?,
                false,
            )
        };
        if let Some(selected) = self.store.selected_thread(conversation.key.clone()).await?
            && let Some(index) = sessions.iter().position(|session| session.id == selected)
        {
            sessions.swap(0, index);
        }
        let current = self.project_snapshot(conversation).await?;
        if current.project_version != project.project_version {
            bail!("세션 목록을 여는 동안 대화의 프로젝트가 바뀌었습니다. 다시 시도하세요.");
        }
        Ok((sessions, project.project_version, stale))
    }

    pub async fn resolve_session_reference(
        &self,
        conversation: &Conversation,
        reference: &str,
        expected_project_version: i64,
    ) -> Result<SessionSummary> {
        let (sessions, project_version, stale) = self.sessions_for_modal(conversation).await?;
        if project_version != expected_project_version {
            bail!("대화의 프로젝트가 이미 바뀌었습니다. 모달을 다시 실행하세요.");
        }
        match resolve_session_reference_in_list(&sessions, reference) {
            Ok(session) => Ok(session),
            Err(_) if stale => {
                let refreshed = self.list_sessions_for(conversation).await?;
                let current = self.project_snapshot(conversation).await?;
                if current.project_version != expected_project_version {
                    bail!("대화의 프로젝트가 이미 바뀌었습니다. 모달을 다시 실행하세요.");
                }
                resolve_session_reference_in_list(&refreshed, reference)
            }
            Err(error) => Err(error),
        }
    }

    async fn refresh_session_cache(&self, project_root: &Path) -> Result<Vec<SessionSummary>> {
        let _refresh_guard = self.session_cache_refresh_lock.lock().await;
        let client = self.current_client().await?;
        let threads = client.list_threads(project_root).await?;
        let sessions = sessions_from_threads(threads, project_root);
        self.replace_session_cache(project_root.to_path_buf(), sessions.clone())
            .await;
        Ok(sessions)
    }

    async fn replace_session_cache(&self, project_root: PathBuf, sessions: Vec<SessionSummary>) {
        self.session_cache.write().await.insert(
            project_root,
            SessionCacheSnapshot {
                sessions,
                refreshed_at: Instant::now(),
            },
        );
    }

    async fn cache_created_session(&self, project_root: &Path, thread_id: String, title: &str) {
        let mut cache = self.session_cache.write().await;
        let Some(snapshot) = cache.get_mut(project_root) else {
            return;
        };
        snapshot.sessions.retain(|session| session.id != thread_id);
        snapshot.sessions.insert(
            0,
            SessionSummary {
                id: thread_id,
                title: clean_single_line(
                    if title.trim().is_empty() {
                        "(제목 없음)"
                    } else {
                        title
                    },
                    80,
                ),
                preview: String::new(),
                status: "unknown".to_owned(),
            },
        );
        snapshot.refreshed_at = Instant::now();
    }

    pub async fn select_session_with_preferences_at_version(
        &self,
        conversation: &Conversation,
        thread_id: &str,
        patch: ThreadPreferencePatch,
        expected_version: Option<i64>,
    ) -> Result<ThreadPreferences> {
        let _project_guard = self.project_lock(&conversation.key).await;
        let project = self.load_project_snapshot(conversation).await?;
        if expected_version.is_some_and(|expected| expected != project.project_version) {
            bail!("이 모달을 연 뒤 대화의 프로젝트가 바뀌었습니다. `/use`를 다시 실행하세요.");
        }
        let _session_guard = self.session_lock(thread_id).await;
        let client = self.current_client().await?;
        if !client
            .thread_is_in_project(thread_id, &project.project_root)
            .await?
        {
            bail!("해당 세션은 현재 프로젝트에 속하지 않거나 조회할 수 없습니다.");
        }
        let preferences = if patch.is_empty() {
            self.store.thread_preferences(thread_id.to_owned()).await?
        } else {
            self.store
                .update_thread_preferences(thread_id.to_owned(), patch)
                .await?
        };
        if !self
            .store
            .select_thread_in_project(
                conversation.key.clone(),
                thread_id.to_owned(),
                conversation.channel_id.to_string(),
                conversation.kind.clone(),
                project.project_root.to_string_lossy().into_owned(),
                project.project_version,
            )
            .await?
        {
            bail!("대화의 프로젝트가 바뀌었습니다. `/use`를 다시 실행하세요.");
        }
        Ok(preferences)
    }

    pub async fn status_text(&self, conversation: &Conversation) -> Result<String> {
        let project = self.project_snapshot(conversation).await?;
        let (connection, version) = self.connection_state().await;
        let status = self
            .store
            .latest_status(
                conversation.key.clone(),
                conversation.channel_id.to_string(),
            )
            .await?;
        let selected = status.selected_thread_id.as_deref().unwrap_or("없음");
        let preferences = if let Some(thread_id) = status.selected_thread_id.as_deref() {
            self.store.thread_preferences(thread_id.to_owned()).await?
        } else {
            ThreadPreferences::default()
        };
        let configured_effort = self.config.app_server.reasoning_effort.trim();
        let configured_effort = (!configured_effort.is_empty()).then_some(configured_effort);
        let model_label = preference_label(&preferences.model, self.resolved.model.as_deref());
        let effort_label = preference_label(&preferences.reasoning_effort, configured_effort);
        let actual_turn = if let (Some(thread), Ok(client)) = (
            status.selected_thread_id.clone(),
            self.current_client().await,
        ) {
            let read = client.read_thread(&thread).await.ok();
            let server_status = read
                .as_ref()
                .and_then(|value| thread_status(value.get("thread").unwrap_or(value)))
                .unwrap_or_else(|| "확인 불가".into());
            match self.store.active_turn(thread).await? {
                Some(turn) => format!("{} · `{}` ({})", server_status, turn.turn_id, turn.status),
                None => server_status,
            }
        } else {
            "확인 불가".into()
        };
        let latest = status
            .latest_request
            .as_ref()
            .map(|request| {
                format!(
                    "{} · {} · {} · {} · {}자{}{}",
                    request.request_uuid,
                    request_status_label(&request.status),
                    request
                        .discord_event_key
                        .split(':')
                        .next()
                        .unwrap_or("event"),
                    request.input_kind,
                    request.input_body.chars().count(),
                    request
                        .item_id
                        .as_deref()
                        .map(|id| format!(" · item `{id}`"))
                        .unwrap_or_default(),
                    request
                        .error
                        .as_deref()
                        .map(|error| format!(" · 사유: {error}"))
                        .unwrap_or_default(),
                )
            })
            .unwrap_or_else(|| "없음".into());
        let file = status
            .latest_file_delivery
            .as_ref()
            .map(|delivery| {
                let name = Path::new(&delivery.original_path)
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("file");
                format!("{name} · {}", request_status_label(&delivery.status))
            })
            .unwrap_or_else(|| "없음".into());
        Ok(format!(
            "프로젝트: `{}`\nApp Server: {}{}\n선택 세션: `{}`\n세션 모델/추론 깊이: `{}` / `{}`\n실제 턴 상태: {}\n최근 요청: {}\n최근 파일 전달: {}\n연결 복구 중: {} · 확인 필요: {}",
            project.project_root.display(),
            connection,
            version
                .map(|value| format!(" ({value})"))
                .unwrap_or_default(),
            selected,
            model_label,
            effort_label,
            actual_turn,
            latest,
            file,
            status.recovery_count,
            status.uncertain_count
        ))
    }

    pub async fn submit(&self, input: SubmitInput) -> Result<String> {
        self.submit_with_preferences(input, ThreadPreferencePatch::default())
            .await
    }

    pub async fn submit_thread_message(
        &self,
        input: SubmitInput,
        input_channel_id: u64,
        expected_turn_id: String,
    ) -> Result<String> {
        self.submit_internal(
            input,
            ThreadPreferencePatch::default(),
            Some(input_channel_id),
            Some(expected_turn_id),
        )
        .await
    }

    pub async fn submit_with_preferences(
        &self,
        input: SubmitInput,
        preference_patch: ThreadPreferencePatch,
    ) -> Result<String> {
        self.submit_internal(input, preference_patch, None, None)
            .await
    }

    async fn submit_internal(
        &self,
        input: SubmitInput,
        preference_patch: ThreadPreferencePatch,
        input_channel_id: Option<u64>,
        expected_turn_id: Option<String>,
    ) -> Result<String> {
        let project_guard = self.project_lock(&input.conversation.key).await;
        let project = if let Some(turn_id) = expected_turn_id.as_deref() {
            let Some(thread_id) = input.explicit_thread_id.as_deref() else {
                bail!("thread steer request has no bound App Server session");
            };
            let active = self.store.active_turn(thread_id.to_owned()).await?;
            if !active.as_ref().is_some_and(|active| {
                active.turn_id == turn_id
                    && active.conversation_key.as_deref() == Some(input.conversation.key.as_str())
            }) {
                return Ok(String::new());
            }
            let requests = self
                .store
                .requests_for_turn(thread_id.to_owned(), turn_id.to_owned())
                .await?;
            let Some(owner) = requests.first().filter(|request| {
                request.conversation_key == input.conversation.key
                    && request.channel_id == input.conversation.channel_id.to_string()
            }) else {
                return Ok(String::new());
            };
            ProjectSnapshot {
                project_root: PathBuf::from(&owner.project_root),
                project_version: owner.project_version,
            }
        } else {
            self.load_project_snapshot(&input.conversation).await?
        };
        if input
            .expected_project_version
            .is_some_and(|expected| expected != project.project_version)
        {
            bail!("이 모달을 연 뒤 대화의 프로젝트가 바뀌었습니다. 명령을 다시 실행하세요.");
        }
        let request_uuid = Uuid::new_v4().to_string();
        let (mut request, inserted) = self
            .store
            .record_request_in_project(
                RequestInput {
                    event_key: input.event_key.clone(),
                    request_uuid: request_uuid.clone(),
                    conversation_key: input.conversation.key.clone(),
                    channel_id: input.conversation.channel_id,
                    author_id: input.conversation.author_id,
                    input_kind: input.input_kind.clone(),
                    body: input.body.clone(),
                    thread_id: input.explicit_thread_id.clone(),
                },
                project.project_root.to_string_lossy().into_owned(),
                project.project_version,
            )
            .await?;
        drop(project_guard);
        if !inserted {
            return Ok(format!(
                "이 Discord 요청은 이미 접수되었습니다. 요청 `{}` 상태: {}",
                request.request_uuid,
                request_status_label(&request.status)
            ));
        }
        if let Some(input_channel_id) = input_channel_id {
            self.store
                .set_request_input_channel(request_uuid.clone(), input_channel_id.to_string())
                .await?;
            request.input_channel_id = input_channel_id.to_string();
        }
        self.apply_request_reactions(&request, REACTIONS_RECEIVED)
            .await;
        if !preference_patch.is_empty() {
            self.store
                .set_request_preference_patch(
                    request_uuid.clone(),
                    serde_json::to_string(&preference_patch)?,
                )
                .await?;
        }
        if let Some(turn_id) = expected_turn_id.as_deref() {
            let Some(thread_id) = input.explicit_thread_id.as_deref() else {
                bail!("thread steer request has no bound App Server session");
            };
            self.store
                .bind_expected_turn(
                    request_uuid.clone(),
                    thread_id.to_owned(),
                    turn_id.to_owned(),
                )
                .await?;
            let active = self.store.active_turn(thread_id.to_owned()).await?;
            if !active.as_ref().is_some_and(|active| {
                active.turn_id == turn_id
                    && active.conversation_key.as_deref() == Some(input.conversation.key.as_str())
            }) {
                self.store
                    .mark_request(request_uuid, "ignored_closed_thread".into(), None)
                    .await?;
                return Ok(String::new());
            }
        }
        if input.body.trim().is_empty() && input.attachments.is_empty() {
            self.store
                .mark_request(request_uuid, "failed".into(), Some("empty input".into()))
                .await?;
            bail!("메시지 본문이나 첨부 파일이 필요합니다.");
        }
        if let Err(error) = self.current_client().await {
            self.store
                .mark_request(
                    request_uuid.clone(),
                    "failed".into(),
                    Some("App Server disconnected before attachment preparation".into()),
                )
                .await?;
            return Err(error);
        }
        self.store
            .mark_request(request_uuid.clone(), "preparing".into(), None)
            .await?;
        let cached = if input.attachments.is_empty() {
            Vec::new()
        } else {
            let _guard = self.attachment_lock.lock().await;
            match crate::files::cache_attachments(
                &self.file_client,
                &self.resolved.data_dir.join("attachments"),
                &request_uuid,
                &input.attachments,
            )
            .await
            {
                Ok(files) => files,
                Err(error) => {
                    crate::files::warn_cache_failure(&error);
                    self.store
                        .mark_request(
                            request_uuid.clone(),
                            "failed".into(),
                            Some("attachment preparation failed".into()),
                        )
                        .await?;
                    return Err(error);
                }
            }
        };
        if !cached.is_empty()
            && let Err(error) = self
                .store
                .record_attachments(request_uuid.clone(), cached.clone())
                .await
        {
            let _ = self
                .store
                .settle_submission_failure(
                    request_uuid.clone(),
                    "attachment metadata could not be stored before App Server input".into(),
                )
                .await;
            return Err(error);
        }
        let client = match self.current_client().await {
            Ok(client) => client,
            Err(error) => {
                self.store
                    .mark_request(
                        request_uuid.clone(),
                        "failed".into(),
                        Some("App Server disconnected before write".into()),
                    )
                    .await?;
                return Err(error);
            }
        };
        let thread_id = if let Some(title) = input.new_session_title.as_deref() {
            match self
                .create_session_with_preferences(
                    &client,
                    &request,
                    &input.conversation,
                    title,
                    &preference_patch,
                )
                .await
            {
                Ok(thread) => thread,
                Err(error) => {
                    let _ = self
                        .store
                        .settle_submission_failure(
                            request_uuid.clone(),
                            "new session preparation or write did not complete".into(),
                        )
                        .await;
                    return Err(error);
                }
            }
        } else if let Some(thread) = input.explicit_thread_id.as_deref() {
            thread.to_owned()
        } else {
            match request.thread_id.clone() {
                Some(thread) => thread,
                None if input.input_kind == "message" => {
                    let _conversation_guard = self
                        .conversation_session_lock(&input.conversation.key)
                        .await;
                    let selected = self
                        .store
                        .selected_thread(input.conversation.key.clone())
                        .await?;
                    let selected_thread = if let Some(thread) = selected {
                        match client
                            .thread_is_in_project(&thread, Path::new(&request.project_root))
                            .await
                        {
                            Ok(true) => Some(thread),
                            Ok(false) => None,
                            Err(error) => {
                                self.store
                                    .settle_submission_failure(
                                        request_uuid.clone(),
                                        "selected session lookup failed before turn input".into(),
                                    )
                                    .await?;
                                return Err(error);
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(thread) = selected_thread {
                        self.store
                            .bind_thread(request.request_uuid.clone(), thread.clone())
                            .await?;
                        thread
                    } else {
                        match self
                            .create_session_with_preferences(
                                &client,
                                &request,
                                &input.conversation,
                                &automatic_session_title(&input.body),
                                &preference_patch,
                            )
                            .await
                        {
                            Ok(thread) => thread,
                            Err(error) => {
                                let _ = self
                                    .store
                                    .settle_submission_failure(
                                        request_uuid.clone(),
                                        "automatic session preparation or write did not complete"
                                            .into(),
                                    )
                                    .await;
                                return Err(error);
                            }
                        }
                    }
                }
                None => {
                    self.store
                        .mark_request(request_uuid.clone(), "no_session".into(), None)
                        .await?;
                    bail!("이 요청을 처리할 세션을 찾을 수 없습니다.");
                }
            }
        };
        match client
            .thread_is_in_project(&thread_id, Path::new(&request.project_root))
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                self.store
                    .mark_request(request_uuid.clone(), "session_missing".into(), None)
                    .await?;
                bail!("세션이 요청을 접수한 프로젝트에 속하지 않거나 더 이상 조회할 수 없습니다.");
            }
            Err(error) => {
                self.store
                    .settle_submission_failure(
                        request_uuid.clone(),
                        "session lookup failed before turn input".into(),
                    )
                    .await?;
                return Err(error);
            }
        }
        let session_guard = self.session_lock(&thread_id).await;
        let send_result = self
            .send_in_session_with_preferences(
                &client,
                &request,
                &input.conversation,
                &thread_id,
                &input.body,
                &cached,
                preference_patch,
                expected_turn_id.as_deref(),
            )
            .await;
        drop(session_guard);
        if let Err(error) = send_result {
            self.store
                .settle_submission_failure(
                    request_uuid.clone(),
                    "session preparation or turn write did not complete".into(),
                )
                .await?;
            return Err(error);
        }
        let latest_request = self.store.request_by_event_key(input.event_key).await?;
        if let Some(turn_id) = latest_request
            .as_ref()
            .and_then(|request| request.turn_id.as_deref())
            && latest_request
                .as_ref()
                .is_some_and(|request| matches!(request.status.as_str(), "running" | "accepted"))
            && let Err(error) = self.deliver_completed(&client, &thread_id, turn_id).await
        {
            warn!(%error, thread_id, turn_id, "could not check for completion after input acknowledgement");
        }
        if latest_request
            .as_ref()
            .is_some_and(|request| request.status == "queued")
        {
            return Ok(format!(
                "요청 `{request_uuid}`을 대기열에 추가했습니다. 앞선 작업과 답변 전달이 끝나면 접수 순서대로 실행합니다."
            ));
        }
        if latest_request
            .as_ref()
            .is_some_and(|request| request.status == "ignored_closed_thread")
        {
            return Ok(String::new());
        }
        Ok(format!(
            "요청 `{}`을 세션 `{}`에 접수했습니다. 프로젝트: `{}`",
            request_uuid, thread_id, request.project_root
        ))
    }

    #[cfg(test)]
    async fn create_session(
        &self,
        client: &AppServerClient,
        request: &RequestRecord,
        conversation: &Conversation,
        title: &str,
    ) -> Result<String> {
        self.create_session_with_preferences(
            client,
            request,
            conversation,
            title,
            &ThreadPreferencePatch::default(),
        )
        .await
    }

    async fn create_session_with_preferences(
        &self,
        client: &AppServerClient,
        request: &RequestRecord,
        conversation: &Conversation,
        title: &str,
        preference_patch: &ThreadPreferencePatch,
    ) -> Result<String> {
        self.store
            .mark_request(request.request_uuid.clone(), "creating".into(), None)
            .await?;
        let mut params = json!({
            "cwd":request.project_root,
            "ephemeral":false,
            "approvalPolicy":APPROVAL_POLICY,
            "sandbox":FULL_ACCESS_POLICY
        });
        let preferences = ThreadPreferences {
            model: preference_patch
                .model
                .clone()
                .unwrap_or(ThreadPreference::Inherit),
            reasoning_effort: preference_patch
                .reasoning_effort
                .clone()
                .unwrap_or(ThreadPreference::Inherit),
        };
        apply_thread_preference(
            &mut params,
            "model",
            &preferences.model,
            self.resolved.model.as_deref(),
        );
        let response = self
            .tracked_call(
                client,
                Some(request.request_uuid.clone()),
                "thread/start",
                params,
            )
            .await;
        let response = match response {
            Ok(value) => value,
            Err(error) => {
                let state = if is_definite_rejection(&error) {
                    "failed"
                } else {
                    "uncertain"
                };
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        state.into(),
                        Some("thread/start result is not confirmed".into()),
                    )
                    .await?;
                return Err(anyhow!(
                    "새 세션 생성 결과를 확인할 수 없습니다. 자동 재생성하지 않았습니다."
                ));
            }
        };
        let Some(thread_id) = extract_thread_id(&response).map(ToOwned::to_owned) else {
            self.store
                .mark_request(
                    request.request_uuid.clone(),
                    "uncertain".into(),
                    Some("thread/start succeeded without a usable thread ID".into()),
                )
                .await?;
            bail!("새 세션 생성 응답에 세션 ID가 없어 자동 재생성하지 않았습니다.");
        };
        if let Err(error) = self
            .store
            .bind_thread(request.request_uuid.clone(), thread_id.clone())
            .await
        {
            let _ = self
                .store
                .settle_submission_failure(
                    request.request_uuid.clone(),
                    "thread/start was accepted but local binding failed".into(),
                )
                .await;
            return Err(error);
        }
        if !preference_patch.is_empty()
            && let Err(error) = self
                .store
                .update_thread_preferences(thread_id.clone(), preference_patch.clone())
                .await
        {
            let _ = self
                .store
                .settle_submission_failure(
                    request.request_uuid.clone(),
                    "new session was created but its model preferences could not be stored".into(),
                )
                .await;
            return Err(error);
        }
        if let Err(error) = self
            .store
            .select_thread_in_project(
                conversation.key.clone(),
                thread_id.clone(),
                conversation.channel_id.to_string(),
                conversation.kind.clone(),
                request.project_root.clone(),
                request.project_version,
            )
            .await
        {
            let _ = self
                .store
                .settle_submission_failure(
                    request.request_uuid.clone(),
                    "thread/start was accepted but local selection failed".into(),
                )
                .await;
            return Err(error);
        }
        // A session accepted before a project switch still belongs to its captured
        // project, but it must not replace the selection in the newly selected one.
        if !title.trim().is_empty() {
            let _ = self
                .tracked_call(
                    client,
                    Some(request.request_uuid.clone()),
                    "thread/name/set",
                    json!({"threadId":thread_id,"name":title.trim()}),
                )
                .await;
        }
        self.cache_created_session(Path::new(&request.project_root), thread_id.clone(), title)
            .await;
        Ok(thread_id)
    }

    #[cfg(test)]
    async fn send_in_session(
        &self,
        client: &AppServerClient,
        request: &RequestRecord,
        conversation: &Conversation,
        thread_id: &str,
        body: &str,
        attachments: &[CachedAttachment],
    ) -> Result<()> {
        self.send_in_session_with_preferences(
            client,
            request,
            conversation,
            thread_id,
            body,
            attachments,
            ThreadPreferencePatch::default(),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_in_session_with_preferences(
        &self,
        client: &AppServerClient,
        request: &RequestRecord,
        conversation: &Conversation,
        thread_id: &str,
        body: &str,
        attachments: &[CachedAttachment],
        preference_patch: ThreadPreferencePatch,
        expected_turn_id: Option<&str>,
    ) -> Result<()> {
        let project_root = Path::new(&request.project_root);
        match client.read_thread(thread_id).await {
            Ok(read) => {
                let thread = read.get("thread").unwrap_or(&read);
                let cwd = thread
                    .get("cwd")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("thread/read response has no project path"))?;
                if !same_project_path(cwd, project_root) {
                    bail!("session does not belong to this project");
                }
            }
            Err(error) if is_thread_not_loaded_error(&error) => {
                if !client.thread_is_in_project(thread_id, project_root).await? {
                    bail!("session does not belong to this project");
                }
            }
            Err(error) => return Err(error),
        }
        let resume = self
            .tracked_call(
                client,
                Some(request.request_uuid.clone()),
                "thread/resume",
                json!({
                    "threadId":thread_id,
                    "cwd":request.project_root,
                    "excludeTurns":true,
                    "approvalPolicy":APPROVAL_POLICY,
                    "sandbox":FULL_ACCESS_POLICY
                }),
            )
            .await;
        let has_no_rollout = match resume {
            Ok(_) => false,
            Err(error) if is_unmaterialized_thread_error(&error) => {
                tracing::info!(
                    request_uuid=%request.request_uuid,
                    "App Server thread has no rollout yet; continuing with its first user turn"
                );
                true
            }
            Err(error) => return Err(error),
        };
        let server_status = if has_no_rollout {
            "idle".to_owned()
        } else {
            let resumed = client.read_thread(thread_id).await?;
            let thread = resumed.get("thread").unwrap_or(&resumed);
            let cwd = thread
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("thread/read response has no project path"))?;
            if !same_project_path(cwd, project_root) {
                bail!("session does not belong to this project");
            }
            thread_status(thread).unwrap_or_else(|| "unknown".into())
        };
        let local_active = self.store.active_turn(thread_id.to_owned()).await?;
        let actual_active = if server_status.eq_ignore_ascii_case("active")
            || server_status.eq_ignore_ascii_case("inProgress")
        {
            self.find_active_turn(client, thread_id).await?
        } else {
            None
        };

        if let Some(expected_turn_id) = expected_turn_id {
            if actual_active.as_deref() != Some(expected_turn_id)
                || !local_active.as_ref().is_some_and(|active| {
                    active.turn_id == expected_turn_id
                        && active.conversation_key.as_deref() == Some(conversation.key.as_str())
                })
            {
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        "ignored_closed_thread".into(),
                        None,
                    )
                    .await?;
                return Ok(());
            }
        } else if let Some(active_id) = actual_active
            .as_deref()
            .filter(|_| conversation.kind != "dm")
        {
            let Some(local) = local_active.as_ref() else {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 Codex 작업이 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            };
            if local.turn_id != active_id
                || local.conversation_key.as_deref() != Some(conversation.key.as_str())
            {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 대화가 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            }
            self.store
                .mark_request(request.request_uuid.clone(), "queued".into(), None)
                .await?;
            return Ok(());
        } else if expected_turn_id.is_some() {
            self.store
                .mark_request(
                    request.request_uuid.clone(),
                    "ignored_closed_thread".into(),
                    None,
                )
                .await?;
            return Ok(());
        } else if self
            .store
            .session_delivery_pending(thread_id.to_owned(), conversation.key.clone())
            .await?
            && actual_active.is_none()
        {
            self.store
                .mark_request(request.request_uuid.clone(), "queued".into(), None)
                .await?;
            return Ok(());
        }

        // Refuse cross-conversation writes before changing a session's stored
        // preferences. A rejected `/send` must not mutate another conversation.
        if let Some(active_id) = actual_active.as_deref() {
            let Some(local) = local_active.as_ref() else {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 Codex 작업이 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            };
            if local.turn_id != active_id
                || local.conversation_key.as_deref() != Some(conversation.key.as_str())
            {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 대화가 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            }
        }

        let inputs = build_user_input(body, attachments);
        if inputs.is_empty() {
            bail!("App Server input is empty");
        }
        let preferences = if preference_patch.is_empty() {
            self.store.thread_preferences(thread_id.to_owned()).await?
        } else {
            self.store
                .update_thread_preferences(thread_id.to_owned(), preference_patch)
                .await?
        };
        let mut params = json!({
            "threadId":thread_id,
            "input":inputs,
            "clientUserMessageId":request.client_user_message_id,
            "approvalPolicy":APPROVAL_POLICY,
            "sandboxPolicy":{"type":"dangerFullAccess"},
            "summary":"none"
        });
        let reasoning_effort = self.config.app_server.reasoning_effort.trim();
        let configured_effort = (!reasoning_effort.is_empty()).then_some(reasoning_effort);
        apply_thread_preference(
            &mut params,
            "model",
            &preferences.model,
            self.resolved.model.as_deref(),
        );
        apply_thread_preference(
            &mut params,
            "effort",
            &preferences.reasoning_effort,
            configured_effort,
        );

        if let Some(active_id) = actual_active {
            let Some(local) = local_active.as_ref() else {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 Codex 작업이 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            };
            if local.turn_id != active_id
                || local.conversation_key.as_deref() != Some(conversation.key.as_str())
            {
                self.store
                    .mark_request(request.request_uuid.clone(), "blocked_busy".into(), None)
                    .await?;
                bail!("이 세션은 다른 대화가 사용 중입니다. 완료된 뒤 다시 요청하세요.");
            }
            let steer = json!({
                "threadId":thread_id,
                "expectedTurnId":active_id,
                "input":params["input"].clone(),
                "clientUserMessageId":request.client_user_message_id
            });
            #[cfg(test)]
            if let Some(gate) = self.pre_steer_gate.lock().await.take() {
                self.pre_steer_entered.notify_one();
                gate.await
                    .context("test steer gate was released unexpectedly")?;
            }
            self.store
                .mark_request(request.request_uuid.clone(), "sending".into(), None)
                .await?;
            let response = self
                .tracked_call(
                    client,
                    Some(request.request_uuid.clone()),
                    "turn/steer",
                    steer.clone(),
                )
                .await;
            match response {
                Ok(response) => {
                    let response_turn = extract_turn_id(&response).unwrap_or(&active_id);
                    if response_turn != active_id {
                        self.store
                            .mark_request(
                                request.request_uuid.clone(),
                                "needs_attention".into(),
                                Some("turn/steer response changed turn ID".into()),
                            )
                            .await?;
                        bail!("추가 입력이 예상한 턴에 연결되지 않아 결과 전달을 보류했습니다.");
                    }
                    self.store
                        .bind_turn(
                            request.request_uuid.clone(),
                            thread_id.to_owned(),
                            active_id.clone(),
                            conversation.key.clone(),
                        )
                        .await?;
                }
                Err(error) if is_inactive_steer_rejection(&error) => {
                    let refreshed = client.read_thread(thread_id).await?;
                    let refreshed_status =
                        thread_status(refreshed.get("thread").unwrap_or(&refreshed))
                            .unwrap_or_default();
                    if refreshed_status.eq_ignore_ascii_case("active")
                        || refreshed_status.eq_ignore_ascii_case("inProgress")
                    {
                        self.store
                            .mark_request(
                                request.request_uuid.clone(),
                                "uncertain".into(),
                                Some(
                                    "steer was rejected while the turn still appeared active"
                                        .into(),
                                ),
                            )
                            .await?;
                        bail!("현재 턴 상태가 바뀌는 중입니다. `/status`에서 확인하세요.");
                    }
                    if expected_turn_id.is_some() {
                        self.store
                            .mark_request(
                                request.request_uuid.clone(),
                                "ignored_closed_thread".into(),
                                None,
                            )
                            .await?;
                        return Ok(());
                    }
                    self.store
                        .record_turn_event(thread_id.to_owned(), active_id, "interrupted".into())
                        .await?;
                    self.start_turn(client, request, conversation, thread_id, params)
                        .await?;
                }
                Err(error) => {
                    let state = if is_definite_rejection(&error) {
                        "failed"
                    } else {
                        "uncertain"
                    };
                    self.store
                        .mark_request(
                            request.request_uuid.clone(),
                            state.into(),
                            Some("turn/steer result is not confirmed".into()),
                        )
                        .await?;
                    return Err(anyhow!(
                        "추가 입력의 접수 여부를 확인할 수 없습니다. 자동 재전송하지 않았습니다."
                    ));
                }
            }
        } else {
            if let Some(stale) = local_active {
                self.store
                    .record_turn_event(stale.thread_id, stale.turn_id, "interrupted".into())
                    .await?;
            }
            self.start_turn(client, request, conversation, thread_id, params)
                .await?;
        }
        Ok(())
    }

    async fn start_turn(
        &self,
        client: &AppServerClient,
        request: &RequestRecord,
        conversation: &Conversation,
        thread_id: &str,
        params: Value,
    ) -> Result<()> {
        self.store
            .mark_request(request.request_uuid.clone(), "sending".into(), None)
            .await?;
        match self
            .tracked_call(
                client,
                Some(request.request_uuid.clone()),
                "turn/start",
                params,
            )
            .await
        {
            Ok(response) => {
                let Some(turn_id) = extract_turn_id(&response).map(ToOwned::to_owned) else {
                    self.store
                        .mark_request(
                            request.request_uuid.clone(),
                            "uncertain".into(),
                            Some("turn/start response has no turn ID".into()),
                        )
                        .await?;
                    bail!(
                        "입력은 전달됐을 수 있지만 실제 턴 ID가 확인되지 않았습니다. 자동 재전송하지 않았습니다."
                    );
                };
                self.store
                    .bind_turn(
                        request.request_uuid.clone(),
                        thread_id.to_owned(),
                        turn_id.clone(),
                        conversation.key.clone(),
                    )
                    .await?;
                Ok(())
            }
            Err(error) => {
                let state = if is_definite_rejection(&error) {
                    "failed"
                } else {
                    "uncertain"
                };
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        state.into(),
                        Some("turn/start result is not confirmed".into()),
                    )
                    .await?;
                Err(anyhow!(
                    "입력의 접수 여부를 확인할 수 없습니다. 자동 재전송하지 않았습니다."
                ))
            }
        }
    }

    async fn tracked_call(
        &self,
        client: &AppServerClient,
        request_uuid: Option<String>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let command = client.reserve_rpc_id()?;
        let response = persist_rpc_before_write(
            &self.store,
            request_uuid,
            command.generation.clone(),
            command.id.clone(),
            method.to_owned(),
            || client.call_prepared(command.clone(), method, params),
        )
        .await?;
        let state = match &response {
            Ok(_) => "accepted",
            Err(error) if is_definite_rejection(error) => "rejected",
            Err(_) => "uncertain",
        };
        let response_id = response
            .as_ref()
            .ok()
            .and_then(extract_response_id)
            .map(ToOwned::to_owned);
        self.store
            .finish_rpc(
                command.generation,
                command.id,
                state.to_owned(),
                response_id,
            )
            .await?;
        response
    }

    async fn find_active_turn(
        &self,
        client: &AppServerClient,
        thread_id: &str,
    ) -> Result<Option<String>> {
        for turn in self.list_turns(client, thread_id).await? {
            if let Some(status) = turn_status(&turn)
                && is_active_status(&status)
                && let Some(id) = extract_turn_id(&turn)
            {
                return Ok(Some(id.to_owned()));
            }
        }
        Ok(None)
    }

    async fn process_events(
        self: Arc<Self>,
        client: AppServerClient,
        mut events: tokio::sync::mpsc::Receiver<Incoming>,
    ) {
        while let Some(incoming) = events.recv().await {
            match incoming {
                Incoming::Notification(event) => {
                    if let Err(error) = self.handle_event(&client, event).await {
                        warn!("App Server event could not be applied: {error}");
                        self.set_connection(None, None, "reconnecting").await;
                        client.close().await;
                        break;
                    }
                }
                Incoming::ServerRequest(notice) => self.handle_server_request(notice).await,
            }
        }
    }

    async fn handle_event(&self, client: &AppServerClient, event: AppServerEvent) -> Result<()> {
        let params = event.params;
        let thread_id = params
            .get("threadId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let turn = if params.get("turn").is_some() {
            params.get("turn")
        } else {
            None
        };
        let turn_id = turn
            .and_then(extract_turn_id)
            .or_else(|| params.get("turnId").and_then(Value::as_str));
        match event.method.as_str() {
            "turn/started" => {
                if let (Some(thread), Some(id)) = (thread_id, turn_id) {
                    let status = turn
                        .and_then(turn_status)
                        .unwrap_or_else(|| "inProgress".into());
                    self.store
                        .record_turn_event(thread.clone(), id.to_owned(), status)
                        .await?;
                    self.mark_turn_started(&thread, id).await?;
                }
            }
            "item/started" | "item/completed" => {
                if let (Some(thread), Some(turn), Some(item)) =
                    (thread_id, turn_id, params.get("item"))
                {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let completed = event.method == "item/completed";
                    self.persist_item(thread.clone(), turn.to_owned(), item.clone(), completed)
                        .await?;
                    let known_phase = match item.get("phase").and_then(Value::as_str) {
                        Some(phase) => Some(phase.to_owned()),
                        None => {
                            let key = progress_key(&thread, turn, item_id);
                            self.progress.lock().await.item_phases.get(&key).cloned()
                        }
                    };
                    if completed
                        && item_type == "agentMessage"
                        && known_phase.as_deref() == Some("commentary")
                    {
                        let body = item_body(item);
                        let body = if body.trim().is_empty() {
                            self.progress
                                .lock()
                                .await
                                .commentary_parts
                                .remove(&progress_key(&thread, turn, item_id))
                                .unwrap_or_default()
                        } else {
                            self.progress
                                .lock()
                                .await
                                .commentary_parts
                                .remove(&progress_key(&thread, turn, item_id));
                            body
                        };
                        self.enqueue_progress_update(&thread, turn, item_id, &body)
                            .await?;
                    }
                    self.update_item_activity(&thread, turn, item, !completed)
                        .await?;
                    let is_delivery_item = item_type == "userMessage"
                        || (item_type == "agentMessage"
                            && matches!(known_phase.as_deref(), None | Some("final_answer")));
                    if completed && is_delivery_item {
                        self.deliver_completed(client, &thread, turn).await?;
                    }
                }
            }
            "item/agentMessage/delta" => {
                if let (Some(thread), Some(turn), Some(item_id), Some(delta)) = (
                    thread_id,
                    turn_id,
                    params.get("itemId").and_then(Value::as_str),
                    params.get("delta").and_then(Value::as_str),
                ) {
                    self.handle_answer_delta(&thread, turn, item_id, delta)
                        .await?;
                }
            }
            "turn/completed" => {
                if let (Some(thread), Some(id)) = (thread_id, turn_id) {
                    let state = turn
                        .and_then(turn_status)
                        .unwrap_or_else(|| "completed".into());
                    self.store
                        .record_turn_event(thread.clone(), id.to_owned(), state)
                        .await?;
                    self.clear_turn_activity(&thread, id).await;
                    self.deliver_completed(client, &thread, id).await?;
                }
            }
            "error" => {
                if let (Some(thread), Some(id)) = (thread_id, turn_id) {
                    self.store
                        .record_turn_event(thread.clone(), id.to_owned(), "failed".into())
                        .await?;
                    self.store
                        .mark_turn_requests(
                            thread.clone(),
                            id.to_owned(),
                            "failed".into(),
                            Some("Codex reported an error".into()),
                        )
                        .await?;
                    let requests = self
                        .store
                        .requests_for_turn(thread.clone(), id.to_owned())
                        .await?;
                    for request in &requests {
                        self.apply_request_reaction(request, REACTION_ATTENTION)
                            .await;
                    }
                    if !requests.is_empty() {
                        self.enqueue_and_dispatch(
                            client,
                            &thread,
                            id,
                            &requests,
                            "Codex 작업이 실패했습니다.".into(),
                            "status",
                            "failed",
                        )
                        .await?;
                    }
                }
            }
            "turn/plan/updated"
            | "thread/status/changed"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/summaryPartAdded" => {}
            _ => tracing::debug!(method=%event.method,"ignored App Server notification"),
        }
        Ok(())
    }

    async fn persist_item(
        &self,
        thread_id: String,
        turn_id: String,
        item: Value,
        completed: bool,
    ) -> Result<()> {
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if item_id.is_empty() {
            return Ok(());
        }
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let phase = item
            .get("phase")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let client_id = item
            .get("clientId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let body = item_body(&item);
        if item_type == "agentMessage"
            && let Some(phase) = phase.as_ref()
        {
            self.progress
                .lock()
                .await
                .item_phases
                .insert(progress_key(&thread_id, &turn_id, &item_id), phase.clone());
        }
        self.store
            .record_item(
                thread_id, turn_id, item_id, item_type, phase, client_id, body, completed,
            )
            .await
    }

    async fn mark_turn_started(&self, thread_id: &str, turn_id: &str) -> Result<()> {
        let turn_key = turn_progress_key(thread_id, turn_id);
        self.progress
            .lock()
            .await
            .turns
            .entry(turn_key)
            .or_default()
            .started = true;
        self.refresh_turn_reaction(thread_id, turn_id).await
    }

    async fn update_item_activity(
        &self,
        thread_id: &str,
        turn_id: &str,
        item: &Value,
        started: bool,
    ) -> Result<()> {
        let Some(item_id) = item.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let item_key = progress_key(thread_id, turn_id, item_id);
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let phase = item
            .get("phase")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let mut state = self.progress.lock().await;
        let phase = phase.or_else(|| state.item_phases.get(&item_key).cloned());
        {
            let turn = state
                .turns
                .entry(turn_progress_key(thread_id, turn_id))
                .or_default();
            if is_tool_work_item(item_type) {
                if started {
                    turn.active_tools.insert(item_key.clone());
                } else {
                    turn.active_tools.remove(&item_key);
                }
            } else if item_type == "agentMessage" && is_answer_phase(phase.as_deref()) {
                if started {
                    turn.active_answers.insert(item_key.clone());
                } else {
                    turn.active_answers.remove(&item_key);
                }
            }
        }
        if !started {
            state.item_phases.remove(&item_key);
        }
        drop(state);
        self.refresh_turn_reaction(thread_id, turn_id).await
    }

    async fn handle_answer_delta(
        &self,
        thread_id: &str,
        turn_id: &str,
        item_id: &str,
        delta: &str,
    ) -> Result<()> {
        let item_key = progress_key(thread_id, turn_id, item_id);
        let mut state = self.progress.lock().await;
        if state.item_phases.get(&item_key).map(String::as_str) == Some("commentary") {
            let commentary = state.commentary_parts.entry(item_key).or_default();
            let remaining = 8192usize.saturating_sub(commentary.len());
            if remaining > 0 {
                let bounded = delta
                    .char_indices()
                    .take_while(|(index, _)| *index < remaining)
                    .map(|(_, character)| character)
                    .collect::<String>();
                commentary.push_str(&bounded);
            }
            return Ok(());
        }
        state
            .turns
            .entry(turn_progress_key(thread_id, turn_id))
            .or_default()
            .active_answers
            .insert(item_key);
        drop(state);
        self.refresh_turn_reaction(thread_id, turn_id).await
    }

    async fn refresh_turn_reaction(&self, thread_id: &str, turn_id: &str) -> Result<()> {
        let reactions = {
            let state = self.progress.lock().await;
            let Some(turn) = state.turns.get(&turn_progress_key(thread_id, turn_id)) else {
                return Ok(());
            };
            let has_tools = !turn.active_tools.is_empty();
            let has_answers = !turn.active_answers.is_empty();
            if !turn.started && !has_tools && !has_answers {
                return Ok(());
            }
            active_turn_reactions(has_tools, has_answers)
        };
        let requests = self
            .store
            .requests_for_turn(thread_id.to_owned(), turn_id.to_owned())
            .await?;
        for request in &requests {
            self.apply_request_reactions(request, &reactions).await;
        }
        Ok(())
    }

    async fn clear_turn_activity(&self, thread_id: &str, turn_id: &str) {
        let turn_key = turn_progress_key(thread_id, turn_id);
        let item_prefix = format!("{thread_id}:{turn_id}:");
        let mut state = self.progress.lock().await;
        state.turns.remove(&turn_key);
        state
            .item_phases
            .retain(|item_key, _| !item_key.starts_with(&item_prefix));
        state
            .commentary_parts
            .retain(|item_key, _| !item_key.starts_with(&item_prefix));
    }

    async fn apply_request_reaction(&self, request: &RequestRecord, emoji: &str) {
        self.apply_request_reactions(request, &[emoji]).await;
    }

    async fn apply_request_reactions(&self, request: &RequestRecord, emojis: &[&str]) {
        if !request.discord_event_key.starts_with("message:")
            || !self.request_destination_allowed(request)
        {
            return;
        }
        let _reaction_guard = self.reaction_lock.lock().await;
        let Some(message_id) = request
            .discord_event_key
            .strip_prefix("message:")
            .and_then(|id| id.parse::<u64>().ok())
        else {
            return;
        };
        let Ok(channel_id) = request.input_channel_id.parse::<u64>() else {
            return;
        };
        let desired =
            emojis
                .iter()
                .copied()
                .fold(Vec::with_capacity(emojis.len()), |mut values, emoji| {
                    if !values.contains(&emoji) {
                        values.push(emoji);
                    }
                    values
                });
        let previous = {
            let state = self.progress.lock().await;
            let previous = state
                .message_reactions
                .get(&request.discord_event_key)
                .cloned();
            if previous.as_ref().is_some_and(|previous| {
                previous
                    .iter()
                    .map(String::as_str)
                    .eq(desired.iter().copied())
            }) {
                return;
            }
            previous
        };
        let channel = ChannelId::new(channel_id);
        let message_id = MessageId::new(message_id);
        let reactions_to_remove: Vec<String> = match previous.as_deref() {
            Some(previous) => previous
                .iter()
                .filter(|old| !desired.contains(&old.as_str()))
                .cloned()
                .collect(),
            None => STATUS_REACTIONS
                .iter()
                .copied()
                .filter(|old| !desired.contains(old))
                .map(str::to_owned)
                .collect(),
        };
        for old in reactions_to_remove {
            if let Err(error) = channel
                .delete_reaction(
                    &self.http,
                    message_id,
                    None,
                    ReactionType::Unicode(old.clone()),
                )
                .await
            {
                let is_missing = matches!(
                    &error,
                    serenity::Error::Http(http_error)
                        if http_error.status_code() == Some(reqwest::StatusCode::NOT_FOUND)
                );
                if !is_missing {
                    tracing::debug!(%error, message_id=%message_id, %old, "could not remove previous Discord request status reaction");
                    return;
                }
            }
        }
        let reactions_to_add: Vec<&str> = desired
            .iter()
            .copied()
            .filter(|emoji| {
                previous
                    .as_deref()
                    .is_none_or(|previous| !previous.iter().any(|old| old.as_str() == *emoji))
            })
            .collect();
        for emoji in reactions_to_add {
            if let Err(error) = channel
                .create_reaction(
                    &self.http,
                    message_id,
                    ReactionType::Unicode(emoji.to_owned()),
                )
                .await
            {
                tracing::debug!(%error, message_id=%message_id, %emoji, "could not add Discord request status reaction");
                return;
            }
        }
        let mut state = self.progress.lock().await;
        if desired.is_empty() {
            state.message_reactions.remove(&request.discord_event_key);
        } else {
            state.message_reactions.insert(
                request.discord_event_key.clone(),
                desired.into_iter().map(str::to_owned).collect(),
            );
        }
    }

    pub async fn sync_request_reaction(&self, event_key: &str) -> Result<()> {
        let Some(request) = self
            .store
            .request_by_event_key(event_key.to_owned())
            .await?
        else {
            return Ok(());
        };
        let mut reactions = request_status_reactions(&request.status)
            .map(|reactions| reactions.to_vec())
            .unwrap_or_default();
        if reactions.as_slice() == REACTIONS_TURN_ACTIVE {
            reactions = {
                if let (Some(thread_id), Some(turn_id)) =
                    (request.thread_id.as_deref(), request.turn_id.as_deref())
                {
                    self.current_turn_reactions(thread_id, turn_id)
                        .await
                        .unwrap_or_else(|| REACTIONS_TURN_ACTIVE.to_vec())
                } else {
                    REACTIONS_TURN_ACTIVE.to_vec()
                }
            };
        } else if reactions.is_empty() {
            return Ok(());
        }
        self.apply_request_reactions(&request, &reactions).await;
        Ok(())
    }

    pub async fn sync_submitted_request_reaction(&self, event_key: &str) -> Result<()> {
        let Some(request) = self
            .store
            .request_by_event_key(event_key.to_owned())
            .await?
        else {
            return Ok(());
        };
        if request.status == "uncertain" {
            sleep(UNCERTAIN_REACTION_GRACE).await;
        }
        self.sync_request_reaction(event_key).await
    }

    async fn current_turn_reactions(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Option<Vec<&'static str>> {
        let state = self.progress.lock().await;
        let turn = state.turns.get(&turn_progress_key(thread_id, turn_id))?;
        let has_tools = !turn.active_tools.is_empty();
        let has_answers = !turn.active_answers.is_empty();
        if !turn.started && !has_tools && !has_answers {
            None
        } else {
            Some(active_turn_reactions(has_tools, has_answers))
        }
    }

    async fn handle_server_request(&self, notice: crate::app_server::client::ServerRequestNotice) {
        let Some(thread_id) = notice.thread_id else {
            return;
        };
        let _ = self
            .store
            .mark_thread_requests(
                thread_id.clone(),
                "needs_attention".into(),
                Some("unsupported App Server request".into()),
            )
            .await;
        let Ok(Some(active)) = self.store.active_turn(thread_id.clone()).await else {
            return;
        };
        let Ok(requests) = self
            .store
            .requests_for_turn(thread_id, active.turn_id.clone())
            .await
        else {
            return;
        };
        for request in &requests {
            self.apply_request_reaction(request, REACTION_ATTENTION)
                .await;
        }
        if let Some(request) = requests.first()
            && let Ok(channel) = request.channel_id.parse::<u64>()
        {
            let reason = if notice.method.contains("Approval") || notice.method.contains("approval")
            {
                "Codex가 승인을 요청했습니다. 이 브릿지는 승인 UI를 지원하지 않아 요청을 거절했습니다."
            } else {
                "Codex가 추가 사용자 입력을 요청했습니다. 현재 브릿지는 구조화 질문 UI를 지원하지 않습니다."
            };
            let _ = safe_send(&self.http, ChannelId::new(channel), reason.to_owned()).await;
        }
    }

    async fn recover_requests(&self, client: &AppServerClient) {
        let requests = match self.store.recoverable_requests().await {
            Ok(rows) => rows,
            Err(error) => {
                warn!("could not load recoverable requests: {error}");
                return;
            }
        };
        for request in requests {
            if let Err(error) = self.sync_request_reaction(&request.discord_event_key).await {
                tracing::debug!(%error, request_uuid=%request.request_uuid, "could not restore Discord request status reaction");
            }
            let Some(thread_id) = request.thread_id.as_deref() else {
                continue;
            };
            let belongs_to_project = match client
                .thread_is_in_project(thread_id, Path::new(&request.project_root))
                .await
            {
                Ok(belongs_to_project) => belongs_to_project,
                Err(error) => {
                    warn!(%error, request_uuid=%request.request_uuid, "could not verify session project during request recovery");
                    continue;
                }
            };
            if !belongs_to_project {
                self.mark_recovery_needs_attention(
                    &request,
                    "Session is unavailable in the project recorded for this request. The input outcome is uncertain and was not resent automatically.",
                )
                    .await;
                continue;
            }
            if let Err(error) = self
                .tracked_call(
                    client,
                    Some(request.request_uuid.clone()),
                    "thread/resume",
                    json!({"threadId":thread_id,"cwd":request.project_root,"excludeTurns":true,"approvalPolicy":APPROVAL_POLICY,"sandbox":FULL_ACCESS_POLICY}),
                )
                .await
                && is_unmaterialized_thread_error(&error)
            {
                self.mark_unmaterialized_recovery_needs_attention(&request)
                    .await;
                continue;
            }
            let turns = match self.list_turns(client, thread_id).await {
                Ok(turns) => turns,
                Err(error) if is_unmaterialized_thread_error(&error) => {
                    self.mark_unmaterialized_recovery_needs_attention(&request)
                        .await;
                    continue;
                }
                Err(_) => continue,
            };
            let mut recovered = false;
            let mut inspection_failed = false;
            for turn in turns {
                let Some(turn_id) = extract_turn_id(&turn) else {
                    continue;
                };
                if request
                    .turn_id
                    .as_deref()
                    .is_some_and(|expected| expected != turn_id)
                {
                    continue;
                }
                let status = turn_status(&turn).unwrap_or_else(|| "unknown".into());
                let items = match self.list_turn_items(client, thread_id, turn_id).await {
                    Ok(items) => items,
                    Err(_) => {
                        inspection_failed = true;
                        continue;
                    }
                };
                for item in &items {
                    if item.get("clientId").and_then(Value::as_str)
                        == Some(&request.client_user_message_id)
                    {
                        self.persist_item(
                            thread_id.to_owned(),
                            turn_id.to_owned(),
                            item.clone(),
                            true,
                        )
                        .await
                        .ok();
                        self.store
                            .bind_turn(
                                request.request_uuid.clone(),
                                thread_id.to_owned(),
                                turn_id.to_owned(),
                                request.conversation_key.clone(),
                            )
                            .await
                            .ok();
                        self.store
                            .mark_request(
                                request.request_uuid.clone(),
                                if is_terminal_status(&status) {
                                    status.clone()
                                } else {
                                    "running".into()
                                },
                                None,
                            )
                            .await
                            .ok();
                        self.store
                            .record_turn_event(
                                thread_id.to_owned(),
                                turn_id.to_owned(),
                                status.clone(),
                            )
                            .await
                            .ok();
                        recovered = true;
                    }
                }
                if recovered {
                    for item in &items {
                        if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                            && item.get("phase").and_then(Value::as_str) == Some("commentary")
                            && let Some(item_id) = item.get("id").and_then(Value::as_str)
                            && let Err(error) = self
                                .enqueue_progress_update(
                                    thread_id,
                                    turn_id,
                                    item_id,
                                    &item_body(item),
                                )
                                .await
                        {
                            tracing::debug!(%error, thread_id, turn_id, "could not recover a commentary update");
                        }
                    }
                }
                if recovered && is_terminal_status(&status) {
                    let _ = self.deliver_completed(client, thread_id, turn_id).await;
                }
                if recovered {
                    break;
                }
            }
            if !recovered && !inspection_failed {
                self.mark_recovery_needs_attention(
                    &request,
                    "App Server history does not contain this request's input ID. The input outcome is uncertain and was not resent automatically.",
                )
                .await;
            }
        }
    }

    async fn mark_unmaterialized_recovery_needs_attention(&self, request: &RequestRecord) {
        self.mark_recovery_needs_attention(
            request,
            "App Server has no materialized rollout for this session. The previous input outcome is uncertain and was not resent automatically.",
        )
        .await;
    }

    async fn mark_recovery_needs_attention(&self, request: &RequestRecord, reason: &str) {
        if let Err(error) = self
            .store
            .mark_request(
                request.request_uuid.clone(),
                "needs_attention".into(),
                Some(reason.to_owned()),
            )
            .await
        {
            warn!(%error, request_uuid=%request.request_uuid, "could not record unrecoverable App Server session state");
            return;
        }
        warn!(
            request_uuid=%request.request_uuid,
            "request recovery stopped without resending; request needs attention"
        );
        if let Err(error) = self.sync_request_reaction(&request.discord_event_key).await {
            tracing::debug!(%error, request_uuid=%request.request_uuid, "could not show recovery attention state");
        }
    }

    async fn enqueue_progress_update(
        &self,
        thread_id: &str,
        turn_id: &str,
        source_item_id: &str,
        raw_body: &str,
    ) -> Result<()> {
        if source_item_id.trim().is_empty() {
            return Ok(());
        }
        let Some(body) = sanitize_commentary(raw_body) else {
            return Ok(());
        };
        let requests = self
            .store
            .requests_for_turn(thread_id.to_owned(), turn_id.to_owned())
            .await?;
        let Some(first) = requests.first() else {
            return Ok(());
        };
        let parts = if first.conversation_key.starts_with("guild/") {
            vec![(0, body.clone())]
        } else {
            CURRENT_PROGRESS_LAYOUT.parts(&body)
        };
        if parts.is_empty() {
            return Ok(());
        }
        if requests.iter().any(|request| {
            request.conversation_key != first.conversation_key
                || request.channel_id != first.channel_id
                || request.project_root != first.project_root
                || request.project_version != first.project_version
                || !self.request_destination_allowed(request)
        }) || !self.request_destination_allowed(first)
        {
            tracing::debug!(
                thread_id,
                turn_id,
                "commentary progress destination is ambiguous or no longer allowed"
            );
            return Ok(());
        }
        let Ok(channel_id) = first.channel_id.parse::<u64>() else {
            return Ok(());
        };
        let (destination_kind, recipient) =
            conversation_destination(&first.conversation_key, first.author_id.parse::<u64>().ok());
        let mut inserted_any = false;
        for (source_part, commentary_part) in parts {
            inserted_any |= self
                .store
                .record_progress_update(ProgressUpdateDraft {
                    thread_id: thread_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                    source_item_id: source_item_id.to_owned(),
                    source_part,
                    conversation_key: first.conversation_key.clone(),
                    destination_channel: channel_id.to_string(),
                    destination_kind: destination_kind.clone(),
                    recipient_user_id: recipient.map(|value| value.to_string()),
                    dedupe_key: dedupe_key(&commentary_part),
                    body: commentary_part,
                })
                .await?;
        }
        if inserted_any {
            self.flush_progress_updates(Some((thread_id.to_owned(), turn_id.to_owned())))
                .await;
        }
        Ok(())
    }

    fn progress_update_destination_allowed(&self, update: &ProgressUpdateRecord) -> bool {
        match update.destination_kind.as_str() {
            "guild" => self
                .config
                .discord
                .allowed_channel_ids
                .contains(&update.destination_channel),
            "dm" => update.recipient_user_id.as_ref().is_some_and(|recipient| {
                self.config.discord.allowed_dm_user_ids.contains(recipient)
            }),
            _ => false,
        }
    }

    async fn flush_progress_updates(&self, turn_filter: Option<(String, String)>) {
        if !self.startup_recovery_done.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.progress_update_lock.lock().await;
        let updates = match self.store.pending_progress_updates().await {
            Ok(updates) => updates,
            Err(error) => {
                tracing::debug!(%error, "could not load pending commentary updates");
                return;
            }
        };
        for update in updates {
            tracing::debug!(
                thread_id=%update.thread_id,
                turn_id=%update.turn_id,
                item_id=%update.source_item_id,
                sentence_index=update.source_part,
                state=%update.status,
                "dispatching an App Server commentary update"
            );
            if turn_filter.as_ref().is_some_and(|(thread, turn)| {
                thread != &update.thread_id || turn != &update.turn_id
            }) {
                continue;
            }
            if !self.progress_update_destination_allowed(&update) {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            let Ok(channel_id) = update.destination_channel.parse::<u64>() else {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            };
            let requests = match self
                .store
                .requests_for_turn(update.thread_id.clone(), update.turn_id.clone())
                .await
            {
                Ok(requests) => requests,
                Err(error) => {
                    tracing::debug!(%error, update_id=update.id, "could not validate commentary request ownership");
                    continue;
                }
            };
            let Some(first) = requests.first() else {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            };
            if first.conversation_key != update.conversation_key
                || first.channel_id != update.destination_channel
                || requests.iter().any(|request| {
                    request.conversation_key != first.conversation_key
                        || request.channel_id != first.channel_id
                        || request.project_root != first.project_root
                        || request.project_version != first.project_version
                        || !self.request_destination_allowed(request)
                })
            {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            match self.store.claim_progress_update(update.id).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::debug!(%error, update_id=update.id, "could not reserve commentary update delivery");
                    continue;
                }
            }
            let channel = ChannelId::new(channel_id);
            let progress = match self
                .store
                .ensure_turn_progress_message(
                    update.thread_id.clone(),
                    update.turn_id.clone(),
                    update.destination_channel.clone(),
                    update.destination_kind.clone(),
                    update.recipient_user_id.clone(),
                )
                .await
            {
                Ok(progress) => progress,
                Err(error) => {
                    tracing::debug!(%error, update_id=update.id, "could not prepare the turn progress message");
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "failed".into(), None)
                        .await;
                    continue;
                }
            };
            if !progress_destination_matches(&progress, &update) {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            // Legacy turns retain the shared-message sink; new guild turns use the work-thread sink below.
            if progress.finalized {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            let legacy_display = self
                .store
                .turn_uses_legacy_display(update.thread_id.clone(), update.turn_id.clone())
                .await
                .unwrap_or(true);
            if update.destination_kind == "guild" && !legacy_display {
                if !self
                    .deliver_guild_commentary(&update, progress, channel)
                    .await
                {
                    break;
                }
                continue;
            }
            if let Err(error) = self
                .store
                .record_turn_progress_summary(
                    update.thread_id.clone(),
                    update.turn_id.clone(),
                    update.body.clone(),
                )
                .await
            {
                tracing::debug!(%error, update_id=update.id, "could not persist commentary text for the shared progress message");
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            let progress = match self
                .store
                .turn_progress_message(update.thread_id.clone(), update.turn_id.clone())
                .await
            {
                Ok(Some(progress)) => progress,
                Ok(None) => {
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "failed".into(), None)
                        .await;
                    continue;
                }
                Err(error) => {
                    tracing::debug!(%error, update_id=update.id, "could not reload the shared progress message state");
                    continue;
                }
            };
            if progress.finalized {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                continue;
            }
            let delivery = if let Some(message_id) = progress.message_id.as_deref() {
                let Ok(message_id) = message_id.parse::<u64>() else {
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "failed".into(), None)
                        .await;
                    continue;
                };
                if progress.create_state != "created" {
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "uncertain".into(), None)
                        .await;
                    continue;
                }
                if progress.rendered_summary_text.as_deref() == Some(progress.summary_text.as_str())
                {
                    Ok(message_id)
                } else {
                    let edit = channel.edit_message(
                        &self.http,
                        MessageId::new(message_id),
                        EditMessage::new()
                            .content(limit_discord(&progress.summary_text))
                            .allowed_mentions(CreateAllowedMentions::new()),
                    );
                    match tokio::time::timeout(PROGRESS_UPDATE_TIMEOUT, edit).await {
                        Ok(Ok(_)) => {
                            match self
                                .store
                                .mark_turn_progress_message_edited(
                                    update.thread_id.clone(),
                                    update.turn_id.clone(),
                                    message_id.to_string(),
                                    0,
                                    false,
                                    "running".into(),
                                    progress.summary_text.clone(),
                                )
                                .await
                            {
                                Ok(()) => Ok(message_id),
                                Err(error) => {
                                    tracing::debug!(%error, update_id=update.id, "Discord edited the progress message but local delivery state could not be updated");
                                    Err(("uncertain", None))
                                }
                            }
                        }
                        Ok(Err(error)) if discord_serenity_delivery_was_rejected(&error) => {
                            tracing::debug!(%error, update_id=update.id, "Discord rejected a progress message edit");
                            Err(("failed", None))
                        }
                        Ok(Err(error)) => {
                            tracing::debug!(%error, update_id=update.id, "progress message edit outcome is uncertain; no retry was attempted");
                            Err(("uncertain", None))
                        }
                        Err(_) => Err(("uncertain", None)),
                    }
                }
            } else if progress.create_state == "pending" {
                match self
                    .store
                    .claim_turn_progress_message_creation(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                    )
                    .await
                {
                    Ok(true) => {
                        let send = safe_send(&self.http, channel, progress.summary_text.clone());
                        match tokio::time::timeout(PROGRESS_UPDATE_TIMEOUT, send).await {
                            Ok(Ok(message_id)) => {
                                match self
                                    .store
                                    .mark_turn_progress_message_created(
                                        update.thread_id.clone(),
                                        update.turn_id.clone(),
                                        message_id.to_string(),
                                        0,
                                        false,
                                        "running".into(),
                                        progress.summary_text.clone(),
                                    )
                                    .await
                                {
                                    Ok(()) => Ok(message_id),
                                    Err(error) => {
                                        tracing::debug!(%error, update_id=update.id, "Discord created the progress message but local delivery state could not be updated");
                                        let _ = self
                                            .store
                                            .settle_turn_progress_message_creation(
                                                update.thread_id.clone(),
                                                update.turn_id.clone(),
                                                "uncertain".into(),
                                            )
                                            .await;
                                        Err(("uncertain", None))
                                    }
                                }
                            }
                            Ok(Err(error)) if discord_delivery_was_rejected(&error) => {
                                tracing::debug!(%error, update_id=update.id, "Discord rejected progress message creation");
                                let _ = self
                                    .store
                                    .settle_turn_progress_message_creation(
                                        update.thread_id.clone(),
                                        update.turn_id.clone(),
                                        "failed".into(),
                                    )
                                    .await;
                                Err(("failed", None))
                            }
                            Ok(Err(error)) => {
                                tracing::debug!(%error, update_id=update.id, "progress message creation outcome is uncertain; no retry was attempted");
                                let _ = self
                                    .store
                                    .settle_turn_progress_message_creation(
                                        update.thread_id.clone(),
                                        update.turn_id.clone(),
                                        "uncertain".into(),
                                    )
                                    .await;
                                Err(("uncertain", None))
                            }
                            Err(_) => {
                                let _ = self
                                    .store
                                    .settle_turn_progress_message_creation(
                                        update.thread_id.clone(),
                                        update.turn_id.clone(),
                                        "uncertain".into(),
                                    )
                                    .await;
                                Err(("uncertain", None))
                            }
                        }
                    }
                    Ok(false) => Err(("uncertain", None)),
                    Err(error) => {
                        tracing::debug!(%error, update_id=update.id, "could not reserve progress message creation");
                        Err(("failed", None))
                    }
                }
            } else {
                let status = if matches!(progress.create_state.as_str(), "failed") {
                    "failed"
                } else {
                    "uncertain"
                };
                Err((status, None))
            };
            match delivery {
                Ok(message_id) => {
                    if let Err(error) = self
                        .store
                        .finish_progress_update(
                            update.id,
                            "delivered".into(),
                            Some(message_id.to_string()),
                        )
                        .await
                    {
                        tracing::debug!(%error, update_id=update.id, "could not persist progress update delivery result");
                    }
                }
                Err((status, message_id)) => {
                    let _ = self
                        .store
                        .finish_progress_update(update.id, status.into(), message_id)
                        .await;
                }
            }
        }
    }

    async fn deliver_guild_commentary(
        &self,
        update: &ProgressUpdateRecord,
        mut progress: TurnProgressMessage,
        parent_channel: ChannelId,
    ) -> bool {
        if progress.message_id.is_none() {
            if self
                .store
                .record_turn_progress_summary(
                    update.thread_id.clone(),
                    update.turn_id.clone(),
                    update.body.clone(),
                )
                .await
                .is_err()
            {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "failed".into(), None)
                    .await;
                return false;
            }
            progress.summary_text = update.body.clone();
            if progress.create_state != "pending"
                || !self
                    .store
                    .claim_turn_progress_message_creation(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                    )
                    .await
                    .unwrap_or(false)
            {
                let state = if progress.create_state == "failed" {
                    "failed"
                } else {
                    "uncertain"
                };
                let _ = self
                    .store
                    .finish_progress_update(update.id, state.into(), None)
                    .await;
                return false;
            }
            match tokio::time::timeout(
                PROGRESS_UPDATE_TIMEOUT,
                safe_send(&self.http, parent_channel, update.body.clone()),
            )
            .await
            {
                Ok(Ok(message_id)) => {
                    if self
                        .store
                        .mark_turn_progress_message_created(
                            update.thread_id.clone(),
                            update.turn_id.clone(),
                            message_id.to_string(),
                            0,
                            false,
                            "running".into(),
                            update.body.clone(),
                        )
                        .await
                        .is_err()
                    {
                        let _ = self
                            .store
                            .settle_turn_progress_message_creation(
                                update.thread_id.clone(),
                                update.turn_id.clone(),
                                "uncertain".into(),
                            )
                            .await;
                        let _ = self
                            .store
                            .finish_progress_update(update.id, "uncertain".into(), None)
                            .await;
                        return false;
                    }
                }
                Ok(Err(error)) => {
                    let state = if discord_delivery_was_rejected(&error) {
                        "failed"
                    } else {
                        "uncertain"
                    };
                    let _ = self
                        .store
                        .settle_turn_progress_message_creation(
                            update.thread_id.clone(),
                            update.turn_id.clone(),
                            state.into(),
                        )
                        .await;
                    let _ = self
                        .store
                        .finish_progress_update(update.id, state.into(), None)
                        .await;
                    return false;
                }
                Err(_) => {
                    let _ = self
                        .store
                        .settle_turn_progress_message_creation(
                            update.thread_id.clone(),
                            update.turn_id.clone(),
                            "uncertain".into(),
                        )
                        .await;
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "uncertain".into(), None)
                        .await;
                    return false;
                }
            }
            progress = match self
                .store
                .turn_progress_message(update.thread_id.clone(), update.turn_id.clone())
                .await
            {
                Ok(Some(progress)) => progress,
                _ => {
                    let _ = self
                        .store
                        .finish_progress_update(update.id, "uncertain".into(), None)
                        .await;
                    return false;
                }
            };
        }

        let Some(message_id) = progress.message_id.as_deref() else {
            let _ = self
                .store
                .finish_progress_update(update.id, "uncertain".into(), None)
                .await;
            return false;
        };
        let thread_id = if let Some(thread_id) = progress.discord_thread_id.as_deref() {
            Some(thread_id.to_owned())
        } else {
            self.create_or_recover_work_thread(update, &progress, parent_channel, message_id)
                .await
        };
        let Some(thread_id) = thread_id else {
            let current_thread_state = self
                .store
                .turn_progress_message(update.thread_id.clone(), update.turn_id.clone())
                .await
                .ok()
                .flatten()
                .map(|progress| progress.thread_state)
                .unwrap_or_else(|| progress.thread_state.clone());
            let state = if current_thread_state == "failed" {
                "failed"
            } else {
                "uncertain"
            };
            let _ = self
                .store
                .finish_progress_update(update.id, state.into(), None)
                .await;
            return false;
        };
        let Ok(thread_channel_id) = thread_id.parse::<u64>() else {
            let _ = self
                .store
                .finish_progress_update(update.id, "failed".into(), None)
                .await;
            return false;
        };
        match tokio::time::timeout(
            PROGRESS_UPDATE_TIMEOUT,
            safe_send(
                &self.http,
                ChannelId::new(thread_channel_id),
                update.body.clone(),
            ),
        )
        .await
        {
            Ok(Ok(message_id)) => self
                .store
                .finish_progress_update(update.id, "delivered".into(), Some(message_id.to_string()))
                .await
                .is_ok(),
            Ok(Err(error)) => {
                let state = if discord_delivery_was_rejected(&error) {
                    "failed"
                } else {
                    "uncertain"
                };
                let _ = self
                    .store
                    .finish_progress_update(update.id, state.into(), None)
                    .await;
                false
            }
            Err(_) => {
                let _ = self
                    .store
                    .finish_progress_update(update.id, "uncertain".into(), None)
                    .await;
                false
            }
        }
    }

    async fn create_or_recover_work_thread(
        &self,
        update: &ProgressUpdateRecord,
        progress: &TurnProgressMessage,
        parent_channel: ChannelId,
        message_id: &str,
    ) -> Option<String> {
        let message_id = message_id.parse::<u64>().ok()?;
        if matches!(progress.thread_state.as_str(), "uncertain" | "creating") {
            if let Ok(Some(thread_id)) = self
                .recover_work_thread(parent_channel, MessageId::new(message_id))
                .await
                && self
                    .store
                    .mark_discord_thread_created(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                        thread_id.to_string(),
                    )
                    .await
                    .is_ok()
            {
                return Some(thread_id.to_string());
            }
            let _ = self
                .store
                .set_discord_thread_state(
                    update.thread_id.clone(),
                    update.turn_id.clone(),
                    "uncertain".into(),
                )
                .await;
            return None;
        }
        if progress.thread_state != "pending"
            || !self
                .store
                .claim_discord_thread_creation(update.thread_id.clone(), update.turn_id.clone())
                .await
                .unwrap_or(false)
        {
            return None;
        }
        let title = clean_single_line(&progress.summary_text, 95);
        let title = if title.chars().count() < 2 {
            "Codex 답변".to_owned()
        } else {
            title
        };
        let create = parent_channel.create_thread_from_message(
            &self.http,
            MessageId::new(message_id),
            serenity::builder::CreateThread::new(title),
        );
        match tokio::time::timeout(PROGRESS_UPDATE_TIMEOUT, create).await {
            Ok(Ok(thread)) => {
                let id = thread.id.get().to_string();
                if self
                    .store
                    .mark_discord_thread_created(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                        id.clone(),
                    )
                    .await
                    .is_ok()
                {
                    Some(id)
                } else {
                    let recovered = self
                        .recover_work_thread(parent_channel, MessageId::new(message_id))
                        .await
                        .ok()
                        .flatten();
                    if let Some(recovered_id) = recovered
                        && self
                            .store
                            .mark_discord_thread_created(
                                update.thread_id.clone(),
                                update.turn_id.clone(),
                                recovered_id.to_string(),
                            )
                            .await
                            .is_ok()
                    {
                        Some(recovered_id.to_string())
                    } else {
                        let _ = self
                            .store
                            .set_discord_thread_state(
                                update.thread_id.clone(),
                                update.turn_id.clone(),
                                "uncertain".into(),
                            )
                            .await;
                        None
                    }
                }
            }
            Ok(Err(error)) => {
                if let Ok(Some(thread_id)) = self
                    .recover_work_thread(parent_channel, MessageId::new(message_id))
                    .await
                    && self
                        .store
                        .mark_discord_thread_created(
                            update.thread_id.clone(),
                            update.turn_id.clone(),
                            thread_id.to_string(),
                        )
                        .await
                        .is_ok()
                {
                    return Some(thread_id.to_string());
                }
                let state = if discord_serenity_delivery_was_rejected(&error) {
                    "failed"
                } else {
                    "uncertain"
                };
                let _ = self
                    .store
                    .set_discord_thread_state(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                        state.into(),
                    )
                    .await;
                None
            }
            Err(_) => {
                if let Ok(Some(thread_id)) = self
                    .recover_work_thread(parent_channel, MessageId::new(message_id))
                    .await
                    && self
                        .store
                        .mark_discord_thread_created(
                            update.thread_id.clone(),
                            update.turn_id.clone(),
                            thread_id.to_string(),
                        )
                        .await
                        .is_ok()
                {
                    return Some(thread_id.to_string());
                }
                let _ = self
                    .store
                    .set_discord_thread_state(
                        update.thread_id.clone(),
                        update.turn_id.clone(),
                        "uncertain".into(),
                    )
                    .await;
                None
            }
        }
    }

    async fn recover_work_thread(
        &self,
        parent_channel: ChannelId,
        answer_message_id: MessageId,
    ) -> Result<Option<u64>> {
        let channel = match ChannelId::new(answer_message_id.get())
            .to_channel(&self.http)
            .await
        {
            Ok(serenity::model::channel::Channel::Guild(channel)) => channel,
            Ok(_) => return Ok(None),
            Err(error) if error.to_string().contains("404") => return Ok(None),
            Err(error) => return Err(anyhow!("could not verify Discord work thread: {error}")),
        };
        let bot = self.http.get_current_user().await?;
        let is_thread = matches!(
            channel.kind,
            serenity::model::channel::ChannelType::NewsThread
                | serenity::model::channel::ChannelType::PublicThread
                | serenity::model::channel::ChannelType::PrivateThread
        );
        if channel.id.get() == answer_message_id.get()
            && channel.parent_id == Some(parent_channel)
            && channel.owner_id == Some(bot.id)
            && is_thread
        {
            Ok(Some(channel.id.get()))
        } else {
            Ok(None)
        }
    }

    async fn list_turns(&self, client: &AppServerClient, thread_id: &str) -> Result<Vec<Value>> {
        let mut turns = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let mut params = json!({"threadId":thread_id,"limit":APP_SERVER_PAGE_SIZE,"sortDirection":"desc","itemsView":"summary"});
            if let Some(value) = cursor.as_deref() {
                params["cursor"] = json!(value);
            }
            let page = client.call("thread/turns/list", params).await?;
            let entries = page
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("thread/turns/list response has no data array"))?;
            turns.extend(entries.iter().cloned());
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            if next.is_none() {
                break;
            }
            if !seen_cursors.insert(next.clone().unwrap_or_default()) {
                bail!("thread/turns/list repeated a pagination cursor");
            }
            cursor = next;
        }
        Ok(turns)
    }

    async fn list_turn_items(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let mut params = json!({"threadId":thread_id,"turnId":turn_id,"limit":APP_SERVER_PAGE_SIZE,"sortDirection":"asc"});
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
                    .map(|value| value.get("item").cloned().unwrap_or_else(|| value.clone())),
            );
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            if next.is_none() {
                break;
            }
            if !seen_cursors.insert(next.clone().unwrap_or_default()) {
                bail!("thread/items/list repeated a pagination cursor");
            }
            cursor = next;
        }
        Ok(items)
    }

    async fn deliver_completed(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<()> {
        let requests = self
            .store
            .requests_for_turn(thread_id.to_owned(), turn_id.to_owned())
            .await?;
        if requests.is_empty() {
            return Ok(());
        }
        let items = self.list_turn_items(client, thread_id, turn_id).await?;
        let mut matched = Vec::new();
        for request in &requests {
            let found = items
                .iter()
                .filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("userMessage")
                        && item.get("clientId").and_then(Value::as_str)
                            == Some(request.client_user_message_id.as_str())
                })
                .collect::<Vec<_>>();
            if found.len() != 1 {
                self.store.mark_request(request.request_uuid.clone(),"uncertain".into(),Some("clientUserMessageId could not be mapped to exactly one userMessage item".into())).await?;
                self.apply_request_reaction(request, REACTION_ATTENTION)
                    .await;
                return Ok(());
            }
            let item = found[0];
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("userMessage item had no id"))?;
            self.store
                .record_item(
                    thread_id.to_owned(),
                    turn_id.to_owned(),
                    item_id.to_owned(),
                    "userMessage".into(),
                    None,
                    Some(request.client_user_message_id.clone()),
                    item_body(item),
                    true,
                )
                .await?;
            matched.push(request.clone());
        }
        for item in &items {
            if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                && item.get("phase").and_then(Value::as_str) == Some("commentary")
                && let Some(item_id) = item.get("id").and_then(Value::as_str)
            {
                self.enqueue_progress_update(thread_id, turn_id, item_id, &item_body(item))
                    .await?;
            }
        }
        self.flush_progress_updates(Some((thread_id.to_owned(), turn_id.to_owned())))
            .await;
        let terminal = self.list_turns(client, thread_id).await?;
        let Some(turn) = terminal
            .iter()
            .find(|turn| extract_turn_id(turn) == Some(turn_id))
        else {
            return Ok(());
        };
        let Some(terminal_status) = turn_status(turn) else {
            return Ok(());
        };
        if !is_terminal_status(&terminal_status) {
            return Ok(());
        }
        self.store
            .record_turn_event(
                thread_id.to_owned(),
                turn_id.to_owned(),
                terminal_status.clone(),
            )
            .await?;
        if !matches!(terminal_status.as_str(), "completed" | "complete") {
            let label =
                if terminal_status.contains("interrupt") || terminal_status.contains("cancel") {
                    "Codex 작업이 중단되었습니다."
                } else {
                    "Codex 작업이 실패했습니다."
                };
            self.enqueue_and_dispatch(
                client,
                thread_id,
                turn_id,
                &matched,
                label.to_owned(),
                "status",
                if label.contains("중단") {
                    "interrupted"
                } else {
                    "failed"
                },
            )
            .await?;
            return Ok(());
        }
        let final_items = select_final_answers(&items, Some(turn));
        let answer = final_items
            .iter()
            .map(item_body)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if answer.trim().is_empty() {
            self.enqueue_and_dispatch(
                client,
                thread_id,
                turn_id,
                &matched,
                "Codex 작업은 끝났지만 답변 본문을 확인하지 못했습니다.".into(),
                "missing-answer",
                "needs_attention",
            )
            .await?;
            return Ok(());
        }
        let source_id = final_items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(",");
        self.enqueue_and_dispatch(
            client,
            thread_id,
            turn_id,
            &matched,
            answer,
            &source_id,
            "completed",
        )
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn enqueue_and_dispatch(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        turn_id: &str,
        requests: &[RequestRecord],
        answer: String,
        source_id: &str,
        terminal_state: &str,
    ) -> Result<()> {
        let first = requests
            .first()
            .ok_or_else(|| anyhow!("turn has no correlated request"))?;
        if requests.iter().any(|request| {
            request.conversation_key != first.conversation_key
                || request.channel_id != first.channel_id
        }) {
            for request in requests {
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        "needs_attention".into(),
                        Some("turn has more than one Discord destination".into()),
                    )
                    .await?;
                self.apply_request_reaction(request, REACTION_ATTENTION)
                    .await;
            }
            return Ok(());
        }
        let channel = first
            .channel_id
            .parse::<u64>()
            .context("stored Discord destination is invalid")?;
        let (kind, recipient) =
            conversation_destination(&first.conversation_key, first.author_id.parse::<u64>().ok());
        let drafts = split_message(&answer, 1850)
            .into_iter()
            .enumerate()
            .map(|(part_order, body)| OutboxDraft {
                group_id: format!("{thread_id}:{turn_id}"),
                part_order,
                source_item_id: source_id.to_owned(),
                destination_channel: channel.to_string(),
                destination_kind: kind.clone(),
                recipient_user_id: recipient.map(|value| value.to_string()),
                body,
            })
            .collect();
        self.flush_progress_updates(Some((thread_id.to_owned(), turn_id.to_owned())))
            .await;
        let legacy_display = self
            .store
            .turn_uses_legacy_display(thread_id.to_owned(), turn_id.to_owned())
            .await
            .unwrap_or(true);
        let has_work_thread = kind == "guild"
            && !legacy_display
            && self
                .store
                .turn_progress_message(thread_id.to_owned(), turn_id.to_owned())
                .await?
                .is_some_and(|progress| progress.discord_thread_id.is_some());
        let thread_attachment_paths: Vec<String> = thread_markdown_attachments(
            &kind,
            has_work_thread,
            &answer,
            Path::new(&first.project_root),
        )
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
        let commentary_uncertain = first.conversation_key.starts_with("guild/")
            && !legacy_display
            && self
                .store
                .turn_has_discord_thread(thread_id.to_owned(), turn_id.to_owned())
                .await
                .unwrap_or(false)
            && self
                .store
                .turn_commentary_is_uncertain(thread_id.to_owned(), turn_id.to_owned())
                .await
                .unwrap_or(true);
        let group_id = format!("{thread_id}:{turn_id}");
        if has_work_thread {
            // Keep the full final answer in the parent channel and its work thread.
            if thread_attachment_paths.is_empty() {
                self.store.enqueue_outbox_with_parent_copy(drafts).await?;
            } else {
                self.store
                    .enqueue_outbox_with_parent_copy_and_thread_attachments(
                        drafts,
                        thread_attachment_paths,
                    )
                    .await?;
            }
        } else {
            self.store.enqueue_outbox(drafts).await?;
        }
        if commentary_uncertain {
            self.store
                .mark_outbox_group_uncertain(group_id.clone())
                .await?;
        }
        self.flush_outbox_inner(false).await;
        let group_state = self.store.outbox_group_state(group_id).await?;
        if group_state == "delivered" {
            for request in requests {
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        terminal_state.to_owned(),
                        None,
                    )
                    .await?;
                self.apply_request_reactions(
                    request,
                    request_status_reactions(terminal_state).unwrap_or(REACTIONS_DELIVERED),
                )
                .await;
            }
        } else if group_state == "uncertain" {
            for request in requests {
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        "uncertain".into(),
                        Some(
                            "Discord delivery outcome is uncertain; no retry was attempted".into(),
                        ),
                    )
                    .await?;
                self.apply_request_reaction(request, REACTION_ATTENTION)
                    .await;
            }
        } else if group_state == "failed" {
            for request in requests {
                self.store
                    .mark_request(
                        request.request_uuid.clone(),
                        "failed".into(),
                        Some("Discord delivery failed before all answer parts were sent".into()),
                    )
                    .await?;
                self.apply_request_reaction(request, REACTION_ATTENTION)
                    .await;
            }
        }
        if matches!(group_state.as_str(), "delivered" | "failed" | "uncertain") {
            let mut delivery_state = group_state.clone();
            if group_state == "failed"
                && let Ok(Some(progress)) = self
                    .store
                    .turn_progress_message(thread_id.to_owned(), turn_id.to_owned())
                    .await
                && !progress.finalized
                && let Some(message_id) = progress.message_id.as_deref()
            {
                let detail = if kind == "dm" {
                    "DM 답변 전송 실패"
                } else {
                    "채널 답변 전송 실패"
                };
                let content = format!("❌ {detail}");
                if let Err(error) = self
                    .edit_answer_status(&progress, message_id, content)
                    .await
                {
                    tracing::debug!(%error, thread_id, turn_id, "could not update the Discord answer message status");
                    delivery_state = if discord_delivery_was_rejected(&error) {
                        "failed".into()
                    } else {
                        "uncertain".into()
                    };
                }
            }
            self.store
                .finalize_turn_delivery(thread_id.to_owned(), turn_id.to_owned(), delivery_state)
                .await?;
            self.advance_queue_if_idle(client, thread_id, &first.conversation_key)
                .await;
        }
        let _ = client;
        Ok(())
    }

    async fn edit_answer_status(
        &self,
        progress: &TurnProgressMessage,
        message_id: &str,
        content: String,
    ) -> Result<()> {
        let channel_id = progress
            .channel_id
            .as_deref()
            .ok_or_else(|| anyhow!("answer message has no parent channel"))?
            .parse::<u64>()
            .context("answer parent channel ID is invalid")?;
        let message_id = message_id
            .parse::<u64>()
            .context("answer message ID is invalid")?;
        let edit = ChannelId::new(channel_id).edit_message(
            &self.http,
            MessageId::new(message_id),
            EditMessage::new()
                .content(content)
                .allowed_mentions(CreateAllowedMentions::new()),
        );
        match tokio::time::timeout(PROGRESS_UPDATE_TIMEOUT, edit).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(anyhow!("Discord answer status edit failed: {error}")),
            Err(_) => Err(anyhow!("Discord answer status edit timed out")),
        }
    }

    async fn advance_queue_if_idle(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        conversation_key: &str,
    ) {
        let session_guard = self.session_lock(thread_id).await;
        if self
            .store
            .session_delivery_pending(thread_id.to_owned(), conversation_key.to_owned())
            .await
            .unwrap_or(true)
        {
            return;
        }
        let request = match self
            .store
            .next_queued_request(thread_id.to_owned(), conversation_key.to_owned())
            .await
        {
            Ok(Some(request)) => request,
            _ => return,
        };
        let project_root = Path::new(&request.project_root);
        match client.thread_is_in_project(thread_id, project_root).await {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                let _ = self
                    .store
                    .mark_request(
                        request.request_uuid,
                        "session_missing".into(),
                        Some(
                            "queued request session no longer belongs to its receipt project"
                                .into(),
                        ),
                    )
                    .await;
                return;
            }
        }
        let thread_status = match client.read_thread(thread_id).await {
            Ok(read) => thread_status(read.get("thread").unwrap_or(&read)).unwrap_or_default(),
            Err(_) => return,
        };
        if thread_status.eq_ignore_ascii_case("active")
            || thread_status.eq_ignore_ascii_case("inProgress")
        {
            if let Ok(Some(active)) = self.store.active_turn(thread_id.to_owned()).await
                && active.conversation_key.as_deref() == Some(conversation_key)
            {
                return;
            }
            let _ = self
                .store
                .mark_request(
                    request.request_uuid.clone(),
                    "blocked_busy".into(),
                    Some(
                        "the session became active in another Discord conversation or Codex app"
                            .into(),
                    ),
                )
                .await;
            if let Ok(channel_id) = request.channel_id.parse::<u64>() {
                let _ = safe_send(
                    &self.http,
                    ChannelId::new(channel_id),
                    "대기 중 세션이 다른 Discord 대화 또는 Codex 앱에서 사용되기 시작해 요청을 실행하지 않았습니다."
                        .into(),
                )
                .await;
            }
            return;
        }
        if !self
            .store
            .claim_queued_request(request.request_uuid.clone())
            .await
            .unwrap_or(false)
        {
            return;
        }
        let attachments = match self
            .store
            .request_attachments(request.request_uuid.clone())
            .await
        {
            Ok(attachments) => attachments,
            Err(error) => {
                let _ = self
                    .store
                    .mark_request(
                        request.request_uuid.clone(),
                        "failed".into(),
                        Some("could not restore queued attachments".into()),
                    )
                    .await;
                tracing::warn!(%error, request=%request.request_uuid, "could not restore queued attachments");
                return;
            }
        };
        let preference_patch =
            serde_json::from_str::<ThreadPreferencePatch>(&request.preference_patch)
                .unwrap_or_default();
        let (Ok(channel_id), Ok(author_id)) = (
            request.channel_id.parse::<u64>(),
            request.author_id.parse::<u64>(),
        ) else {
            let _ = self
                .store
                .mark_request(
                    request.request_uuid,
                    "failed".into(),
                    Some("queued destination or author ID is invalid".into()),
                )
                .await;
            return;
        };
        let conversation = Conversation {
            key: request.conversation_key.clone(),
            channel_id,
            author_id,
            kind: if request.conversation_key.starts_with("dm/") {
                "dm"
            } else {
                "guild"
            }
            .into(),
        };
        let result = self
            .send_in_session_with_preferences(
                client,
                &request,
                &conversation,
                thread_id,
                &request.input_body,
                &attachments,
                preference_patch,
                None,
            )
            .await;
        drop(session_guard);
        if let Err(error) = result {
            let _ = self
                .store
                .settle_submission_failure(
                    request.request_uuid.clone(),
                    "queued request could not be sent to App Server".into(),
                )
                .await;
            warn!(%error, request=%request.request_uuid, "queued request failed");
        } else if let Ok(Some(updated)) = self
            .store
            .request_by_event_key(request.discord_event_key.clone())
            .await
            && let (Some(bound_thread), Some(turn_id)) =
                (updated.thread_id.as_deref(), updated.turn_id.as_deref())
            && matches!(updated.status.as_str(), "running" | "accepted")
            && let Err(error) =
                Box::pin(self.deliver_completed(client, bound_thread, turn_id)).await
        {
            warn!(%error, request=%request.request_uuid, "could not check queued turn completion");
        }
    }

    pub async fn flush_outbox(&self) {
        self.flush_outbox_inner(true).await;
    }

    async fn flush_outbox_inner(&self, sync_reactions: bool) {
        if !self.startup_recovery_done.load(Ordering::Acquire) {
            return;
        }
        let _outbox_guard = self.outbox_lock.lock().await;
        let mut groups = HashSet::new();
        'drain: loop {
            let Ok(entries) = self.store.pending_outbox().await else {
                return;
            };
            if entries.is_empty() {
                break;
            }
            for entry in entries {
                groups.insert(entry.group_id.clone());
                tracing::debug!(
                    group_id = %entry.group_id,
                    part_order = entry.part_order,
                    "dispatching persisted Discord outbox part"
                );
                if !self.destination_allowed(&entry) {
                    let _ = self
                        .store
                        .set_outbox_state(entry.id, "failed".into(), None)
                        .await;
                    continue;
                }
                if self
                    .store
                    .set_outbox_state(entry.id, "sending".into(), None)
                    .await
                    .is_err()
                {
                    return;
                }
                let parent_channel = match entry.destination_channel.parse::<u64>() {
                    Ok(value) => ChannelId::new(value),
                    Err(_) => {
                        let _ = self
                            .store
                            .set_outbox_state(entry.id, "failed".into(), None)
                            .await;
                        continue;
                    }
                };
                let _progress_guard = if entry.part_order == 0 {
                    Some(self.progress_update_lock.lock().await)
                } else {
                    None
                };
                let delivery_channel = entry
                    .delivery_channel
                    .as_deref()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(ChannelId::new)
                    .unwrap_or(parent_channel);
                let edited_progress = if entry.part_order == 0 && entry.delivery_channel.is_none() {
                    self.try_edit_progress_message(&entry, parent_channel).await
                } else {
                    false
                };
                if edited_progress {
                    continue;
                }
                let delivery = if entry.attachment_paths.is_empty() {
                    safe_send(&self.http, delivery_channel, entry.body.clone()).await
                } else if entry.destination_kind == "guild" && entry.delivery_channel.is_some() {
                    safe_send_with_attachments(
                        &self.http,
                        delivery_channel,
                        entry.body.clone(),
                        &entry.attachment_paths,
                    )
                    .await
                } else {
                    Err(anyhow!(
                        "automatic Markdown attachments require a guild work thread"
                    ))
                };
                match delivery {
                    Ok(message_id) => {
                        if self
                            .settle_final_outbox_state(
                                &entry,
                                "delivered",
                                Some(message_id.to_string()),
                            )
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let state = if discord_delivery_was_rejected(&error) {
                            "failed"
                        } else {
                            "uncertain"
                        };
                        let _ = self.settle_final_outbox_state(&entry, state, None).await;
                        break 'drain;
                    }
                }
            }
        }
        if sync_reactions {
            for group in groups {
                if let Err(error) = self.sync_group_reaction(&group).await {
                    tracing::debug!(%error, group_id=%group, "could not synchronize recovered Discord status reaction");
                }
            }
        }
    }

    async fn settle_final_outbox_state(
        &self,
        entry: &OutboxEntry,
        state: &str,
        message_id: Option<String>,
    ) -> Result<()> {
        self.store
            .set_outbox_state(entry.id, state.to_owned(), message_id)
            .await
    }

    async fn try_edit_progress_message(&self, entry: &OutboxEntry, channel: ChannelId) -> bool {
        let Some((thread_id, turn_id)) = entry.group_id.split_once(':') else {
            return false;
        };
        let Ok(Some(progress)) = self
            .store
            .turn_progress_message(thread_id.to_owned(), turn_id.to_owned())
            .await
        else {
            return false;
        };
        let Some(message_id) = progress.message_id.as_deref() else {
            return false;
        };
        if progress.finalized
            || progress.channel_id.as_deref() != Some(entry.destination_channel.as_str())
            || progress.destination_kind.as_deref() != Some(entry.destination_kind.as_str())
            || progress.recipient_user_id.as_deref() != entry.recipient_user_id.as_deref()
            || progress.create_state != "created"
            || !self.progress_message_destination_allowed(&progress)
        {
            return false;
        }
        let Ok(message_id) = message_id.parse::<u64>() else {
            return false;
        };
        let edit = channel.edit_message(
            &self.http,
            MessageId::new(message_id),
            EditMessage::new()
                .content(limit_discord(&entry.body))
                .allowed_mentions(CreateAllowedMentions::new()),
        );
        match tokio::time::timeout(PROGRESS_UPDATE_TIMEOUT, edit).await {
            Ok(Ok(_)) => {
                if let Err(error) = self
                    .store
                    .mark_outbox_delivered_by_edit(
                        entry.id,
                        thread_id.to_owned(),
                        turn_id.to_owned(),
                        message_id.to_string(),
                    )
                    .await
                {
                    tracing::debug!(%error, outbox_id=entry.id, "Discord final answer edit succeeded but local delivery state could not be updated");
                    let _ = self
                        .settle_final_outbox_state(entry, "uncertain", None)
                        .await;
                }
                true
            }
            Ok(Err(error)) if discord_serenity_delivery_was_rejected(&error) => {
                tracing::debug!(%error, outbox_id=entry.id, "Discord rejected the progress message final edit; sending the final answer as a new message");
                false
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, outbox_id=entry.id, "final edit outcome is uncertain; no separate answer message was sent");
                let _ = self
                    .settle_final_outbox_state(entry, "uncertain", None)
                    .await;
                true
            }
            Err(_) => {
                tracing::debug!(
                    outbox_id = entry.id,
                    "final edit timed out; no separate answer message was sent"
                );
                let _ = self
                    .settle_final_outbox_state(entry, "uncertain", None)
                    .await;
                true
            }
        }
    }

    async fn sync_group_reaction(&self, group_id: &str) -> Result<()> {
        let Some((thread_id, turn_id)) = group_id.split_once(':') else {
            return Ok(());
        };
        let state = self.store.outbox_group_state(group_id.to_owned()).await?;
        let reactions = match state.as_str() {
            "delivered" => REACTIONS_DELIVERED,
            "uncertain" | "failed" => REACTIONS_ATTENTION,
            _ => return Ok(()),
        };
        let requests = self
            .store
            .requests_for_turn(thread_id.to_owned(), turn_id.to_owned())
            .await?;
        for request in &requests {
            self.apply_request_reactions(request, reactions).await;
        }
        Ok(())
    }

    fn destination_allowed(&self, entry: &OutboxEntry) -> bool {
        match entry.destination_kind.as_str() {
            "guild" => self
                .config
                .discord
                .allowed_channel_ids
                .iter()
                .any(|id| id == &entry.destination_channel),
            "dm" => entry.recipient_user_id.as_ref().is_some_and(|recipient| {
                self.config.discord.allowed_dm_user_ids.contains(recipient)
            }),
            _ => false,
        }
    }

    fn progress_message_destination_allowed(&self, progress: &TurnProgressMessage) -> bool {
        let Some(channel_id) = progress.channel_id.as_deref() else {
            return false;
        };
        match progress.destination_kind.as_deref() {
            Some("guild") => self
                .config
                .discord
                .allowed_channel_ids
                .contains(&channel_id.to_owned()),
            Some("dm") => progress
                .recipient_user_id
                .as_ref()
                .is_some_and(|recipient| {
                    self.config.discord.allowed_dm_user_ids.contains(recipient)
                }),
            _ => false,
        }
    }

    fn request_destination_allowed(&self, request: &RequestRecord) -> bool {
        if request.conversation_key.starts_with("dm/") {
            self.config
                .discord
                .allowed_dm_user_ids
                .contains(&request.author_id)
        } else {
            self.config
                .discord
                .allowed_channel_ids
                .contains(&request.channel_id)
        }
    }

    pub async fn begin_file_delivery(
        &self,
        conversation: &Conversation,
        expected_project_version: i64,
        event_key: String,
        requested_path: &str,
        channel_id: u64,
    ) -> Result<(PathBuf, bool)> {
        let _project_guard = self.project_lock(&conversation.key).await;
        let project = self.load_project_snapshot(conversation).await?;
        if project.project_version != expected_project_version {
            bail!(
                "이 파일 모달을 연 뒤 대화의 프로젝트가 바뀌었습니다. `/file`을 다시 실행하세요."
            );
        }
        let path = crate::files::requested_file_path(&project.project_root, requested_path);
        let inserted = self
            .store
            .record_file_delivery_in_project(
                event_key,
                path.to_string_lossy().into_owned(),
                channel_id.to_string(),
                conversation.key.clone(),
                project.project_root.to_string_lossy().into_owned(),
                project.project_version,
            )
            .await?;
        Ok((path, inserted))
    }

    pub async fn file_delivery_state(
        &self,
        event_key: String,
        state: &str,
        message_id: Option<u64>,
    ) -> Result<()> {
        self.store
            .mark_file_delivery(
                event_key,
                state.to_owned(),
                message_id.map(|value| value.to_string()),
            )
            .await
    }
}

fn build_user_input(body: &str, attachments: &[CachedAttachment]) -> Vec<Value> {
    let mut text = crate::files::compose_prompt(body, attachments);
    let mut images = Vec::new();
    for attachment in attachments {
        let is_image = attachment
            .content_type
            .as_deref()
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
            || attachment
                .path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| {
                    matches!(
                        extension.to_ascii_lowercase().as_str(),
                        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
                    )
                });
        if is_image {
            images.push(json!({"type":"localImage","path":attachment.path.to_string_lossy()}));
        }
    }
    if text.trim().is_empty() && !images.is_empty() {
        text = "첨부한 이미지를 확인하고 필요한 작업을 수행하세요.".to_owned();
    }
    let mut inputs = Vec::new();
    if !text.trim().is_empty() {
        inputs.push(json!({"type":"text","text":text}));
    }
    inputs.extend(images);
    inputs
}

fn select_final_answers(items: &[Value], turn: Option<&Value>) -> Vec<Value> {
    let final_items = items
        .iter()
        .filter(|item| {
            item.get("type").and_then(Value::as_str) == Some("agentMessage")
                && item.get("phase").and_then(Value::as_str) == Some("final_answer")
        })
        .cloned()
        .collect::<Vec<_>>();
    if !final_items.is_empty() {
        return final_items;
    }
    if let Some(partial) = turn
        .and_then(|turn| turn.get("partialAnswer"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        return vec![json!({"type":"agentMessage","text":partial})];
    }
    let last = items.iter().rev().find(|item| {
        item.get("type").and_then(Value::as_str) == Some("agentMessage")
            && item.get("phase").is_none()
            && !item_body(item).trim().is_empty()
    });
    last.cloned().into_iter().collect()
}

fn extract_thread_id(value: &Value) -> Option<&str> {
    value
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .or_else(|| value.get("threadId").and_then(Value::as_str))
        .or_else(|| value.get("id").and_then(Value::as_str))
}

fn extract_turn_id(value: &Value) -> Option<&str> {
    value
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .or_else(|| value.get("turnId").and_then(Value::as_str))
        .or_else(|| value.get("id").and_then(Value::as_str))
}

fn extract_response_id(value: &Value) -> Option<&str> {
    extract_turn_id(value).or_else(|| extract_thread_id(value))
}

fn thread_status(value: &Value) -> Option<String> {
    value
        .pointer("/thread/status/type")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .pointer("/thread/status/state")
                .and_then(Value::as_str)
        })
        .or_else(|| value.pointer("/status/type").and_then(Value::as_str))
        .or_else(|| value.get("status").and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

fn sessions_from_threads(threads: Vec<Value>, project_root: &Path) -> Vec<SessionSummary> {
    threads
        .into_iter()
        .filter_map(|thread| {
            let cwd = thread.get("cwd").and_then(Value::as_str);
            if !cwd.is_some_and(|cwd| same_project_path(cwd, project_root))
                || thread.get("archived").and_then(Value::as_bool) == Some(true)
                || thread
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|source| source.starts_with("subAgent"))
            {
                return None;
            }
            let id = thread
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            let title = ["title", "name"]
                .into_iter()
                .find_map(|field| {
                    thread
                        .get(field)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                })
                .unwrap_or_default();
            let preview = thread
                .get("preview")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_default();
            Some(SessionSummary {
                id: id.to_owned(),
                title: clean_single_line(title, 80),
                preview: clean_single_line(preview, 180),
                status: thread_status(&thread).unwrap_or_else(|| "unknown".to_owned()),
            })
        })
        .collect()
}

fn resolve_session_reference_in_list(
    sessions: &[SessionSummary],
    reference: &str,
) -> Result<SessionSummary> {
    let reference = reference.trim();
    if reference.is_empty() {
        bail!("세션 제목이나 preview를 입력하세요.");
    }
    if let Some(session) = sessions.iter().find(|session| session.id == reference) {
        return Ok(session.clone());
    }

    let normalized = normalize_session_text(reference);
    let exact = sessions
        .iter()
        .filter(|session| {
            [session.title.as_str(), session.preview.as_str()]
                .into_iter()
                .any(|candidate| {
                    !candidate.trim().is_empty() && normalize_session_text(candidate) == normalized
                })
        })
        .collect::<Vec<_>>();
    let matches = if exact.is_empty() && normalized.chars().count() >= 3 {
        sessions
            .iter()
            .filter(|session| {
                [session.title.as_str(), session.preview.as_str()]
                    .into_iter()
                    .any(|candidate| {
                        !candidate.trim().is_empty()
                            && normalize_session_text(candidate).contains(&normalized)
                    })
            })
            .collect::<Vec<_>>()
    } else {
        exact
    };
    match matches.as_slice() {
        [session] => Ok((*session).clone()),
        [] => {
            bail!("세션 제목이나 preview와 일치하는 항목이 없습니다. `/sessions`에서 확인하세요.")
        }
        _ => {
            let choices = matches
                .iter()
                .take(5)
                .map(|session| session.display_label())
                .collect::<Vec<_>>()
                .join("; ");
            bail!("여러 세션이 일치합니다: {choices}. 제목이나 preview를 더 구체적으로 입력하세요.")
        }
    }
}

fn normalize_session_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn turn_status(value: &Value) -> Option<String> {
    value
        .pointer("/status/type")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/turn/status/type").and_then(Value::as_str))
        .or_else(|| value.get("status").and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

fn item_body(item: &Value) -> String {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(content) = item.get("content").and_then(Value::as_array) {
        return content
            .iter()
            .filter_map(|entry| entry.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "active" | "inProgress" | "running")
}
fn is_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "complete" | "failed" | "interrupted" | "cancelled" | "needs_attention"
    )
}

fn is_definite_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<RpcFailure>()
            .is_some_and(|failure| failure.code != -1)
    })
}

fn is_unmaterialized_thread_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<RpcFailure>()
            .is_some_and(RpcFailure::is_unmaterialized_thread)
    })
}

fn is_thread_not_loaded_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<RpcFailure>()
            .is_some_and(RpcFailure::is_thread_not_loaded)
    })
}

async fn persist_rpc_before_write<T, F, Fut>(
    store: &BridgeStore,
    request_uuid: Option<String>,
    generation: String,
    rpc_id: String,
    method: String,
    send: F,
) -> Result<T>
where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = T> + Send,
    T: Send,
{
    store
        .record_rpc_before_send(request_uuid, generation, rpc_id, method)
        .await?;
    Ok(send().await)
}

#[cfg(test)]
mod rpc_persistence_tests {
    use super::persist_rpc_before_write;
    use crate::store::BridgeStore;
    use rusqlite::Connection;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use uuid::Uuid;

    #[tokio::test]
    async fn failed_rpc_intent_persistence_prevents_app_server_write() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-rpc-intent-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        std::fs::create_dir_all(&data_dir)?;
        let database_path = data_dir.join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "test-backend").await?;
        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "CREATE TRIGGER fail_rpc_intent BEFORE INSERT ON rpc_commands \
             BEGIN SELECT RAISE(FAIL, 'synthetic rpc intent persistence failure'); END;",
        )?;
        drop(connection);

        let write_called = Arc::new(AtomicBool::new(false));
        let write_observer = write_called.clone();
        let result = persist_rpc_before_write(
            &store,
            None,
            "generation-1".into(),
            "1".into(),
            "turn/start".into(),
            move || async move {
                write_observer.store(true, Ordering::SeqCst);
                Ok::<(), anyhow::Error>(())
            },
        )
        .await;

        assert!(result.is_err());
        assert!(!write_called.load(Ordering::SeqCst));
        drop(store);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}

#[cfg(test)]
mod session_creation_recovery_tests {
    use super::{BridgeService, Conversation, SubmitInput};
    use crate::app_server::client::{AppServerClient, mock_rpc_client};
    use crate::config::{
        AppConfig, AppServerConfig, BehaviorConfig, DiscordConfig, ResolvedConfig,
    };
    use crate::store::{BridgeStore, RequestInput, ThreadPreferencePatch};
    use anyhow::Context;
    use futures_util::{SinkExt, StreamExt};
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use serenity::http::HttpBuilder;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use uuid::Uuid;

    struct ExistingThreadFixture {
        service: Arc<BridgeService>,
        store: BridgeStore,
        client: AppServerClient,
        _events: mpsc::Receiver<crate::app_server::client::Incoming>,
        peer: WebSocketStream<DuplexStream>,
    }

    fn test_config(project_root: &std::path::Path) -> (AppConfig, ResolvedConfig) {
        let data_dir = project_root
            .parent()
            .unwrap_or(project_root)
            .join("central-data");
        (
            AppConfig {
                schema_version: crate::config::SCHEMA_VERSION,
                default_project_root: project_root.to_string_lossy().into_owned(),
                discord: DiscordConfig {
                    token: String::new(),
                    allowed_channel_ids: vec!["123".into(), "456".into()],
                    allowed_dm_user_ids: Vec::new(),
                },
                app_server: AppServerConfig {
                    codex_executable: String::new(),
                    codex_home: String::new(),
                    socket_path: String::new(),
                    model: String::new(),
                    reasoning_effort: String::new(),
                    connect_timeout_seconds: 10,
                    request_timeout_seconds: 3,
                },
                behavior: BehaviorConfig::default(),
            },
            ResolvedConfig {
                project_root: project_root.to_path_buf(),
                data_dir,
                codex_executable: PathBuf::new(),
                codex_home: PathBuf::new(),
                socket_path: None,
                model: None,
            },
        )
    }

    #[tokio::test]
    async fn project_assignment_waits_for_confirmation_and_rejects_stale_or_failed_changes()
    -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-project-route-{}", Uuid::new_v4()));
        let default_root = root.join("default");
        let other_existing = root.join("other-existing");
        fs::create_dir_all(&default_root)?;
        fs::create_dir_all(&other_existing)?;
        let central = root.join("central-data");
        fs::create_dir_all(&central)?;
        let store =
            BridgeStore::open(&central.join("state.sqlite"), &default_root, "test-backend").await?;
        let (config, mut resolved) = test_config(&default_root);
        resolved.data_dir = central;
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?;
        let first = Conversation {
            key: "guild/101".into(),
            channel_id: 101,
            author_id: 900,
            kind: "guild".into(),
        };
        let second = Conversation {
            key: "guild/202".into(),
            channel_id: 202,
            author_id: 900,
            kind: "guild".into(),
        };
        let initial = service.project_snapshot(&first).await?;
        let second_initial = service.project_snapshot(&second).await?;
        let nested_new = root.join("created").join("deep").join("project");
        assert_eq!(
            service
                .assign_project(&first, &nested_new, initial.project_version, false)
                .await?,
            super::ProjectAssignment::NeedsConfirmation(nested_new.clone())
        );
        assert!(
            !nested_new.exists(),
            "confirmation must precede directory creation"
        );

        let selected = service
            .assign_project(&first, &nested_new, initial.project_version, true)
            .await?;
        let canonical_new = nested_new.canonicalize()?;
        assert_eq!(
            selected,
            super::ProjectAssignment::Selected(canonical_new.clone())
        );
        assert!(canonical_new.is_dir());
        let after_create = service.project_snapshot(&first).await?;
        assert_eq!(after_create.project_version, initial.project_version + 1);
        assert_eq!(after_create.project_root, canonical_new);
        assert_eq!(service.project_snapshot(&second).await?, second_initial);

        let stale_target = root.join("must-not-be-created");
        assert!(
            service
                .assign_project(&first, &stale_target, initial.project_version, true)
                .await
                .is_err()
        );
        assert!(!stale_target.exists());

        assert!(
            store
                .select_thread_in_project(
                    first.key.clone(),
                    "thread-in-new-project".into(),
                    first.channel_id.to_string(),
                    first.kind.clone(),
                    after_create.project_root.to_string_lossy().into_owned(),
                    after_create.project_version,
                )
                .await?
        );
        let next = service
            .assign_project(&first, &other_existing, after_create.project_version, false)
            .await?;
        assert_eq!(
            next,
            super::ProjectAssignment::Selected(other_existing.canonicalize()?)
        );
        assert_eq!(store.selected_thread(first.key.clone()).await?, None);
        let file_receipt_project = service.project_snapshot(&first).await?;
        let (file_path, file_inserted) = service
            .begin_file_delivery(
                &first,
                file_receipt_project.project_version,
                "file:receipt-project".into(),
                "report.txt",
                first.channel_id,
            )
            .await?;
        assert!(file_inserted);
        assert_eq!(
            file_path,
            file_receipt_project.project_root.join("report.txt")
        );
        assert!(
            service
                .begin_file_delivery(
                    &first,
                    initial.project_version,
                    "file:stale-modal".into(),
                    "report.txt",
                    first.channel_id,
                )
                .await
                .is_err()
        );
        assert!(
            store
                .file_delivery_by_event_key("file:stale-modal".into())
                .await?
                .is_none()
        );
        let stale_submit = service
            .submit(SubmitInput {
                event_key: "modal:stale-project-version".into(),
                conversation: first.clone(),
                body: "must not be accepted".into(),
                attachments: Vec::new(),
                explicit_thread_id: None,
                new_session_title: Some("stale".into()),
                input_kind: "new".into(),
                expected_project_version: Some(initial.project_version),
            })
            .await;
        assert!(stale_submit.is_err());
        assert!(
            store
                .latest_status(first.key.clone(), first.channel_id.to_string())
                .await?
                .latest_request
                .is_none(),
            "an old modal must be rejected before request persistence"
        );

        let blocker = root.join("file-parent");
        fs::write(&blocker, "not a directory")?;
        let failed_path = blocker.join("child");
        let current = service.project_snapshot(&first).await?;
        assert!(
            service
                .assign_project(&first, &failed_path, current.project_version, true)
                .await
                .is_err()
        );
        assert_eq!(service.project_snapshot(&first).await?, current);

        let race_a = root.join("race-a");
        let race_b = root.join("race-b");
        fs::create_dir_all(&race_a)?;
        fs::create_dir_all(&race_b)?;
        let expected = current.project_version;
        let (result_a, result_b) = tokio::join!(
            service.assign_project(&first, &race_a, expected, false),
            service.assign_project(&first, &race_b, expected, false),
        );
        assert_ne!(result_a.is_ok(), result_b.is_ok());
        assert_eq!(
            service.project_snapshot(&first).await?.project_version,
            expected + 1
        );
        let recorded_file = store
            .file_delivery_by_event_key("file:receipt-project".into())
            .await?
            .expect("file transfer retains its receipt project");
        assert_eq!(
            recorded_file.project_root,
            file_receipt_project.project_root.to_string_lossy()
        );
        assert_eq!(recorded_file.destination_channel, "101");

        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    async fn next_rpc(peer: &mut WebSocketStream<DuplexStream>) -> anyhow::Result<Value> {
        let frame = timeout(Duration::from_secs(1), peer.next())
            .await
            .context("mock App Server timed out waiting for an RPC")?
            .context("mock App Server websocket closed before an RPC")??;
        Ok(serde_json::from_str(&frame.into_text()?)?)
    }

    async fn send_rpc_result(
        peer: &mut WebSocketStream<DuplexStream>,
        request: &Value,
        result: Value,
    ) -> anyhow::Result<()> {
        peer.send(Message::Text(
            json!({"id":request["id"],"result":result})
                .to_string()
                .into(),
        ))
        .await?;
        Ok(())
    }

    async fn existing_thread_fixture(
        root: &Path,
        conversation: &Conversation,
    ) -> anyhow::Result<ExistingThreadFixture> {
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let store = BridgeStore::open(
            &data_dir.join("state.sqlite"),
            &project_root,
            "test-backend",
        )
        .await?;
        store
            .select_thread(
                conversation.key.clone(),
                "thread-existing".into(),
                conversation.channel_id.to_string(),
                conversation.kind.clone(),
            )
            .await?;
        let (config, resolved) = test_config(&project_root);
        let service = Arc::new(BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?);
        let (client, events, peer) = mock_rpc_client().await;
        service
            .set_connection(Some(client.clone()), Some("0.169.0".into()), "connected")
            .await;
        Ok(ExistingThreadFixture {
            service,
            store,
            client,
            _events: events,
            peer,
        })
    }

    #[tokio::test]
    async fn selecting_a_session_from_another_project_is_rejected() -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-foreign-session-{}", Uuid::new_v4()));
        let conversation = synthetic_conversation();
        let mut fixture = existing_thread_fixture(&root, &conversation).await?;
        let snapshot = fixture.service.project_snapshot(&conversation).await?;
        let foreign_project = root.join("foreign-project");
        fs::create_dir_all(&foreign_project)?;

        let service = Arc::clone(&fixture.service);
        let conversation_for_task = conversation.clone();
        let selector = tokio::spawn(async move {
            service
                .select_session_with_preferences_at_version(
                    &conversation_for_task,
                    "thread-from-another-project",
                    ThreadPreferencePatch::default(),
                    Some(snapshot.project_version),
                )
                .await
        });

        let request = next_rpc(&mut fixture.peer).await?;
        anyhow::ensure!(request["method"] == "thread/read");
        send_rpc_result(
            &mut fixture.peer,
            &request,
            json!({
                "thread": {
                    "id": "thread-from-another-project",
                    "cwd": foreign_project.to_string_lossy(),
                    "status": "idle"
                }
            }),
        )
        .await?;

        let result = selector.await?;
        let error = result
            .err()
            .context("session from another project must not be selected")?;
        assert!(error.to_string().contains("현재 프로젝트에 속하지 않거나"));
        assert_eq!(
            fixture
                .store
                .selected_thread(conversation.key.clone())
                .await?,
            Some("thread-existing".into()),
            "rejecting a foreign session must preserve the current selection"
        );

        drop(fixture);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    async fn answer_until_turn_start(
        peer: &mut WebSocketStream<DuplexStream>,
        project_cwd: &str,
    ) -> anyhow::Result<(Vec<String>, Value)> {
        let mut methods = Vec::new();
        for expected in ["thread/read", "thread/read", "thread/resume", "thread/read"] {
            let request = next_rpc(peer).await?;
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            anyhow::ensure!(method == expected, "expected {expected}, got {method}");
            methods.push(method.clone());
            let result = if method == "thread/read" {
                json!({"thread":{"id":"thread-existing","cwd":project_cwd,"status":"idle"}})
            } else {
                json!({})
            };
            send_rpc_result(peer, &request, result).await?;
        }
        let request = next_rpc(peer).await?;
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        anyhow::ensure!(method == "turn/start", "expected turn/start, got {method}");
        methods.push(method);
        Ok((methods, request))
    }

    fn synthetic_conversation() -> Conversation {
        Conversation {
            key: "guild/123".into(),
            channel_id: 123,
            author_id: 456,
            kind: "guild".into(),
        }
    }

    fn synthetic_submit(conversation: Conversation, event_key: &str) -> SubmitInput {
        SubmitInput {
            event_key: event_key.into(),
            conversation,
            body: "synthetic input for failure recovery".into(),
            attachments: Vec::new(),
            explicit_thread_id: None,
            new_session_title: None,
            input_kind: "message".into(),
            expected_project_version: None,
        }
    }

    #[tokio::test]
    async fn lost_thread_start_ack_leaves_request_uncertain_without_retry() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-start-ack-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let database_path = data_dir.join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "test-backend").await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "interaction:thread-start-ack-loss".into(),
                request_uuid: "request-thread-start-ack-loss".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 456,
                input_kind: "new".into(),
                body: "synthetic prompt".into(),
                thread_id: None,
            })
            .await?;
        assert!(inserted);

        let config = AppConfig {
            schema_version: crate::config::SCHEMA_VERSION,
            default_project_root: project_root.to_string_lossy().into_owned(),
            discord: DiscordConfig {
                token: String::new(),
                allowed_channel_ids: vec!["123".into()],
                allowed_dm_user_ids: Vec::new(),
            },
            app_server: AppServerConfig {
                codex_executable: String::new(),
                codex_home: String::new(),
                socket_path: String::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                connect_timeout_seconds: 10,
                request_timeout_seconds: 3,
            },
            behavior: BehaviorConfig::default(),
        };
        let resolved = ResolvedConfig {
            project_root: project_root.clone(),
            data_dir: data_dir.clone(),
            codex_executable: PathBuf::new(),
            codex_home: PathBuf::new(),
            socket_path: None,
            model: None,
        };
        let service = Arc::new(BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?);
        let conversation = Conversation {
            key: "guild/123".into(),
            channel_id: 123,
            author_id: 456,
            kind: "guild".into(),
        };
        let (client, _events, mut peer) = mock_rpc_client().await;
        let creating = {
            let service = service.clone();
            let client = client.clone();
            tokio::spawn(async move {
                service
                    .create_session(&client, &request, &conversation, "synthetic title")
                    .await
            })
        };

        let frame = timeout(Duration::from_secs(1), peer.next())
            .await
            .context("thread/start request was not written")?
            .context("mock App Server websocket closed before thread/start")??;
        let request_json: Value = serde_json::from_str(&frame.into_text()?)?;
        assert_eq!(
            request_json.get("method").and_then(Value::as_str),
            Some("thread/start")
        );
        drop(peer);

        let outcome = timeout(Duration::from_secs(2), creating)
            .await
            .context("thread/start did not settle after websocket close")??;
        let error = outcome.expect_err("lost thread/start ACK must be reported as uncertain");
        assert!(error.to_string().contains("자동 재생성하지 않았습니다"));
        let latest = store
            .latest_status("guild/123".into(), "123".into())
            .await?
            .latest_request
            .context("request status was not persisted")?;
        assert_eq!(latest.status, "uncertain");
        assert!(latest.thread_id.is_none());

        let connection = Connection::open(&database_path)?;
        let starts: i64 = connection.query_row(
            "SELECT COUNT(*) FROM rpc_commands WHERE method='thread/start'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(starts, 1);

        drop(connection);
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn first_turn_rejection_keeps_created_session_and_does_not_recreate_it()
    -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-first-turn-failure-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let database_path = data_dir.join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "test-backend").await?;
        let (config, resolved) = test_config(&project_root);
        let service = Arc::new(BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?);
        let (client, _events, mut peer) = mock_rpc_client().await;
        service
            .set_connection(Some(client.clone()), Some("0.169.0".into()), "connected")
            .await;

        let project_cwd = project_root.to_string_lossy().into_owned();
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            for expected in [
                "thread/start",
                "thread/read",
                "thread/read",
                "thread/resume",
                "thread/read",
                "turn/start",
            ] {
                let request = next_rpc(&mut peer).await?;
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                anyhow::ensure!(method == expected, "expected {expected}, got {method}");
                methods.push(method.clone());
                if method == "turn/start" {
                    peer.send(Message::Text(
                        json!({"id":request["id"],"error":{"code":-32602,"message":"synthetic definite rejection"}})
                            .to_string()
                            .into(),
                    ))
                    .await?;
                } else {
                    let result = match method.as_str() {
                        "thread/start" => json!({"thread":{"id":"thread-created"}}),
                        "thread/read" => {
                            json!({"thread":{"id":"thread-created","cwd":project_cwd,"status":"idle"}})
                        }
                        _ => json!({}),
                    };
                    send_rpc_result(&mut peer, &request, result).await?;
                }
            }
            anyhow::Ok(methods)
        });

        let conversation = Conversation {
            key: "guild/123".into(),
            channel_id: 123,
            author_id: 456,
            kind: "guild".into(),
        };
        let result = service
            .submit(SubmitInput {
                event_key: "synthetic:first-turn-rejection".into(),
                conversation: conversation.clone(),
                body: "synthetic first prompt".into(),
                attachments: Vec::new(),
                explicit_thread_id: None,
                new_session_title: Some(String::new()),
                input_kind: "new".into(),
                expected_project_version: None,
            })
            .await;
        assert!(result.is_err());
        let methods = responder.await??;
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "thread/start")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            1
        );
        let status = store.latest_status(conversation.key, "123".into()).await?;
        let request = status
            .latest_request
            .context("first request was not persisted")?;
        assert_eq!(request.status, "failed");
        assert_eq!(request.thread_id.as_deref(), Some("thread-created"));
        assert_eq!(status.selected_thread_id.as_deref(), Some("thread-created"));

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn first_plain_message_creates_and_selects_a_session_in_the_default_project()
    -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-first-message-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        fs::create_dir_all(&project_root)?;
        let database_path = root.join("central-data").join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "test-backend").await?;
        let (mut config, resolved) = test_config(&project_root);
        config.discord.allowed_channel_ids.clear();
        let service = Arc::new(BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?);
        let (client, _events, mut peer) = mock_rpc_client().await;
        service
            .set_connection(Some(client.clone()), Some("0.169.0".into()), "connected")
            .await;
        let project_cwd = project_root.to_string_lossy().into_owned();
        let responder_project_cwd = project_cwd.clone();
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            let mut submitted_client_id = None;
            for expected in [
                "thread/start",
                "thread/name/set",
                "thread/read",
                "thread/read",
                "thread/resume",
                "thread/read",
                "turn/start",
                "thread/items/list",
                "thread/turns/list",
            ] {
                let request = next_rpc(&mut peer).await?;
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                anyhow::ensure!(method == expected, "expected {expected}, got {method}");
                if method == "turn/start" {
                    submitted_client_id = request["params"]["clientUserMessageId"]
                        .as_str()
                        .map(ToOwned::to_owned);
                    anyhow::ensure!(request["params"]["summary"] == "none");
                }
                let result = match method.as_str() {
                    "thread/start" => {
                        anyhow::ensure!(
                            request["params"]["cwd"].as_str()
                                == Some(responder_project_cwd.as_str())
                        );
                        json!({"thread":{"id":"thread-auto-created"}})
                    }
                    "thread/read" => {
                        json!({"thread":{"id":"thread-auto-created","cwd":responder_project_cwd.clone(),"status":"idle"}})
                    }
                    "turn/start" => {
                        json!({"turn":{"id":"turn-auto-created","status":"inProgress"}})
                    }
                    "thread/items/list" => {
                        json!({"data":[{"id":"auto-user-item","type":"userMessage","clientId":submitted_client_id,"content":[{"type":"text","text":"synthetic first message"}]}]})
                    }
                    "thread/turns/list" => {
                        json!({"data":[{"id":"turn-auto-created","status":"inProgress"}]})
                    }
                    _ => json!({}),
                };
                methods.push(method);
                send_rpc_result(&mut peer, &request, result).await?;
            }
            anyhow::Ok(methods)
        });

        let conversation = synthetic_conversation();
        let result = service
            .submit(SubmitInput {
                event_key: "synthetic:first-plain-message".into(),
                conversation: conversation.clone(),
                body: "synthetic first message".into(),
                attachments: Vec::new(),
                explicit_thread_id: None,
                new_session_title: None,
                input_kind: "message".into(),
                expected_project_version: None,
            })
            .await?;
        assert!(result.contains("thread-auto-created"));
        assert_eq!(
            responder.await??,
            [
                "thread/start",
                "thread/name/set",
                "thread/read",
                "thread/read",
                "thread/resume",
                "thread/read",
                "turn/start",
                "thread/items/list",
                "thread/turns/list",
            ]
        );
        let status = store
            .latest_status(
                conversation.key.clone(),
                conversation.channel_id.to_string(),
            )
            .await?;
        let request = status
            .latest_request
            .context("automatic session request was not persisted")?;
        assert_eq!(request.thread_id.as_deref(), Some("thread-auto-created"));
        assert_eq!(request.turn_id.as_deref(), Some("turn-auto-created"));
        assert_eq!(
            status.selected_thread_id.as_deref(),
            Some("thread-auto-created")
        );
        assert_eq!(request.project_root, project_cwd);

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn active_turn_owned_by_another_conversation_cannot_be_steered() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "discodex-cross-conversation-steer-{}",
            Uuid::new_v4()
        ));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let database_path = data_dir.join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "test-backend").await?;
        let (owner, owner_inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:owner".into(),
                request_uuid: "owner-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 456,
                input_kind: "message".into(),
                body: "owner input".into(),
                thread_id: Some("shared-thread".into()),
            })
            .await?;
        assert!(owner_inserted);
        store
            .bind_turn(
                owner.request_uuid,
                "shared-thread".into(),
                "owned-turn".into(),
                "guild/123".into(),
            )
            .await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:other-conversation".into(),
                request_uuid: "other-conversation-request".into(),
                conversation_key: "guild/456".into(),
                channel_id: 456,
                author_id: 789,
                input_kind: "message".into(),
                body: "must not steer".into(),
                thread_id: Some("shared-thread".into()),
            })
            .await?;
        assert!(inserted);
        let (config, resolved) = test_config(&project_root);
        let service = Arc::new(BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(HttpBuilder::new("synthetic-token").build()),
        )?);
        let (client, _events, mut peer) = mock_rpc_client().await;
        let project_cwd = project_root.to_string_lossy().into_owned();
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            for expected in [
                "thread/read",
                "thread/resume",
                "thread/read",
                "thread/turns/list",
            ] {
                let request = next_rpc(&mut peer).await?;
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                anyhow::ensure!(method == expected, "expected {expected}, got {method}");
                methods.push(method.clone());
                let result = match method.as_str() {
                    "thread/read" => {
                        json!({"thread":{"id":"shared-thread","cwd":project_cwd,"status":"inProgress"}})
                    }
                    "thread/turns/list" => {
                        json!({"data":[{"id":"owned-turn","status":"inProgress"}]})
                    }
                    _ => json!({}),
                };
                send_rpc_result(&mut peer, &request, result).await?;
            }
            anyhow::Ok(methods)
        });
        let conversation = Conversation {
            key: "guild/456".into(),
            channel_id: 456,
            author_id: 789,
            kind: "guild".into(),
        };
        let result = service
            .send_in_session(
                &client,
                &request,
                &conversation,
                "shared-thread",
                "must not steer",
                &[],
            )
            .await;
        let error = result.expect_err("another conversation must not steer the active turn");
        assert!(error.to_string().contains("다른 대화가 사용 중입니다"));
        let methods = responder.await??;
        assert!(!methods.iter().any(|method| method == "turn/steer"));
        let status = store.latest_status(conversation.key, "456".into()).await?;
        assert_eq!(
            status
                .latest_request
                .context("request status missing")?
                .status,
            "blocked_busy"
        );

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn same_conversation_guild_input_queues_while_dm_input_steers() -> anyhow::Result<()> {
        for (kind, conversation_key, expected_status, expect_steer) in [
            ("guild", "guild/123", "queued", false),
            ("dm", "dm/123/7", "running", true),
        ] {
            let root = std::env::temp_dir().join(format!(
                "discodex-same-conversation-{kind}-{}",
                Uuid::new_v4()
            ));
            let project_root = root.join("project");
            fs::create_dir_all(&project_root)?;
            let store = BridgeStore::open(
                &project_root.join(".discodex").join("state.sqlite"),
                &project_root,
                "test-backend",
            )
            .await?;
            let conversation = Conversation {
                key: conversation_key.into(),
                channel_id: 123,
                author_id: 7,
                kind: kind.into(),
            };
            store
                .select_thread(
                    conversation.key.clone(),
                    "thread-existing".into(),
                    "123".into(),
                    kind.into(),
                )
                .await?;
            let (owner, inserted) = store
                .record_request(RequestInput {
                    event_key: format!("synthetic:{kind}-owner"),
                    request_uuid: format!("{kind}-owner-request"),
                    conversation_key: conversation.key.clone(),
                    channel_id: conversation.channel_id,
                    author_id: conversation.author_id,
                    input_kind: "message".into(),
                    body: "owner input".into(),
                    thread_id: Some("thread-existing".into()),
                })
                .await?;
            assert!(inserted);
            store
                .bind_turn(
                    owner.request_uuid,
                    "thread-existing".into(),
                    "active-turn".into(),
                    conversation.key.clone(),
                )
                .await?;
            let (request, inserted) = store
                .record_request(RequestInput {
                    event_key: format!("synthetic:{kind}-next"),
                    request_uuid: format!("{kind}-next-request"),
                    conversation_key: conversation.key.clone(),
                    channel_id: conversation.channel_id,
                    author_id: conversation.author_id,
                    input_kind: "message".into(),
                    body: "same conversation input".into(),
                    thread_id: Some("thread-existing".into()),
                })
                .await?;
            assert!(inserted);
            let (config, resolved) = test_config(&project_root);
            let service = BridgeService::new(
                config,
                resolved,
                store.clone(),
                Arc::new(HttpBuilder::new("synthetic-token").build()),
            )?;
            let (client, _events, mut peer) = mock_rpc_client().await;
            let cwd = project_root.to_string_lossy().into_owned();
            let responder = tokio::spawn(async move {
                let mut methods = Vec::new();
                let mut read_count = 0usize;
                for expected in [
                    "thread/read",
                    "thread/resume",
                    "thread/read",
                    "thread/turns/list",
                ] {
                    let rpc = next_rpc(&mut peer).await?;
                    let method = rpc["method"].as_str().unwrap_or_default().to_owned();
                    anyhow::ensure!(method == expected, "expected {expected}, got {method}");
                    methods.push(method.clone());
                    let result = match method.as_str() {
                        "thread/read" => {
                            read_count += 1;
                            let status = if read_count == 2 {
                                "inProgress"
                            } else {
                                "idle"
                            };
                            json!({"thread":{"id":"thread-existing","cwd":cwd,"status":status}})
                        }
                        "thread/turns/list" => {
                            json!({"data":[{"id":"active-turn","status":"inProgress"}]})
                        }
                        _ => json!({}),
                    };
                    send_rpc_result(&mut peer, &rpc, result).await?;
                }
                if expect_steer {
                    let rpc = next_rpc(&mut peer).await?;
                    anyhow::ensure!(rpc["method"] == "turn/steer");
                    methods.push("turn/steer".into());
                    send_rpc_result(&mut peer, &rpc, json!({"turn":{"id":"active-turn"}})).await?;
                }
                anyhow::Ok(methods)
            });
            service
                .send_in_session(
                    &client,
                    &request,
                    &conversation,
                    "thread-existing",
                    "same conversation input",
                    &[],
                )
                .await?;
            let methods = responder.await??;
            assert_eq!(methods.contains(&"turn/steer".into()), expect_steer);
            assert!(!methods.contains(&"turn/start".into()));
            let stored = store
                .request_by_event_key(format!("synthetic:{kind}-next"))
                .await?
                .expect("input request record");
            assert_eq!(stored.status, expected_status);
            assert_eq!(
                stored.turn_id.as_deref(),
                expect_steer.then_some("active-turn")
            );

            client.close().await;
            drop(service);
            drop(store);
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn closed_work_thread_steer_race_is_quiet_and_never_starts_turn() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-steer-end-race-{}", Uuid::new_v4()));
        let conversation = synthetic_conversation();
        let ExistingThreadFixture {
            service,
            store,
            client,
            _events,
            mut peer,
        } = existing_thread_fixture(&root, &conversation).await?;
        let (owner, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:steer-end-owner".into(),
                request_uuid: "steer-end-owner-request".into(),
                conversation_key: conversation.key.clone(),
                channel_id: conversation.channel_id,
                author_id: conversation.author_id,
                input_kind: "message".into(),
                body: "synthetic long turn".into(),
                thread_id: Some("thread-existing".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                owner.request_uuid,
                "thread-existing".into(),
                "ending-turn".into(),
                conversation.key.clone(),
            )
            .await?;

        let project_cwd = root.join("project").to_string_lossy().into_owned();
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            for expected in [
                "thread/read",
                "thread/read",
                "thread/resume",
                "thread/read",
                "thread/turns/list",
                "turn/steer",
                "thread/read",
            ] {
                let request = next_rpc(&mut peer).await?;
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                anyhow::ensure!(method == expected, "expected {expected}, got {method}");
                methods.push(method.clone());
                match method.as_str() {
                    "turn/steer" => {
                        peer.send(Message::Text(
                            json!({"id":request["id"],"error":{"code":-32000,"message":"turn ended before steer","data":{"code":"turnNotActive"}}})
                                .to_string()
                                .into(),
                        ))
                        .await?;
                    }
                    "thread/read" => {
                        let status =
                            if methods.iter().filter(|name| *name == "thread/read").count() == 4 {
                                "idle"
                            } else {
                                "inProgress"
                            };
                        send_rpc_result(
                            &mut peer,
                            &request,
                            json!({"thread":{"id":"thread-existing","cwd":project_cwd,"status":status}}),
                        )
                        .await?;
                    }
                    "thread/turns/list"
                        if methods
                            .iter()
                            .filter(|name| *name == "thread/turns/list")
                            .count()
                            == 1 =>
                    {
                        send_rpc_result(
                            &mut peer,
                            &request,
                            json!({"data":[{"id":"ending-turn","status":"inProgress"}]}),
                        )
                        .await?;
                    }
                    _ => send_rpc_result(&mut peer, &request, json!({})).await?,
                }
            }
            anyhow::Ok(methods)
        });
        let release_steer = service.hold_next_steer().await;
        let submit_task = {
            let service = service.clone();
            let conversation = conversation.clone();
            tokio::spawn(async move {
                let mut input = synthetic_submit(conversation, "synthetic:steer-end-race");
                input.explicit_thread_id = Some("thread-existing".into());
                input.input_kind = "thread_message".into();
                service
                    .submit_thread_message(input, 777, "ending-turn".into())
                    .await
            })
        };
        service.wait_for_held_steer().await;
        store
            .record_turn_event(
                "thread-existing".into(),
                "ending-turn".into(),
                "completed".into(),
            )
            .await?;
        release_steer
            .send(())
            .map_err(|_| anyhow::anyhow!("steer gate closed before release"))?;
        assert_eq!(submit_task.await??, "");
        let methods = responder.await??;
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "turn/steer")
                .count(),
            1
        );
        assert!(!methods.iter().any(|method| method == "turn/start"));
        let connection =
            Connection::open(root.join("project").join(".discodex").join("state.sqlite"))?;
        let (status, turn_id, input_channel_id): (String, Option<String>, String) = connection.query_row(
            "SELECT status,turn_id,input_channel_id FROM requests WHERE discord_event_key='synthetic:steer-end-race'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(status, "ignored_closed_thread");
        assert_eq!(turn_id.as_deref(), Some("ending-turn"));
        assert_eq!(input_channel_id, "777");

        drop(connection);
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn written_turn_without_ack_is_uncertain_and_not_retried() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-turn-ack-loss-{}", Uuid::new_v4()));
        let conversation = synthetic_conversation();
        let ExistingThreadFixture {
            service,
            store,
            client,
            _events,
            mut peer,
        } = existing_thread_fixture(&root, &conversation).await?;
        let project_cwd = root.join("project").to_string_lossy().into_owned();
        let submit_task = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .submit(synthetic_submit(conversation, "synthetic:turn-ack-loss"))
                    .await
            })
        };
        let (methods, _turn_start) = answer_until_turn_start(&mut peer, &project_cwd).await?;
        drop(peer);
        assert!(submit_task.await?.is_err());
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            1
        );
        let status = store
            .latest_status("guild/123".into(), "123".into())
            .await?;
        assert_eq!(
            status
                .latest_request
                .context("request status missing")?
                .status,
            "uncertain"
        );

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn accepted_turn_with_local_binding_failure_is_uncertain_without_retry()
    -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-turn-bind-failure-{}", Uuid::new_v4()));
        let conversation = synthetic_conversation();
        let ExistingThreadFixture {
            service,
            store,
            client,
            _events,
            mut peer,
        } = existing_thread_fixture(&root, &conversation).await?;
        let connection =
            Connection::open(root.join("project").join(".discodex").join("state.sqlite"))?;
        connection.execute_batch(
            "CREATE TRIGGER fail_accepted_turn_binding BEFORE UPDATE OF turn_id ON requests \
             WHEN NEW.turn_id='accepted-turn' BEGIN SELECT RAISE(FAIL, 'synthetic binding failure'); END;",
        )?;
        drop(connection);

        let project_cwd = root.join("project").to_string_lossy().into_owned();
        let submit_task = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .submit(synthetic_submit(
                        conversation,
                        "synthetic:accepted-bind-failure",
                    ))
                    .await
            })
        };
        let (methods, turn_start) = answer_until_turn_start(&mut peer, &project_cwd).await?;
        send_rpc_result(
            &mut peer,
            &turn_start,
            json!({"turn":{"id":"accepted-turn"}}),
        )
        .await?;
        assert!(submit_task.await?.is_err());
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            1
        );

        let status = store
            .latest_status("guild/123".into(), "123".into())
            .await?;
        assert_eq!(
            status
                .latest_request
                .context("request status missing")?
                .status,
            "uncertain"
        );
        let connection =
            Connection::open(root.join("project").join(".discodex").join("state.sqlite"))?;
        let accepted: i64 = connection.query_row(
            "SELECT COUNT(*) FROM rpc_commands WHERE method='turn/start' AND transport_state='accepted'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(accepted, 1);
        drop(connection);

        client.close().await;
        drop(service);
        drop(store);
        drop(peer);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

fn is_inactive_steer_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<RpcFailure>().is_some_and(|failure| {
            // App Server 0.169.0 reports a completed-turn steer as generic JSON-RPC
            // Invalid Request; the caller re-reads thread state before choosing a fallback.
            if failure.code == -32600 {
                return true;
            }
            let category = failure.category.to_ascii_lowercase();
            category.contains("turnnotactive")
                || category.contains("turn_not_active")
                || category.contains("turnnotfound")
                || category.contains("turn_not_found")
                || category.contains("turnnotsteerable")
                || category.contains("turn_not_steerable")
        })
    })
}

fn progress_key(thread_id: &str, turn_id: &str, item_id: &str) -> String {
    format!(
        "{}:{thread_id}{}:{turn_id}{}:{item_id}",
        thread_id.len(),
        turn_id.len(),
        item_id.len()
    )
}

fn turn_progress_key(thread_id: &str, turn_id: &str) -> String {
    format!("{}:{thread_id}{}:{turn_id}", thread_id.len(), turn_id.len())
}

fn automatic_session_title(body: &str) -> String {
    let compact = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "Discord 첨부 요청".into();
    }
    format!("Discord: {}", clean_single_line(&compact, 54))
}

fn clean_single_line(value: &str, max_chars: usize) -> String {
    let value = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let mut chars = value.chars();
    let result = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{result}…")
    } else {
        result
    }
}

fn apply_thread_preference(
    params: &mut Value,
    parameter: &str,
    preference: &ThreadPreference,
    configured: Option<&str>,
) {
    let value = match preference {
        ThreadPreference::Value(value) => Some(value.as_str()),
        ThreadPreference::Inherit | ThreadPreference::ProjectDefault => configured,
    };
    if let Some(value) = value {
        params[parameter] = json!(value);
    } else if let Some(object) = params.as_object_mut() {
        object.remove(parameter);
    }
}

fn preference_label(preference: &ThreadPreference, configured: Option<&str>) -> String {
    match preference {
        ThreadPreference::Value(value) => value.clone(),
        ThreadPreference::Inherit | ThreadPreference::ProjectDefault => configured
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "daemon 기본값".into()),
    }
}

fn request_status_label(status: &str) -> &'static str {
    match status {
        "received" | "preparing" | "prepared" => "입력 준비 중",
        "creating" => "세션 생성 중",
        "sending" => "Codex에 전달 중",
        "queued" => "대기 중",
        "queue_preparing" => "대기 요청 준비 중",
        "accepted" | "running" | "recovering" | "reconnecting" => "실행 중",
        "completed" => "완료",
        "failed" => "실패",
        "interrupted" | "cancelled" => "중단",
        "uncertain" => "확인 필요 · 자동 재전송 안 함",
        "needs_attention" => "처리 필요",
        "blocked_busy" => "다른 작업 사용 중",
        "no_session" => "세션 선택 필요",
        "session_missing" => "세션을 찾을 수 없음",
        _ => "상태 확인 필요",
    }
}

fn request_status_reactions(status: &str) -> Option<&'static [&'static str]> {
    match status {
        "received" | "preparing" | "prepared" | "creating" | "sending" | "queued"
        | "queue_preparing" => Some(REACTIONS_RECEIVED),
        "accepted" | "running" | "recovering" | "reconnecting" => Some(REACTIONS_TURN_ACTIVE),
        "completed" => Some(REACTIONS_DELIVERED),
        "failed" | "interrupted" | "cancelled" => Some(REACTIONS_ATTENTION),
        "uncertain"
        | "needs_attention"
        | "blocked_busy"
        | "no_session"
        | "session_missing"
        | "correlation_ambiguous" => Some(REACTIONS_ATTENTION),
        _ => None,
    }
}

fn active_turn_reactions(has_tools: bool, has_answers: bool) -> Vec<&'static str> {
    let mut reactions = vec![REACTION_TURN_ACTIVE];
    if has_tools || has_answers {
        reactions.push(REACTION_TOOL_ACTIVE);
    }
    if has_answers {
        reactions.push(REACTION_ANSWER_ACTIVE);
    }
    reactions
}

fn is_tool_work_item(item_type: &str) -> bool {
    // Keep this list aligned with the installed App Server 0.169.0 ThreadItem union.
    matches!(
        item_type,
        "commandExecution"
            | "fileChange"
            | "functionCallOutput"
            | "webSearch"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "collabAgentToolCall"
            | "subAgentActivity"
            | "imageView"
            | "imageGeneration"
    )
}

fn is_answer_phase(phase: Option<&str>) -> bool {
    matches!(phase, None | Some("partial_answer" | "final_answer"))
}

fn conversation_destination(key: &str, author_id: Option<u64>) -> (String, Option<u64>) {
    if key.starts_with("dm/") {
        ("dm".into(), author_id)
    } else {
        ("guild".into(), None)
    }
}

fn progress_destination_matches(
    progress: &TurnProgressMessage,
    update: &ProgressUpdateRecord,
) -> bool {
    progress.channel_id.as_deref() == Some(update.destination_channel.as_str())
        && progress.destination_kind.as_deref() == Some(update.destination_kind.as_str())
        && progress.recipient_user_id.as_deref() == update.recipient_user_id.as_deref()
}

fn discord_delivery_was_rejected(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<serenity::Error>())
        .is_some_and(discord_serenity_delivery_was_rejected)
}

fn discord_serenity_delivery_was_rejected(error: &serenity::Error) -> bool {
    match error {
        serenity::Error::Http(http_error) => http_error
            .status_code()
            .is_some_and(discord_status_is_definite_rejection),
        _ => false,
    }
}

fn discord_status_is_definite_rejection(status: reqwest::StatusCode) -> bool {
    status.is_client_error()
}

#[cfg(test)]
mod discord_delivery_tests {
    use super::{BridgeService, discord_status_is_definite_rejection};
    use crate::config::{
        AppConfig, AppServerConfig, BehaviorConfig, DiscordConfig, ResolvedConfig,
    };
    use crate::store::{
        BridgeStore, OutboxDraft, ProgressUpdateDraft, RequestInput, ThreadPreference,
        ThreadPreferencePatch,
    };
    use anyhow::Context;
    use futures_util::{SinkExt, StreamExt};
    use reqwest::StatusCode;
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use serenity::http::HttpBuilder;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::io::DuplexStream;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::{Duration, timeout};
    use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
    use uuid::Uuid;

    #[test]
    fn classifies_confirmed_discord_rejection_separately_from_server_errors() {
        assert!(discord_status_is_definite_rejection(
            StatusCode::BAD_REQUEST
        ));
        assert!(!discord_status_is_definite_rejection(
            StatusCode::INTERNAL_SERVER_ERROR
        ));
    }

    #[tokio::test]
    async fn definite_discord_http_rejection_marks_outbox_failed() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-discord-4xx-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0u8; 1024];
                let count = stream.read(&mut buffer).await?;
                if count == 0 {
                    anyhow::bail!("mock Discord request closed before headers");
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let body = r#"{"message":"Invalid Form Body","code":50035}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await?;
            Ok::<_, anyhow::Error>(String::from_utf8_lossy(&request).into_owned())
        });

        let config = AppConfig {
            schema_version: crate::config::SCHEMA_VERSION,
            default_project_root: project_root.to_string_lossy().into_owned(),
            discord: DiscordConfig {
                token: String::new(),
                allowed_channel_ids: vec!["123".into()],
                allowed_dm_user_ids: Vec::new(),
            },
            app_server: AppServerConfig {
                codex_executable: String::new(),
                codex_home: String::new(),
                socket_path: String::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                connect_timeout_seconds: 10,
                request_timeout_seconds: 30,
            },
            behavior: BehaviorConfig::default(),
        };
        let resolved = ResolvedConfig {
            project_root: project_root.clone(),
            data_dir: data_dir.clone(),
            codex_executable: PathBuf::new(),
            codex_home: PathBuf::new(),
            socket_path: None,
            model: None,
        };
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        store
            .enqueue_outbox(vec![
                OutboxDraft {
                    group_id: "thread:turn".into(),
                    part_order: 0,
                    source_item_id: "answer-item".into(),
                    destination_channel: "123".into(),
                    destination_kind: "guild".into(),
                    recipient_user_id: None,
                    body: "synthetic first part".into(),
                },
                OutboxDraft {
                    group_id: "thread:turn".into(),
                    part_order: 1,
                    source_item_id: "answer-item".into(),
                    destination_channel: "123".into(),
                    destination_kind: "guild".into(),
                    recipient_user_id: None,
                    body: "synthetic second part".into(),
                },
            ])
            .await?;
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_outbox().await;

        let request = timeout(Duration::from_secs(2), server)
            .await
            .context("mock Discord endpoint did not receive the message")???;
        assert!(request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert_eq!(
            store.outbox_group_state("thread:turn".into()).await?,
            "failed"
        );
        assert!(store.pending_outbox().await?.is_empty());

        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn removed_destination_from_allowlist_is_not_sent() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "discodex-discord-allowlist-change-{}",
            Uuid::new_v4()
        ));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        store
            .enqueue_outbox(vec![OutboxDraft {
                group_id: "thread:turn".into(),
                part_order: 0,
                source_item_id: "answer-item".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "synthetic output".into(),
            }])
            .await?;

        let config = AppConfig {
            schema_version: crate::config::SCHEMA_VERSION,
            default_project_root: project_root.to_string_lossy().into_owned(),
            discord: DiscordConfig {
                token: String::new(),
                allowed_channel_ids: Vec::new(),
                allowed_dm_user_ids: Vec::new(),
            },
            app_server: AppServerConfig {
                codex_executable: String::new(),
                codex_home: String::new(),
                socket_path: String::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                connect_timeout_seconds: 10,
                request_timeout_seconds: 30,
            },
            behavior: BehaviorConfig::default(),
        };
        let resolved = ResolvedConfig {
            project_root: project_root.clone(),
            data_dir,
            codex_executable: PathBuf::new(),
            codex_home: PathBuf::new(),
            socket_path: None,
            model: None,
        };
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy("http://127.0.0.1:9")
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_outbox().await;

        assert_eq!(
            store.outbox_group_state("thread:turn".into()).await?,
            "failed"
        );
        assert!(store.pending_outbox().await?.is_empty());
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn successful_discord_send_with_failed_ack_persistence_is_not_retried()
    -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-discord-ack-failure-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0u8; 1024];
                let count = stream.read(&mut buffer).await?;
                if count == 0 {
                    anyhow::bail!("mock Discord request closed before headers");
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let body = r#"{"id":"123456789012345678","channel_id":"123","author":{"id":"111111111111111111","username":"synthetic"},"content":"synthetic output","timestamp":"2026-11-17T00:00:00.000Z","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await?;
            Ok::<_, anyhow::Error>(String::from_utf8_lossy(&request).into_owned())
        });

        let config = AppConfig {
            schema_version: crate::config::SCHEMA_VERSION,
            default_project_root: project_root.to_string_lossy().into_owned(),
            discord: DiscordConfig {
                token: String::new(),
                allowed_channel_ids: vec!["123".into()],
                allowed_dm_user_ids: Vec::new(),
            },
            app_server: AppServerConfig {
                codex_executable: String::new(),
                codex_home: String::new(),
                socket_path: String::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                connect_timeout_seconds: 10,
                request_timeout_seconds: 30,
            },
            behavior: BehaviorConfig::default(),
        };
        let resolved = ResolvedConfig {
            project_root: project_root.clone(),
            data_dir: data_dir.clone(),
            codex_executable: PathBuf::new(),
            codex_home: PathBuf::new(),
            socket_path: None,
            model: None,
        };
        let database_path = data_dir.join("state.sqlite");
        let store = BridgeStore::open(&database_path, &project_root, "").await?;
        store
            .enqueue_outbox(vec![OutboxDraft {
                group_id: "thread:turn".into(),
                part_order: 0,
                source_item_id: "answer-item".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "synthetic output".into(),
            }])
            .await?;
        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "CREATE TRIGGER fail_delivery_ack BEFORE UPDATE OF status ON delivery_outbox \
             WHEN NEW.status='delivered' BEGIN SELECT RAISE(FAIL, 'synthetic ack persistence failure'); END;",
        )?;
        drop(connection);

        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_outbox().await;

        let request = timeout(Duration::from_secs(2), server)
            .await
            .context("mock Discord endpoint did not receive the message")???;
        assert!(request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert_eq!(
            store.outbox_group_state("thread:turn".into()).await?,
            "pending"
        );
        assert_eq!(store.recover_outbox().await?, 1);
        assert_eq!(
            store.outbox_group_state("thread:turn".into()).await?,
            "uncertain"
        );
        service.flush_outbox().await;
        assert!(store.pending_outbox().await?.is_empty());

        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn commentary_and_final_answer_edit_one_message_per_turn() -> anyhow::Result<()> {
        use crate::app_server::client::{AppServerEvent, mock_rpc_client};

        let root = std::env::temp_dir().join(format!("discodex-commentary-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..5 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_mock_http_request(&mut stream).await?;
                let response_id = match index {
                    0 | 3 | 4 => "1011111111111111",
                    1 => "1111111111111111",
                    _ => "2111111111111111",
                };
                write_mock_http_response(&mut stream, 200, &discord_message_json(response_id))
                    .await?;
                requests.push(request);
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;

        for (index, input_kind) in ["message", "slash_new", "slash_send"]
            .into_iter()
            .enumerate()
        {
            let thread_id = format!("thread-{index}");
            let turn_id = format!("turn-{index}");
            let request_uuid = format!("request-{index}");
            store
                .record_request(RequestInput {
                    event_key: format!("synthetic:{input_kind}"),
                    request_uuid: request_uuid.clone(),
                    conversation_key: "dm/123/7".into(),
                    channel_id: 123,
                    author_id: 7,
                    input_kind: input_kind.into(),
                    body: "private synthetic input".into(),
                    thread_id: Some(thread_id.clone()),
                })
                .await?;
            store
                .bind_turn(
                    request_uuid,
                    thread_id.clone(),
                    turn_id.clone(),
                    "dm/123/7".into(),
                )
                .await?;
            service.handle_event(&client, AppServerEvent {
                method: "item/started".into(),
                params: serde_json::json!({"threadId":thread_id,"turnId":turn_id,"item":{"id":"commentary-1","type":"agentMessage","phase":"commentary","text":""}}),
            }).await?;
            for delta in ["본문은 작성됐지만 ", "아직 전송되지 않았습니다."] {
                service.handle_event(&client, AppServerEvent {
                    method: "item/agentMessage/delta".into(),
                    params: serde_json::json!({"threadId":thread_id,"turnId":turn_id,"itemId":"commentary-1","delta":delta}),
                }).await?;
            }
            let completed = AppServerEvent {
                method: "item/completed".into(),
                params: serde_json::json!({"threadId":thread_id,"turnId":turn_id,"item":{"id":"commentary-1","type":"agentMessage","phase":"commentary","text":""}}),
            };
            service.handle_event(&client, completed.clone()).await?;
            service.handle_event(&client, completed).await?;
        }
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "threadId":"thread-0",
                        "turnId":"turn-0",
                        "item":{"id":"commentary-2","type":"agentMessage","phase":"commentary","text":"이어서 전송 상태를 확인합니다. 결과를 다시 검증합니다."}
                    }),
                },
            )
            .await?;
        for event in [
            AppServerEvent {
                method: "item/agentMessage/delta".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","itemId":"analysis-1","delta":"private reasoning"}),
            },
            AppServerEvent {
                method: "item/reasoning/summaryTextDelta".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","itemId":"analysis-1","summaryIndex":0,"delta":"private summary"}),
            },
            AppServerEvent {
                method: "item/started".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","item":{"id":"analysis-2","type":"agentMessage","phase":"analysis","text":"private analysis"}}),
            },
            AppServerEvent {
                method: "item/completed".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","item":{"id":"analysis-2","type":"agentMessage","phase":"analysis","text":"private analysis"}}),
            },
            AppServerEvent {
                method: "turn/plan/updated".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","plan":[{"step":"private plan"}]}),
            },
            AppServerEvent {
                method: "item/started".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","item":{"id":"tool-1","type":"commandExecution","command":"private tool args"}}),
            },
            AppServerEvent {
                method: "item/completed".into(),
                params: serde_json::json!({"threadId":"thread-0","turnId":"turn-0","item":{"id":"tool-1","type":"commandExecution","command":"private tool output"}}),
            },
        ] {
            service.handle_event(&client, event).await?;
        }
        store
            .enqueue_outbox(vec![OutboxDraft {
                group_id: "thread-0:turn-0".into(),
                part_order: 0,
                source_item_id: "final-answer".into(),
                destination_channel: "123".into(),
                destination_kind: "dm".into(),
                recipient_user_id: Some("7".into()),
                body: "synthetic final answer".into(),
            }])
            .await?;
        service.flush_outbox().await;

        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive progress and final messages")???;
        assert_eq!(requests.len(), 5);
        assert!(requests[0..3].iter().all(|request| {
            request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1")
        }));
        assert!(
            requests[3..].iter().all(|request| {
                request
                    .starts_with("PATCH /api/v10/channels/123/messages/1011111111111111 HTTP/1.1")
            }),
            "mock request sequence: {requests:#?}"
        );
        let content = requests.join("\n");
        assert_eq!(
            content
                .matches("본문은 작성됐지만 아직 전송되지 않았습니다.")
                .count(),
            3
        );
        assert_eq!(content.matches("이어서 전송 상태를 확인합니다.").count(), 1);
        assert_eq!(content.matches("결과를 다시 검증합니다.").count(), 1);
        assert!(content.contains("synthetic final answer"));
        assert!(requests[4].contains("synthetic final answer"));
        assert!(!requests[4].contains("본문은 작성됐지만"));
        for private in [
            "private synthetic input",
            "private reasoning",
            "private summary",
            "private plan",
            "private tool",
        ] {
            assert!(!content.contains(private));
        }
        let connection = Connection::open(data_dir.join("state.sqlite"))?;
        let progress_rows: Vec<(String, String)> = {
            let mut statement =
                connection.prepare("SELECT body,status FROM progress_updates ORDER BY id")?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        assert_eq!(progress_rows.len(), 4);
        assert!(progress_rows.iter().all(|(body, status)| {
            status == "delivered"
                && matches!(
                    body.as_str(),
                    "본문은 작성됐지만 아직 전송되지 않았습니다."
                        | "이어서 전송 상태를 확인합니다. 결과를 다시 검증합니다."
                )
        }));
        let progress_message = store
            .turn_progress_message("thread-0".into(), "turn-0".into())
            .await?
            .expect("one progress message for the turn");
        assert_eq!(
            progress_message.message_id.as_deref(),
            Some("1011111111111111")
        );
        assert!(progress_message.finalized);
        drop(connection);
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn app_server_failure_edits_the_existing_progress_message() -> anyhow::Result<()> {
        use crate::app_server::client::{AppServerEvent, mock_rpc_client};

        let root = std::env::temp_dir().join(format!("discodex-progress-error-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        store
            .record_request(RequestInput {
                event_key: "synthetic:app-server-error".into(),
                request_uuid: "request-app-server-error".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-app-server-error".into()),
            })
            .await?;
        store
            .bind_turn(
                "request-app-server-error".into(),
                "thread-app-server-error".into(),
                "turn-app-server-error".into(),
                "guild/123".into(),
            )
            .await?;
        mark_legacy_display(
            &data_dir,
            "thread-app-server-error",
            "turn-app-server-error",
        )?;
        store
            .record_progress_update(ProgressUpdateDraft {
                thread_id: "thread-app-server-error".into(),
                turn_id: "turn-app-server-error".into(),
                source_item_id: "commentary-1".into(),
                source_part: 0,
                conversation_key: "guild/123".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "요청 내용을 확인했습니다.".into(),
                dedupe_key: "요청 내용을 확인했습니다.".into(),
            })
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await?;
                requests.push(read_mock_http_request(&mut stream).await?);
                write_mock_http_response(
                    &mut stream,
                    200,
                    &discord_message_json("6011111111111111"),
                )
                .await?;
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;
        service.flush_progress_updates(None).await;
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "error".into(),
                    params: serde_json::json!({
                        "threadId":"thread-app-server-error",
                        "turnId":"turn-app-server-error",
                        "error":{"message":"private synthetic server detail"}
                    }),
                },
            )
            .await?;
        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the progress message and failure edit")???;
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(
            requests[1]
                .starts_with("PATCH /api/v10/channels/123/messages/6011111111111111 HTTP/1.1")
        );
        assert!(requests[1].contains("Codex 작업이 실패했습니다."));
        assert!(!requests[1].contains("private synthetic server detail"));
        assert_eq!(
            store
                .outbox_group_state("thread-app-server-error:turn-app-server-error".into())
                .await?,
            "delivered"
        );
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn rejected_final_edit_falls_back_to_one_outbox_message() -> anyhow::Result<()> {
        use crate::app_server::client::mock_rpc_client;
        let root =
            std::env::temp_dir().join(format!("discodex-progress-edit-4xx-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        store
            .record_request(RequestInput {
                event_key: "synthetic:progress-edit-rejected".into(),
                request_uuid: "request-progress-edit-rejected".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-edit-rejected".into()),
            })
            .await?;
        store
            .bind_turn(
                "request-progress-edit-rejected".into(),
                "thread-edit-rejected".into(),
                "turn-edit-rejected".into(),
                "guild/123".into(),
            )
            .await?;
        mark_legacy_display(&data_dir, "thread-edit-rejected", "turn-edit-rejected")?;
        store
            .record_progress_update(ProgressUpdateDraft {
                thread_id: "thread-edit-rejected".into(),
                turn_id: "turn-edit-rejected".into(),
                source_item_id: "commentary-1".into(),
                source_part: 0,
                conversation_key: "guild/123".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "확인된 진행입니다.".into(),
                dedupe_key: "확인된 진행입니다.".into(),
            })
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..3 {
                let (mut stream, _) = listener.accept().await?;
                requests.push(read_mock_http_request(&mut stream).await?);
                match index {
                    0 => {
                        write_mock_http_response(
                            &mut stream,
                            200,
                            &discord_message_json("3011111111111111"),
                        )
                        .await?
                    }
                    1 => {
                        write_mock_http_response(
                            &mut stream,
                            403,
                            r#"{"message":"Missing Access","code":50001}"#,
                        )
                        .await?
                    }
                    _ => {
                        write_mock_http_response(
                            &mut stream,
                            200,
                            &discord_message_json("4011111111111111"),
                        )
                        .await?
                    }
                }
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_progress_updates(None).await;
        let (client, _events, _peer) = mock_rpc_client().await;
        let requests_for_turn = store
            .requests_for_turn("thread-edit-rejected".into(), "turn-edit-rejected".into())
            .await?;
        service
            .enqueue_and_dispatch(
                &client,
                "thread-edit-rejected",
                "turn-edit-rejected",
                &requests_for_turn,
                "확인된 최종 답변입니다.".into(),
                "answer-item",
                "completed",
            )
            .await?;
        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the final fallback")???;
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(
            requests[1]
                .starts_with("PATCH /api/v10/channels/123/messages/3011111111111111 HTTP/1.1")
        );
        assert!(requests[2].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(requests[2].contains("확인된 최종 답변입니다."));
        assert_eq!(
            store
                .outbox_group_state("thread-edit-rejected:turn-edit-rejected".into())
                .await?,
            "delivered"
        );
        assert!(
            store
                .turn_progress_message("thread-edit-rejected".into(), "turn-edit-rejected".into(),)
                .await?
                .expect("progress message state")
                .finalized
        );
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn uncertain_final_edit_is_not_retried_as_a_separate_message() -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-progress-edit-5xx-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        store
            .record_request(RequestInput {
                event_key: "synthetic:progress-edit-uncertain".into(),
                request_uuid: "request-progress-edit-uncertain".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-edit-uncertain".into()),
            })
            .await?;
        store
            .bind_turn(
                "request-progress-edit-uncertain".into(),
                "thread-edit-uncertain".into(),
                "turn-edit-uncertain".into(),
                "guild/123".into(),
            )
            .await?;
        mark_legacy_display(&data_dir, "thread-edit-uncertain", "turn-edit-uncertain")?;
        store
            .record_progress_update(ProgressUpdateDraft {
                thread_id: "thread-edit-uncertain".into(),
                turn_id: "turn-edit-uncertain".into(),
                source_item_id: "commentary-1".into(),
                source_part: 0,
                conversation_key: "guild/123".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "최종 검토를 진행 중입니다.".into(),
                dedupe_key: "최종 검토를 진행 중입니다.".into(),
            })
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let create = read_mock_http_request(&mut stream).await?;
            write_mock_http_response(&mut stream, 200, &discord_message_json("5011111111111111"))
                .await?;
            let (mut stream, _) = listener.accept().await?;
            let edit = read_mock_http_request(&mut stream).await?;
            write_mock_http_response(
                &mut stream,
                500,
                r#"{"message":"synthetic server error","code":0}"#,
            )
            .await?;
            Ok::<_, anyhow::Error>((create, edit))
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_progress_updates(None).await;
        store
            .enqueue_outbox(vec![OutboxDraft {
                group_id: "thread-edit-uncertain:turn-edit-uncertain".into(),
                part_order: 0,
                source_item_id: "answer-item".into(),
                destination_channel: "123".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "불확정 최종 답변입니다.".into(),
            }])
            .await?;
        service.flush_outbox().await;
        let (create, edit) = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the final edit attempt")???;
        assert!(create.starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(edit.starts_with("PATCH /api/v10/channels/123/messages/5011111111111111 HTTP/1.1"));
        assert_eq!(
            store
                .outbox_group_state("thread-edit-uncertain:turn-edit-uncertain".into())
                .await?,
            "uncertain"
        );
        assert!(store.pending_outbox().await?.is_empty());
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_sends_pending_commentary_once_and_does_not_retry_uncertain()
    -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("discodex-commentary-recovery-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        for (turn_id, item_id, body) in [
            ("turn-pending", "item-pending", "확인한 결과는 정상입니다."),
            (
                "turn-uncertain",
                "item-uncertain",
                "전송 여부를 다시 확인할 수 없습니다.",
            ),
        ] {
            let thread_id = format!("thread-{turn_id}");
            let request_uuid = format!("request-{turn_id}");
            store
                .record_request(RequestInput {
                    event_key: format!("synthetic:{request_uuid}"),
                    request_uuid: request_uuid.clone(),
                    conversation_key: "guild/123".into(),
                    channel_id: 123,
                    author_id: 7,
                    input_kind: "message".into(),
                    body: "synthetic input".into(),
                    thread_id: Some(thread_id.clone()),
                })
                .await?;
            store
                .bind_turn(
                    request_uuid,
                    thread_id.clone(),
                    turn_id.into(),
                    "guild/123".into(),
                )
                .await?;
            mark_legacy_display(&data_dir, &thread_id, turn_id)?;
            assert!(
                store
                    .record_progress_update(crate::store::ProgressUpdateDraft {
                        thread_id,
                        turn_id: turn_id.into(),
                        source_item_id: item_id.into(),
                        source_part: 0,
                        conversation_key: "guild/123".into(),
                        destination_channel: "123".into(),
                        destination_kind: "guild".into(),
                        recipient_user_id: None,
                        body: body.into(),
                        dedupe_key: crate::progress::dedupe_key(body),
                    })
                    .await?
            );
        }
        let pending = store.pending_progress_updates().await?;
        let uncertain = pending
            .iter()
            .find(|update| update.turn_id == "turn-uncertain")
            .expect("uncertain fixture");
        assert!(store.claim_progress_update(uncertain.id).await?);
        assert_eq!(store.recover_progress_updates().await?, 1);

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let request = read_mock_http_request(&mut stream).await?;
            write_mock_http_response(
                &mut stream,
                200,
                &discord_message_json("511111111111111111"),
            )
            .await?;
            Ok::<_, anyhow::Error>(request)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service.flush_progress_updates(None).await;
        service.flush_progress_updates(None).await;
        let request = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive pending update")???;
        assert!(request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(request.contains("확인한 결과는 정상입니다."));
        assert!(!request.contains("전송 여부를 다시 확인할 수 없습니다."));
        let connection = Connection::open(data_dir.join("state.sqlite"))?;
        let statuses: Vec<(String, String)> = {
            let mut statement = connection
                .prepare("SELECT turn_id,status FROM progress_updates ORDER BY turn_id")?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        assert_eq!(
            statuses,
            vec![
                ("turn-pending".into(), "delivered".into()),
                ("turn-uncertain".into(), "uncertain".into())
            ]
        );
        drop(connection);
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[tokio::test]
    async fn commentary_for_a_removed_or_unapproved_destination_is_not_queued() -> anyhow::Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("discodex-commentary-allowlist-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let request_uuid = "request-unapproved".to_owned();
        store
            .record_request(RequestInput {
                event_key: "synthetic:unapproved".into(),
                request_uuid: request_uuid.clone(),
                conversation_key: "guild/999".into(),
                channel_id: 999,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-999".into()),
            })
            .await?;
        store
            .bind_turn(
                request_uuid,
                "thread-999".into(),
                "turn-999".into(),
                "guild/999".into(),
            )
            .await?;
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy("http://127.0.0.1:9")
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        service
            .enqueue_progress_update(
                "thread-999",
                "turn-999",
                "commentary-1",
                "이 채널은 허용 목록에 없습니다.",
            )
            .await?;
        assert!(store.pending_progress_updates().await?.is_empty());
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn guild_commentary_opens_thread_and_posts_final_answer_to_parent_and_thread()
    -> anyhow::Result<()> {
        use crate::app_server::client::{AppServerEvent, mock_rpc_client};

        const ANSWER_MESSAGE: &str = "1011111111111111";
        let root = std::env::temp_dir().join(format!("discodex-guild-thread-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        fs::write(
            project_root.join("README.md"),
            "synthetic Markdown attachment",
        )?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:guild-thread-order".into(),
                request_uuid: "guild-thread-order-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                request.request_uuid.clone(),
                "app-thread".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..6 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_mock_http_request(&mut stream).await?;
                let body = if index == 1 {
                    format!(
                        r#"{{"id":"{ANSWER_MESSAGE}","guild_id":"999","parent_id":"123","owner_id":"111111111111111111","name":"결과를 확인했습니다.","type":11,"thread_metadata":{{"archived":false,"auto_archive_duration":1440,"archive_timestamp":"2026-11-17T00:00:00.000Z","locked":false,"create_timestamp":"2026-11-17T00:00:00.000Z"}}}}"#
                    )
                } else {
                    discord_message_json(ANSWER_MESSAGE)
                };
                write_mock_http_response(&mut stream, 200, &body).await?;
                requests.push(request);
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "threadId":"app-thread",
                        "turnId":"turn-1",
                        "item":{"id":"commentary-1","type":"agentMessage","phase":"commentary","text":"결과를 확인했습니다."}
                    }),
                },
            )
            .await?;
        service
            .flush_progress_updates(Some(("app-thread".into(), "turn-1".into())))
            .await;
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "threadId":"app-thread",
                        "turnId":"turn-1",
                        "item":{"id":"commentary-2","type":"agentMessage","phase":"commentary","text":"추가 확인 사항을 정리했습니다."}
                    }),
                },
            )
            .await?;
        service
            .flush_progress_updates(Some(("app-thread".into(), "turn-1".into())))
            .await;
        let requests = store
            .requests_for_turn("app-thread".into(), "turn-1".into())
            .await?;
        service
            .enqueue_and_dispatch(
                &client,
                "app-thread",
                "turn-1",
                &requests,
                "최종 답변입니다. `README.md`".into(),
                "answer-1",
                "completed",
            )
            .await?;

        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the complete thread delivery")???;
        assert_eq!(requests.len(), 6);
        assert!(requests[0].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(requests[0].contains("결과를 확인했습니다."));
        assert!(requests[1].starts_with(&format!(
            "POST /api/v10/channels/123/messages/{ANSWER_MESSAGE}/threads HTTP/1.1"
        )));
        assert!(requests[1].contains("결과를 확인했습니다."));
        assert!(requests[2].starts_with(&format!(
            "POST /api/v10/channels/{ANSWER_MESSAGE}/messages HTTP/1.1"
        )));
        assert!(requests[3].starts_with(&format!(
            "POST /api/v10/channels/{ANSWER_MESSAGE}/messages HTTP/1.1"
        )));
        assert!(requests[2].contains("결과를 확인했습니다."));
        assert!(requests[3].contains("추가 확인 사항을 정리했습니다."));
        assert!(requests[4].starts_with(&format!(
            "PATCH /api/v10/channels/123/messages/{ANSWER_MESSAGE} HTTP/1.1"
        )));
        assert!(requests[4].contains("최종 답변입니다."));
        assert!(!requests[4].contains("filename=\"README.md\""));
        assert!(requests[5].starts_with(&format!(
            "POST /api/v10/channels/{ANSWER_MESSAGE}/messages HTTP/1.1"
        )));
        assert!(requests[5].contains("최종 답변입니다."));
        assert!(requests[5].contains("filename=\"README.md\""));
        let binding = service
            .discord_thread_binding(ANSWER_MESSAGE.parse()?)
            .await?
            .expect("Discord work thread binding");
        assert_eq!(binding.app_thread_id, "app-thread");
        assert_eq!(binding.turn_id, "turn-1");
        assert_eq!(binding.conversation_key, "guild/123");
        assert_eq!(binding.parent_channel_id, "123");
        assert_eq!(
            store.outbox_group_state("app-thread:turn-1".into()).await?,
            "delivered"
        );

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn guild_final_answer_without_commentary_posts_directly_to_channel() -> anyhow::Result<()>
    {
        use crate::app_server::client::mock_rpc_client;

        let root = std::env::temp_dir().join(format!("discodex-no-commentary-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:no-commentary".into(),
                request_uuid: "no-commentary-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                request.request_uuid.clone(),
                "app-thread".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let request = read_mock_http_request(&mut stream).await?;
            write_mock_http_response(&mut stream, 200, &discord_message_json("1011111111111111"))
                .await?;
            Ok::<_, anyhow::Error>(request)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;
        let requests = store
            .requests_for_turn("app-thread".into(), "turn-1".into())
            .await?;
        service
            .enqueue_and_dispatch(
                &client,
                "app-thread",
                "turn-1",
                &requests,
                "최종 답변입니다.".into(),
                "answer-1",
                "completed",
            )
            .await?;
        let request = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the direct answer")???;
        assert!(request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(request.contains("최종 답변입니다."));
        assert!(!request.contains("thread"));
        assert_eq!(
            store.outbox_group_state("app-thread:turn-1".into()).await?,
            "delivered"
        );
        assert!(
            store
                .turn_progress_message("app-thread".into(), "turn-1".into())
                .await?
                .is_none()
        );
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_work_thread_falls_back_to_parent_channel_answer() -> anyhow::Result<()> {
        use crate::app_server::client::{AppServerEvent, mock_rpc_client};

        const ANSWER_MESSAGE: &str = "1011111111111111";
        const FINAL_MESSAGE: &str = "1011111111111112";
        let root =
            std::env::temp_dir().join(format!("discodex-thread-fallback-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:thread-fallback".into(),
                request_uuid: "thread-fallback-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                request.request_uuid.clone(),
                "app-thread".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_mock_http_request(&mut stream).await?;
                let (status, body) = match index {
                    0 => (200, discord_message_json(ANSWER_MESSAGE)),
                    1 => (
                        500,
                        r#"{"message":"synthetic lost create acknowledgement","code":0}"#.into(),
                    ),
                    2 => (404, r#"{"message":"unknown channel","code":10003}"#.into()),
                    3 => (200, discord_message_json(FINAL_MESSAGE)),
                    _ => (200, discord_message_json(ANSWER_MESSAGE)),
                };
                write_mock_http_response(&mut stream, status, &body).await?;
                requests.push(request);
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "threadId":"app-thread",
                        "turnId":"turn-1",
                        "item":{"id":"commentary-1","type":"agentMessage","phase":"commentary","text":"진행 상황"}
                    }),
                },
            )
            .await?;
        service
            .flush_progress_updates(Some(("app-thread".into(), "turn-1".into())))
            .await;
        let requests = store
            .requests_for_turn("app-thread".into(), "turn-1".into())
            .await?;
        service
            .enqueue_and_dispatch(
                &client,
                "app-thread",
                "turn-1",
                &requests,
                "최종 채널 답변".into(),
                "answer-1",
                "completed",
            )
            .await?;

        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not receive the channel fallback")???;
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(requests[1].starts_with(&format!(
            "POST /api/v10/channels/123/messages/{ANSWER_MESSAGE}/threads HTTP/1.1"
        )));
        assert!(
            requests[2].starts_with(&format!("GET /api/v10/channels/{ANSWER_MESSAGE} HTTP/1.1"))
        );
        assert!(requests[3].starts_with(&format!(
            "PATCH /api/v10/channels/123/messages/{ANSWER_MESSAGE} HTTP/1.1"
        )));
        assert!(requests[3].contains("최종 채널 답변"));
        let progress = store
            .turn_progress_message("app-thread".into(), "turn-1".into())
            .await?
            .expect("turn progress state");
        assert_eq!(progress.discord_thread_id, None);
        assert_eq!(progress.thread_state, "uncertain");
        assert_eq!(
            store.outbox_group_state("app-thread:turn-1".into()).await?,
            "delivered"
        );
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn lost_work_thread_create_response_is_recovered_from_answer_message()
    -> anyhow::Result<()> {
        use crate::app_server::client::{AppServerEvent, mock_rpc_client};

        const ANSWER_MESSAGE: &str = "1011111111111111";
        const BOT_ID: &str = "111111111111111111";
        let root =
            std::env::temp_dir().join(format!("discodex-thread-recovery-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:lost-thread-create".into(),
                request_uuid: "lost-thread-create-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                request.request_uuid,
                "app-thread".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..5 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_mock_http_request(&mut stream).await?;
                let (status, body) = match index {
                    0 => (200, discord_message_json(ANSWER_MESSAGE)),
                    1 => (
                        500,
                        r#"{"message":"synthetic lost create acknowledgement","code":0}"#.into(),
                    ),
                    2 => (
                        200,
                        format!(
                            r#"{{"id":"{ANSWER_MESSAGE}","guild_id":"999","parent_id":"123","owner_id":"{BOT_ID}","name":"확인 중인 응답","type":11,"thread_metadata":{{"archived":false,"auto_archive_duration":1440,"archive_timestamp":"2026-11-17T00:00:00.000Z","locked":false,"create_timestamp":"2026-11-17T00:00:00.000Z"}}}}"#
                        ),
                    ),
                    3 => (
                        200,
                        format!(r#"{{"id":"{BOT_ID}","username":"synthetic-bot"}}"#),
                    ),
                    _ => (200, discord_message_json(ANSWER_MESSAGE)),
                };
                write_mock_http_response(&mut stream, status, &body).await?;
                requests.push(request);
            }
            Ok::<_, anyhow::Error>(requests)
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, _peer) = mock_rpc_client().await;
        service
            .handle_event(
                &client,
                AppServerEvent {
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "threadId":"app-thread",
                        "turnId":"turn-1",
                        "item":{"id":"commentary-1","type":"agentMessage","phase":"commentary","text":"확인 중인 응답"}
                    }),
                },
            )
            .await?;
        service
            .flush_progress_updates(Some(("app-thread".into(), "turn-1".into())))
            .await;
        let requests = timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not recover the created thread")???;
        assert_eq!(requests.len(), 5);
        assert!(requests[0].starts_with("POST /api/v10/channels/123/messages HTTP/1.1"));
        assert!(requests[1].starts_with(&format!(
            "POST /api/v10/channels/123/messages/{ANSWER_MESSAGE}/threads HTTP/1.1"
        )));
        assert!(
            requests[2].starts_with(&format!("GET /api/v10/channels/{ANSWER_MESSAGE} HTTP/1.1"))
        );
        assert!(requests[3].starts_with("GET /api/v10/users/@me HTTP/1.1"));
        assert!(requests[4].starts_with(&format!(
            "POST /api/v10/channels/{ANSWER_MESSAGE}/messages HTTP/1.1"
        )));
        assert_eq!(
            requests
                .iter()
                .filter(|request| {
                    request.starts_with("POST /api/v10/channels/123/messages/")
                        && request.contains("/threads HTTP/1.1")
                })
                .count(),
            1
        );
        let progress = store
            .turn_progress_message("app-thread".into(), "turn-1".into())
            .await?
            .expect("turn progress state");
        assert_eq!(progress.discord_thread_id.as_deref(), Some(ANSWER_MESSAGE));
        assert_eq!(progress.thread_state, "created");
        assert!(store.pending_progress_updates().await?.is_empty());
        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn queued_turn_starts_after_parent_and_thread_answer_delivery() -> anyhow::Result<()> {
        use crate::app_server::client::mock_rpc_client;
        use std::sync::Mutex as StdMutex;

        const ANSWER_MESSAGE: &str = "1011111111111111";
        let root = std::env::temp_dir().join(format!("discodex-queue-order-{}", Uuid::new_v4()));
        let project_root = root.join("project");
        let data_dir = project_root.join(".discodex");
        fs::create_dir_all(&data_dir)?;
        let (config, resolved) = progress_test_config(&project_root, &data_dir);
        let store = BridgeStore::open(&data_dir.join("state.sqlite"), &project_root, "").await?;
        let (owner, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:queue-owner".into(),
                request_uuid: "queue-owner-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "owner input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .bind_turn(
                owner.request_uuid.clone(),
                "app-thread".into(),
                "owner-turn".into(),
                "guild/123".into(),
            )
            .await?;
        store
            .record_turn_event("app-thread".into(), "owner-turn".into(), "completed".into())
            .await?;
        store
            .ensure_turn_progress_message(
                "app-thread".into(),
                "owner-turn".into(),
                "123".into(),
                "guild".into(),
                None,
            )
            .await?;
        store
            .record_turn_progress_summary(
                "app-thread".into(),
                "owner-turn".into(),
                "작업을 확인했습니다.".into(),
            )
            .await?;
        assert!(
            store
                .claim_turn_progress_message_creation("app-thread".into(), "owner-turn".into(),)
                .await?
        );
        store
            .mark_turn_progress_message_created(
                "app-thread".into(),
                "owner-turn".into(),
                ANSWER_MESSAGE.into(),
                0,
                false,
                "running".into(),
                "작업을 확인했습니다.".into(),
            )
            .await?;
        store
            .mark_discord_thread_created(
                "app-thread".into(),
                "owner-turn".into(),
                ANSWER_MESSAGE.into(),
            )
            .await?;

        let (queued, inserted) = store
            .record_request(RequestInput {
                event_key: "synthetic:queue-next".into(),
                request_uuid: "queue-next-request".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "send".into(),
                body: "queued input".into(),
                thread_id: Some("app-thread".into()),
            })
            .await?;
        assert!(inserted);
        store
            .mark_request(queued.request_uuid.clone(), "queued".into(), None)
            .await?;
        store
            .set_request_preference_patch(
                queued.request_uuid.clone(),
                serde_json::to_string(&ThreadPreferencePatch {
                    model: Some(ThreadPreference::Value("queued-model".into())),
                    reasoning_effort: None,
                })?,
            )
            .await?;
        let attachment_path = root.join("queued-attachment.png");
        fs::write(&attachment_path, b"png")?;
        store
            .record_attachments(
                queued.request_uuid.clone(),
                vec![crate::files::CachedAttachment {
                    attachment_id: "queued-attachment-id".into(),
                    filename: "queued-attachment.png".into(),
                    path: attachment_path.clone(),
                    content_type: Some("image/png".into()),
                    size: 3,
                }],
            )
            .await?;
        let alternate_project = root.join("alternate-project");
        fs::create_dir_all(&alternate_project)?;
        let current_project = store
            .conversation_project(
                "guild/123".into(),
                "123".into(),
                "guild".into(),
                project_root.to_string_lossy().into_owned(),
            )
            .await?;
        store
            .set_conversation_project(
                "guild/123".into(),
                "123".into(),
                "guild".into(),
                alternate_project.to_string_lossy().into_owned(),
                current_project.project_version,
                project_root.to_string_lossy().into_owned(),
            )
            .await?
            .context("conversation project should change after queue receipt")?;
        store
            .select_thread(
                "guild/123".into(),
                "new-current-selection".into(),
                "123".into(),
                "guild".into(),
            )
            .await?;
        let queued_snapshot = store
            .request_by_event_key("synthetic:queue-next".into())
            .await?
            .expect("queued request keeps its receipt context");
        assert_eq!(queued_snapshot.project_root, project_root.to_string_lossy());
        assert_eq!(
            queued_snapshot.project_version,
            current_project.project_version
        );
        assert_eq!(queued_snapshot.thread_id.as_deref(), Some("app-thread"));
        assert_eq!(queued_snapshot.channel_id, "123");

        let timeline = Arc::new(StdMutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let http_timeline = timeline.clone();
        let server = tokio::spawn(async move {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_mock_http_request(&mut stream).await?;
                let label = match index {
                    0 => {
                        anyhow::ensure!(request.starts_with(&format!(
                            "PATCH /api/v10/channels/123/messages/{ANSWER_MESSAGE} HTTP/1.1"
                        )));
                        anyhow::ensure!(request.contains("owner final answer"));
                        "discord:parent-edit-rejected"
                    }
                    1 => {
                        anyhow::ensure!(
                            request.starts_with("POST /api/v10/channels/123/messages HTTP/1.1")
                        );
                        anyhow::ensure!(request.contains("owner final answer"));
                        "discord:parent-fallback"
                    }
                    _ => {
                        anyhow::ensure!(request.starts_with(&format!(
                            "POST /api/v10/channels/{ANSWER_MESSAGE}/messages HTTP/1.1"
                        )));
                        anyhow::ensure!(request.contains("owner final answer"));
                        "discord:thread-answer"
                    }
                };
                http_timeline
                    .lock()
                    .expect("timeline lock")
                    .push(label.into());
                write_mock_http_response(
                    &mut stream,
                    if index == 0 { 403 } else { 200 },
                    &discord_message_json(ANSWER_MESSAGE),
                )
                .await?;
            }
            anyhow::Ok(())
        });
        let service = BridgeService::new(
            config,
            resolved,
            store.clone(),
            Arc::new(
                HttpBuilder::new("synthetic-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        )?;
        service
            .startup_recovery_done
            .store(true, std::sync::atomic::Ordering::Release);
        let (client, _events, mut peer) = mock_rpc_client().await;
        let app_timeline = timeline.clone();
        let project_cwd = project_root.to_string_lossy().into_owned();
        let expected_attachment_path = attachment_path.to_string_lossy().into_owned();
        let responder = tokio::spawn(async move {
            let mut methods = Vec::new();
            let mut read_count = 0;
            loop {
                let request = next_rpc(&mut peer).await?;
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                methods.push(method.clone());
                let result = match method.as_str() {
                    "thread/read" => {
                        read_count += 1;
                        json!({"thread":{"id":"app-thread","cwd":project_cwd,"status":"idle"}})
                    }
                    "thread/resume" => json!({}),
                    "turn/start" => {
                        anyhow::ensure!(
                            request.pointer("/params/model").and_then(Value::as_str)
                                == Some("queued-model")
                        );
                        let inputs = request
                            .pointer("/params/input")
                            .and_then(Value::as_array)
                            .context("queued turn/start input was missing")?;
                        anyhow::ensure!(inputs.iter().any(|input| {
                            input.get("type").and_then(Value::as_str) == Some("text")
                                && input
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|text| text.contains("queued-attachment.png"))
                        }));
                        anyhow::ensure!(inputs.iter().any(|input| {
                            input.get("type").and_then(Value::as_str) == Some("localImage")
                                && input
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .is_some_and(|path| path == expected_attachment_path)
                        }));
                        app_timeline
                            .lock()
                            .expect("timeline lock")
                            .push("app:turn-start".into());
                        json!({"turn":{"id":"queued-turn"}})
                    }
                    _ => anyhow::bail!("unexpected App Server method {method}"),
                };
                if method == "turn/start" {
                    let client_id = request
                        .pointer("/params/clientUserMessageId")
                        .and_then(Value::as_str)
                        .context("queued turn/start had no clientUserMessageId")?
                        .to_owned();
                    let result = json!({"turn":{"id":"queued-turn"}});
                    send_rpc_result(&mut peer, &request, result).await?;
                    // The following item lookup must correlate to the ID written by turn/start.
                    let items = next_rpc(&mut peer).await?;
                    anyhow::ensure!(items["method"] == "thread/items/list");
                    app_timeline
                        .lock()
                        .expect("timeline lock")
                        .push("app:thread-items-list".into());
                    send_rpc_result(
                        &mut peer,
                        &items,
                        json!({"data":[{"id":"queued-user-item","type":"userMessage","clientId":client_id,"content":[{"type":"text","text":"queued input"}]}]}),
                    )
                    .await?;
                    let turns = next_rpc(&mut peer).await?;
                    anyhow::ensure!(turns["method"] == "thread/turns/list");
                    app_timeline
                        .lock()
                        .expect("timeline lock")
                        .push("app:thread-turns-list".into());
                    send_rpc_result(
                        &mut peer,
                        &turns,
                        json!({"data":[{"id":"queued-turn","status":"inProgress"}]}),
                    )
                    .await?;
                    break;
                }
                send_rpc_result(&mut peer, &request, result).await?;
                anyhow::ensure!(read_count <= 4, "unexpected number of thread/read calls");
            }
            anyhow::Ok(methods)
        });
        let owner_requests = store
            .requests_for_turn("app-thread".into(), "owner-turn".into())
            .await?;
        service
            .enqueue_and_dispatch(
                &client,
                "app-thread",
                "owner-turn",
                &owner_requests,
                "owner final answer".into(),
                "owner-answer",
                "completed",
            )
            .await?;
        timeout(Duration::from_secs(3), server)
            .await
            .context("mock Discord did not complete the previous turn delivery")???;
        let methods = timeout(Duration::from_secs(3), responder)
            .await
            .context("mock App Server did not start the queued turn")???;
        assert_eq!(
            methods,
            [
                "thread/read",
                "thread/read",
                "thread/read",
                "thread/resume",
                "thread/read",
                "turn/start",
            ]
        );
        let timeline = timeline.lock().expect("timeline lock").clone();
        assert_eq!(
            &timeline[..4],
            [
                "discord:parent-edit-rejected",
                "discord:parent-fallback",
                "discord:thread-answer",
                "app:turn-start"
            ]
        );
        let status = store
            .request_by_event_key("synthetic:queue-next".into())
            .await?
            .expect("queued request record");
        assert_eq!(status.status, "running");
        assert_eq!(status.turn_id.as_deref(), Some("queued-turn"));
        assert_eq!(
            store
                .outbox_group_state("app-thread:owner-turn".into())
                .await?,
            "delivered"
        );
        assert_eq!(
            store
                .request_by_event_key("synthetic:queue-owner".into())
                .await?
                .expect("previous turn request")
                .status,
            "completed"
        );

        client.close().await;
        drop(service);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn progress_test_config(project_root: &Path, data_dir: &Path) -> (AppConfig, ResolvedConfig) {
        (
            AppConfig {
                schema_version: crate::config::SCHEMA_VERSION,
                default_project_root: project_root.to_string_lossy().into_owned(),
                discord: DiscordConfig {
                    token: String::new(),
                    allowed_channel_ids: vec!["123".into()],
                    allowed_dm_user_ids: vec!["7".into()],
                },
                app_server: AppServerConfig {
                    codex_executable: String::new(),
                    codex_home: String::new(),
                    socket_path: String::new(),
                    model: String::new(),
                    reasoning_effort: String::new(),
                    connect_timeout_seconds: 10,
                    request_timeout_seconds: 30,
                },
                behavior: BehaviorConfig::default(),
            },
            ResolvedConfig {
                project_root: project_root.to_path_buf(),
                data_dir: data_dir.to_path_buf(),
                codex_executable: PathBuf::new(),
                codex_home: PathBuf::new(),
                socket_path: None,
                model: None,
            },
        )
    }

    async fn next_rpc(peer: &mut WebSocketStream<DuplexStream>) -> anyhow::Result<Value> {
        let frame = timeout(Duration::from_secs(2), peer.next())
            .await
            .context("mock App Server timed out waiting for an RPC")?
            .context("mock App Server websocket closed before an RPC")??;
        Ok(serde_json::from_str(&frame.into_text()?)?)
    }

    async fn send_rpc_result(
        peer: &mut WebSocketStream<DuplexStream>,
        request: &Value,
        result: Value,
    ) -> anyhow::Result<()> {
        peer.send(Message::Text(
            json!({"id":request["id"],"result":result})
                .to_string()
                .into(),
        ))
        .await?;
        Ok(())
    }

    fn mark_legacy_display(data_dir: &Path, thread_id: &str, turn_id: &str) -> anyhow::Result<()> {
        let connection = Connection::open(data_dir.join("state.sqlite"))?;
        connection.execute(
            "UPDATE turns SET delivery_status='legacy' WHERE thread_id=?1 AND turn_id=?2",
            rusqlite::params![thread_id, turn_id],
        )?;
        Ok(())
    }

    fn discord_message_json(message_id: &str) -> String {
        format!(
            r#"{{"id":"{message_id}","channel_id":"123","author":{{"id":"111111111111111111","username":"synthetic"}},"content":"synthetic output","timestamp":"2026-11-17T00:00:00.000Z","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}}"#
        )
    }

    async fn read_mock_http_request(stream: &mut tokio::net::TcpStream) -> anyhow::Result<String> {
        let mut request = Vec::new();
        let header_end = loop {
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
            let mut buffer = [0u8; 1024];
            let count = stream.read(&mut buffer).await?;
            anyhow::ensure!(count > 0, "request ended before HTTP headers");
            request.extend_from_slice(&buffer[..count]);
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let mut buffer = [0u8; 1024];
            let count = stream.read(&mut buffer).await?;
            anyhow::ensure!(count > 0, "request body ended early");
            request.extend_from_slice(&buffer[..count]);
        }
        Ok(String::from_utf8_lossy(&request).into_owned())
    }

    async fn write_mock_http_response(
        stream: &mut tokio::net::TcpStream,
        status: u16,
        body: &str,
    ) -> anyhow::Result<()> {
        let reason = if status == 200 {
            "OK"
        } else {
            "Internal Server Error"
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        Ok(())
    }
}

pub fn same_project_path(value: &str, expected: &Path) -> bool {
    let actual = Path::new(value);
    let actual = actual
        .canonicalize()
        .unwrap_or_else(|_| actual.to_path_buf());
    let expected = expected
        .canonicalize()
        .unwrap_or_else(|_| expected.to_path_buf());
    normalize_windows_path(&actual.to_string_lossy())
        == normalize_windows_path(&expected.to_string_lossy())
}

fn normalize_windows_path(value: &str) -> String {
    let mut path = value.trim().replace('/', "\\").to_lowercase();
    if let Some(rest) = path.strip_prefix("\\\\?\\unc\\") {
        path = format!("\\\\{rest}");
    } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
        path = rest.to_owned();
    }
    if path.len() > 3 {
        path = path.trim_end_matches('\\').to_owned();
    }
    path
}

#[cfg(test)]
mod path_tests {
    use super::{same_project_path, sessions_from_threads};
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn project_ownership_accepts_case_and_separator_aliases_only_for_same_root() {
        let parent = std::env::temp_dir().join(format!("discodex-project-path-{}", Uuid::new_v4()));
        let root = parent.join("Project");
        let other = parent.join("Other");
        fs::create_dir_all(&root).expect("create project root");
        fs::create_dir_all(&other).expect("create other project root");

        let alias = root.to_string_lossy().replace('\\', "/").to_uppercase();
        assert!(same_project_path(&alias, &root));
        assert!(!same_project_path(&other.to_string_lossy(), &root));
        fs::remove_dir_all(parent).expect("remove temporary project roots");
    }

    #[test]
    fn session_lists_include_only_the_current_project() {
        let parent =
            std::env::temp_dir().join(format!("discodex-session-scope-{}", Uuid::new_v4()));
        let current = parent.join("current-project");
        let other = parent.join("other-project");
        fs::create_dir_all(&current).expect("create current project");
        fs::create_dir_all(&other).expect("create other project");
        let sessions = sessions_from_threads(
            vec![
                serde_json::json!({
                    "id":"current-session",
                    "cwd":current,
                    "title":"Current title",
                    "preview":"A readable session preview"
                }),
                serde_json::json!({"id":"other-session","cwd":other}),
            ],
            &current,
        );
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "current-session");
        assert_eq!(sessions[0].title, "Current title");
        assert_eq!(sessions[0].preview, "A readable session preview");
        fs::remove_dir_all(parent).expect("remove temporary projects");
    }

    #[test]
    fn session_list_uses_title_and_preview_without_showing_the_id() {
        let sessions = vec![super::SessionSummary {
            id: "private-thread-id-123".into(),
            title: "Release checklist".into(),
            preview: "Check the Windows build and update the changelog".into(),
            status: "idle".into(),
        }];
        let output = super::sessions_page_text(&sessions, 1);
        assert!(output.contains("Release checklist"));
        assert!(output.contains("Check the Windows build"));
        assert!(output.contains("idle"));
        assert!(!output.contains("private-thread-id-123"));
    }

    #[test]
    fn session_reference_resolves_titles_previews_and_optional_exact_ids() {
        let sessions = vec![
            super::SessionSummary {
                id: "thread-dashboard".into(),
                title: "Dashboard".into(),
                preview: "Fix pagination on the overview".into(),
                status: "idle".into(),
            },
            super::SessionSummary {
                id: "thread-billing".into(),
                title: "Dashboard".into(),
                preview: "Update billing metrics".into(),
                status: "idle".into(),
            },
            super::SessionSummary {
                id: "thread-release".into(),
                title: "Release checklist".into(),
                preview: "Prepare the deployment notes".into(),
                status: "idle".into(),
            },
        ];

        assert_eq!(
            super::resolve_session_reference_in_list(&sessions, "release checklist")
                .expect("resolve by title")
                .id,
            "thread-release"
        );
        assert_eq!(
            super::resolve_session_reference_in_list(&sessions, "Update billing metrics")
                .expect("resolve by preview")
                .id,
            "thread-billing"
        );
        assert_eq!(
            super::resolve_session_reference_in_list(&sessions, "thread-dashboard")
                .expect("resolve by optional exact ID")
                .id,
            "thread-dashboard"
        );
        let error = super::resolve_session_reference_in_list(&sessions, "Dashboard")
            .expect_err("duplicate title is ambiguous")
            .to_string();
        assert!(error.contains("Fix pagination"));
        assert!(error.contains("Update billing metrics"));
        assert!(!error.contains("thread-dashboard"));
        assert!(!error.contains("thread-billing"));
    }
}

fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }
    let mut pieces = Vec::new();
    let mut remaining = text;
    while !remaining.is_empty() {
        let end = remaining
            .char_indices()
            .nth(max_chars)
            .map(|(index, _)| index)
            .unwrap_or(remaining.len());
        let candidate = &remaining[..end];
        let split = candidate
            .rfind('\n')
            .filter(|index| *index > max_chars / 2)
            .map(|index| index + 1)
            .unwrap_or(end);
        pieces.push(remaining[..split].to_owned());
        remaining = &remaining[split..];
    }
    pieces
}

fn limit_discord(content: &str) -> String {
    content.chars().take(1900).collect()
}

async fn safe_send(http: &Http, channel: ChannelId, content: String) -> Result<u64> {
    let message = channel
        .send_message(
            http,
            CreateMessage::new()
                .content(limit_discord(&content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .context("Discord message delivery failed")?;
    Ok(message.id.get())
}

async fn safe_send_with_attachments(
    http: &Http,
    channel: ChannelId,
    content: String,
    paths: &[String],
) -> Result<u64> {
    let mut attachments = Vec::with_capacity(paths.len());
    for path in paths {
        attachments.push(crate::files::prepare_local_file(Path::new(path)).await?);
    }
    let message = channel
        .send_message(
            http,
            CreateMessage::new()
                .content(limit_discord(&content))
                .add_files(attachments)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .context("Discord message with Markdown attachments failed")?;
    Ok(message.id.get())
}

fn mentioned_markdown_files(answer: &str, project_root: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut candidates = answer
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let mut cursor = 0;
    while let Some(relative_start) = answer[cursor..].find('`') {
        let start = cursor + relative_start;
        let run_length = answer[start..]
            .chars()
            .take_while(|character| *character == '`')
            .count();
        let delimiter = "`".repeat(run_length);
        let content_start = start + run_length;
        let Some(relative_end) = answer[content_start..].find(&delimiter) else {
            break;
        };
        let content_end = content_start + relative_end;
        candidates.extend(
            answer[content_start..content_end]
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned),
        );
        cursor = content_end + run_length;
    }
    let mut link_cursor = 0;
    while let Some(relative_start) = answer[link_cursor..].find("](") {
        let destination_start = link_cursor + relative_start + 2;
        let Some(relative_end) = answer[destination_start..].find(')') else {
            break;
        };
        let destination_end = destination_start + relative_end;
        candidates.push(answer[destination_start..destination_end].trim().to_owned());
        link_cursor = destination_end + 1;
    }
    for token in &candidates {
        let token = token.as_str();
        let mut candidate = if let Some((_, destination)) = token.rsplit_once("](") {
            destination.split(')').next().unwrap_or(destination)
        } else {
            token
        };
        if let Some(path) = candidate
            .strip_prefix('<')
            .and_then(|value| value.strip_suffix('>'))
        {
            candidate = path;
        }
        candidate = candidate
            .trim_start_matches(['[', '(', '`', '\'', '"', '*', '_'])
            .trim_end_matches([
                '`', '\'', '"', ']', ')', '>', ',', ';', '!', '?', '.', '*', '_',
            ]);
        let lowercase = candidate.to_ascii_lowercase();
        let Some(extension_end) = lowercase.rfind(".md").map(|index| index + 3) else {
            continue;
        };
        let suffix = &candidate[extension_end..];
        if !suffix.is_empty() && !suffix.starts_with(['#', '?']) {
            continue;
        }
        let candidate = &candidate[..extension_end];
        let candidate = candidate.replace("%20", " ");
        let mentioned = Path::new(&candidate);
        let path = if mentioned.is_absolute() {
            mentioned.to_path_buf()
        } else {
            project_root.join(mentioned)
        };
        let Ok(path) = std::fs::canonicalize(path) else {
            continue;
        };
        if !path.is_file()
            || !path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let key = path.to_string_lossy().to_lowercase();
        if seen.insert(key) {
            result.push(path);
            if result.len() == MAX_THREAD_MARKDOWN_ATTACHMENTS {
                break;
            }
        }
    }
    result
}

fn thread_markdown_attachments(
    destination_kind: &str,
    has_work_thread: bool,
    answer: &str,
    project_root: &Path,
) -> Vec<PathBuf> {
    if destination_kind == "guild" && has_work_thread {
        mentioned_markdown_files(answer, project_root)
    } else {
        Vec::new()
    }
}

pub fn sessions_page_text(sessions: &[SessionSummary], page: usize) -> String {
    if page == 0 {
        return "세션 목록 페이지는 1부터 시작합니다.".to_owned();
    }
    if sessions.is_empty() {
        return "현재 프로젝트에서 사용할 수 있는 Codex 세션이 없습니다.".to_owned();
    }
    let pages = sessions.len().div_ceil(PAGE_SIZE);
    if page > pages {
        return format!("세션 목록은 {pages}페이지까지 있습니다.");
    }
    let start = (page - 1) * PAGE_SIZE;
    let mut lines = vec![format!(
        "프로젝트 세션 {}개 · {page}/{pages}페이지",
        sessions.len()
    )];
    for session in sessions.iter().skip(start).take(PAGE_SIZE) {
        let title = clean_single_line(session.display_title(), 36);
        let preview = session.preview.trim();
        let preview_suffix = if preview.is_empty()
            || normalize_session_text(session.display_title()) == normalize_session_text(preview)
        {
            String::new()
        } else {
            format!(" — {}", clean_single_line(preview, 54))
        };
        lines.push(format!(
            "• **{title}**{preview_suffix} · {}",
            clean_single_line(&session.status, 12)
        ));
    }
    if page < pages {
        lines.push(format!("다음 페이지: `/sessions page:{}`", page + 1));
    }
    if page > 1 {
        lines.push(format!("이전 페이지: `/sessions page:{}`", page - 1));
    }
    lines.push("`/use` 또는 `/send` 모달에서 제목·preview로 선택하거나 목록 밖 세션의 제목·preview를 입력하세요. ID 입력은 보조 경로입니다.".into());
    lines.join("\n")
}

#[cfg(test)]
mod live_bridge_test {
    use super::*;
    use anyhow::{Context, Result, anyhow, bail};
    use rusqlite::Connection;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::time::{Instant, sleep, timeout};

    async fn wait_for_command_started(
        events: &mut mpsc::UnboundedReceiver<Incoming>,
        thread_id: &str,
        turn_id: &str,
        timeout_seconds: u64,
    ) -> Result<()> {
        timeout(Duration::from_secs(timeout_seconds), async {
            while let Some(incoming) = events.recv().await {
                if let Incoming::Notification(event) = incoming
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

    #[tokio::test]
    #[ignore = "delays one synthetic steer on the dedicated App Server test session until its real turn completes"]
    async fn live_bridge_recovers_steer_rejection_after_real_turn_completion() -> Result<()> {
        const TEST_THREAD_ID: &str = "01a1e46d-01f1-7160-b24f-3686f26f4d20";
        let config = AppConfig::load()?;
        let resolved = config.resolved()?;
        let (daemon, client, mut events) = crate::app_server::connect(&config, &resolved).await?;
        if daemon.server_version != crate::app_server::SUPPORTED_SERVER_VERSION {
            bail!("live steer-race test connected to an unexpected App Server version");
        }
        if !client
            .thread_is_in_project(TEST_THREAD_ID, &resolved.project_root)
            .await?
        {
            bail!("dedicated live test session is missing or belongs to another project");
        }

        let store = BridgeStore::open(
            &resolved.data_dir.join("state.sqlite"),
            &resolved.project_root,
            "",
        )
        .await?;
        let service = Arc::new(BridgeService::new(
            config.clone(),
            resolved.clone(),
            store.clone(),
            Arc::new(Http::new(&config.discord.token)),
        )?);
        service.accept_connection(&daemon, &client).await?;
        service
            .set_connection(
                Some(client.clone()),
                Some(daemon.server_version.clone()),
                "connected",
            )
            .await;

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (service_event_tx, service_event_rx) = mpsc::channel(256);
        let event_relay_task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(event.clone()).is_err() {
                    break;
                }
                if service_event_tx.send(event).await.is_err() {
                    break;
                }
            }
        });
        let event_task = tokio::spawn(
            service
                .clone()
                .process_events(client.clone(), service_event_rx),
        );
        let run_id = Uuid::new_v4().to_string();
        let channel_id = (1u64..)
            .find(|id| !config.discord.allowed_channel_ids.contains(&id.to_string()))
            .ok_or_else(|| anyhow!("could not choose an unconfigured synthetic destination"))?;
        let conversation = Conversation {
            key: format!("guild/{channel_id}"),
            channel_id,
            author_id: 0,
            kind: "guild".into(),
        };
        store
            .select_thread(
                conversation.key.clone(),
                TEST_THREAD_ID.into(),
                channel_id.to_string(),
                "guild".into(),
            )
            .await?;

        let command_marker = format!("DISCODEX-END-RACE-{}", Uuid::new_v4().simple());
        service
            .submit(SubmitInput {
                event_key: format!("live-steer-end:first:{run_id}"),
                conversation: conversation.clone(),
                body: format!(
                    "Use PowerShell to run exactly `Start-Sleep -Seconds 5; Write-Output '{command_marker}'`, wait for it to finish, and include `{command_marker}` in your final answer. Do not modify files."
                ),
                attachments: Vec::new(),
                explicit_thread_id: Some(TEST_THREAD_ID.into()),
                new_session_title: None,
                input_kind: "live-race-test".into(),
                expected_project_version: None,
            })
            .await?;
        let first_request = store
            .latest_status(conversation.key.clone(), channel_id.to_string())
            .await?
            .latest_request
            .context("first live request was not persisted")?;
        let first_turn_id = first_request
            .turn_id
            .context("first turn ID was not persisted")?;
        wait_for_command_started(&mut event_rx, TEST_THREAD_ID, &first_turn_id, 30).await?;

        let release_steer = service.hold_next_steer().await;
        let second_run_id = run_id.clone();
        let second_conversation = conversation.clone();
        let second_submit = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .submit(SubmitInput {
                        event_key: format!("live-steer-end:second:{second_run_id}"),
                        conversation: second_conversation,
                        body: format!(
                            "Reply with exactly this synthetic marker and no other text: {command_marker}-STEERED"
                        ),
                        attachments: Vec::new(),
                        explicit_thread_id: Some(TEST_THREAD_ID.into()),
                        new_session_title: None,
                        input_kind: "live-race-test".into(),
                        expected_project_version: None,
                    })
                    .await
            })
        };
        timeout(Duration::from_secs(30), service.wait_for_held_steer())
            .await
            .context("BridgeService did not observe the real active turn before steer")?;
        let terminal = wait_for_terminal(&client, TEST_THREAD_ID, &first_turn_id, 120).await?;
        let terminal_status = turn_status(&terminal)
            .context("real first turn reached a terminal state without a status")?
            .to_owned();
        if !is_terminal_status(&terminal_status) {
            bail!("real first turn did not finish before the gated steer was released");
        }
        release_steer
            .send(())
            .map_err(|_| anyhow!("BridgeService steer gate closed before release"))?;
        let second_result = timeout(Duration::from_secs(60), second_submit)
            .await
            .context("BridgeService did not settle after real steer rejection")??;
        second_result?;

        let database_path = resolved.data_dir.join("state.sqlite");
        let connection = Connection::open(&database_path)?;
        let (second_request_id, second_turn_id): (String, Option<String>) = connection.query_row(
            "SELECT request_uuid,turn_id FROM requests WHERE discord_event_key=?1",
            [format!("live-steer-end:second:{run_id}")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let rejected_steers: i64 = connection.query_row(
            "SELECT COUNT(*) FROM rpc_commands WHERE request_uuid=?1 AND method='turn/steer' AND transport_state='rejected'",
            [&second_request_id],
            |row| row.get(0),
        )?;
        let fallback_starts: i64 = connection.query_row(
            "SELECT COUNT(*) FROM rpc_commands WHERE request_uuid=?1 AND method='turn/start' AND transport_state='accepted'",
            [&second_request_id],
            |row| row.get(0),
        )?;
        let second_turn_id = second_turn_id.context("fallback turn ID was not persisted")?;
        if rejected_steers != 1 || fallback_starts != 1 || second_turn_id == first_turn_id {
            bail!(
                "BridgeService did not create exactly one fallback turn after the real steer rejection"
            );
        }
        drop(connection);

        wait_for_terminal(&client, TEST_THREAD_ID, &second_turn_id, 120).await?;
        let binding_deadline = Instant::now() + Duration::from_secs(20);
        let bound_request = loop {
            let requests = store
                .requests_for_turn(TEST_THREAD_ID.into(), second_turn_id.clone())
                .await?;
            if let Some(request) = requests
                .into_iter()
                .find(|request| request.request_uuid == second_request_id)
                && request.item_id.is_some()
                && request.status == "failed"
            {
                break request;
            }
            if Instant::now() >= binding_deadline {
                bail!(
                    "real fallback turn did not bind its user item and completion to the original request"
                );
            }
            sleep(Duration::from_millis(250)).await;
        };
        if bound_request.turn_id.as_deref() != Some(second_turn_id.as_str()) {
            bail!("fallback user item was bound to a different turn");
        }
        let connection = Connection::open(&database_path)?;
        let (stored_turn_status, answer_available): (String, i64) = connection.query_row(
            "SELECT status,answer_available FROM turns WHERE thread_id=?1 AND turn_id=?2",
            (TEST_THREAD_ID, &second_turn_id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let delivery_state = store
            .outbox_group_state(format!("{TEST_THREAD_ID}:{second_turn_id}"))
            .await?;
        if stored_turn_status != "completed" || answer_available != 1 || delivery_state != "failed"
        {
            bail!("fallback turn did not complete or its unallowlisted delivery was not blocked");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "threadId":TEST_THREAD_ID,
            "firstTurnId":first_turn_id,
            "firstTurnTerminalStatus":terminal_status,
            "secondTurnId":second_turn_id,
            "secondRequestStatus":bound_request.status,
            "secondUserItemId":bound_request.item_id,
            "storedTurnStatus":stored_turn_status,
            "answerAvailable":answer_available == 1,
            "localDeliveryState":delivery_state,
            "rejectedSteerRpcCount":rejected_steers,
            "acceptedFallbackTurnStartCount":fallback_starts,
            "discordRequestSent":false,
            "verified":{"realServerReachedTerminalBeforeSteer":true,"fallbackTurnStartedOnce":true,"inputItemBoundToFallbackTurn":true,"unallowlistedDiscordDeliveryBlocked":true}
        });
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("live-steer-end-race.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;

        client.close().await;
        event_task.abort();
        let _ = event_task.await;
        event_relay_task.abort();
        let _ = event_relay_task.await;
        drop(service);
        drop(store);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "writes one synthetic input through BridgeService to the dedicated live test session"]
    async fn live_bridge_persists_app_server_input_and_item_correlation() -> Result<()> {
        let config = AppConfig::load()?;
        let resolved = config.resolved()?;
        let (daemon, client, mut events) = crate::app_server::connect(&config, &resolved).await?;
        let store = BridgeStore::open(
            &resolved.data_dir.join("state.sqlite"),
            &resolved.project_root,
            "",
        )
        .await?;
        let service = Arc::new(BridgeService::new(
            config.clone(),
            resolved.clone(),
            store,
            Arc::new(Http::new(&config.discord.token)),
        )?);
        service.accept_connection(&daemon, &client).await?;
        service
            .set_connection(
                Some(client.clone()),
                Some(daemon.server_version.clone()),
                "connected",
            )
            .await;

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_task = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(event).is_err() {
                    break;
                }
            }
        });
        let run_id = Uuid::new_v4().to_string();
        let marker = format!("DISCODEX-BRIDGE-{}", Uuid::new_v4().simple());
        let channel_id = (0u64..)
            .find(|id| !config.discord.allowed_channel_ids.contains(&id.to_string()))
            .ok_or_else(|| anyhow!("could not choose an unconfigured synthetic destination"))?;
        let conversation = Conversation {
            key: format!("guild/{channel_id}"),
            channel_id,
            author_id: 0,
            kind: "guild".into(),
        };
        service
            .submit(SubmitInput {
                event_key: format!("live-bridge:{run_id}"),
                conversation: conversation.clone(),
                body: format!(
                    "Reply with exactly this synthetic marker and no other text: {marker}"
                ),
                attachments: Vec::new(),
                explicit_thread_id: None,
                new_session_title: Some(format!("discodex-bridge-test-{run_id}")),
                input_kind: "live-test".into(),
                expected_project_version: None,
            })
            .await?;
        let status = service
            .store
            .latest_status(conversation.key.clone(), channel_id.to_string())
            .await?;
        let request = status
            .latest_request
            .ok_or_else(|| anyhow!("BridgeService did not persist the test request"))?;
        let thread_id = request
            .thread_id
            .clone()
            .ok_or_else(|| anyhow!("BridgeService did not bind the new session ID"))?;
        let turn_id = request
            .turn_id
            .clone()
            .ok_or_else(|| anyhow!("BridgeService did not bind the actual turn ID"))?;
        let terminal = wait_for_terminal(&client, &thread_id, &turn_id, 120).await?;

        let mut saw_terminal_event = false;
        loop {
            let incoming = match timeout(Duration::from_secs(3), event_rx.recv()).await {
                Ok(Some(incoming)) => incoming,
                _ => break,
            };
            let Incoming::Notification(event) = incoming else {
                continue;
            };
            if event.params.get("threadId").and_then(Value::as_str) != Some(&thread_id) {
                continue;
            }
            if event.method == "item/agentMessage/delta" {
                continue;
            }
            if event
                .params
                .get("turnId")
                .and_then(Value::as_str)
                .is_some_and(|id| id != turn_id)
            {
                continue;
            }
            if event.method == "turn/completed" {
                saw_terminal_event = true;
            }
            service.handle_event(&client, event).await?;
            if saw_terminal_event {
                break;
            }
        }
        if !saw_terminal_event {
            service
                .deliver_completed(&client, &thread_id, &turn_id)
                .await?;
        }

        let requests = service
            .store
            .requests_for_turn(thread_id.clone(), turn_id.clone())
            .await?;
        let correlated = requests
            .iter()
            .find(|record| record.request_uuid == request.request_uuid)
            .ok_or_else(|| anyhow!("test request was not correlated to its turn"))?;
        let items = list_turn_items(&client, &thread_id, &turn_id).await?;
        let user_items = items
            .iter()
            .filter(|item| {
                item.get("type").and_then(Value::as_str) == Some("userMessage")
                    && item.get("clientId").and_then(Value::as_str)
                        == Some(request.client_user_message_id.as_str())
            })
            .collect::<Vec<_>>();
        if user_items.len() != 1 {
            bail!("BridgeService clientUserMessageId did not map to exactly one userMessage item");
        }
        let item_id = user_items[0]
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("correlated userMessage has no item ID"))?;
        if correlated.item_id.as_deref() != Some(item_id) {
            bail!("BridgeService stored item ID did not match the official item history");
        }
        let answer = items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage"))
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !answer.contains(&marker) {
            bail!("BridgeService test turn did not return its synthetic marker");
        }
        let group_state = service
            .store
            .outbox_group_state(format!("{thread_id}:{turn_id}"))
            .await?;
        if group_state != "failed" {
            bail!("synthetic outbox destination was expected to be blocked, got `{group_state}`");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "threadId":thread_id,
            "requestUuid":request.request_uuid,
            "clientUserMessageId":request.client_user_message_id,
            "itemId":item_id,
            "turnId":turn_id,
            "turnStatus":turn_status(&terminal),
            "storedItemId":correlated.item_id,
            "outboxState":group_state,
            "syntheticDestination":channel_id,
            "discordMessageSent":false
        });
        let evidence_dir = resolved.data_dir.join("evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("live-bridge.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;
        println!(
            "Live BridgeService evidence: {}",
            evidence_dir.join("live-bridge.json").display()
        );
        service.shutdown().await;
        event_task.abort();
        let _ = event_task.await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "creates a synthetic App Server turn and recovers its completion after BridgeService recreation"]
    async fn live_bridge_restarts_and_recovers_completed_turn_once() -> Result<()> {
        let config = AppConfig::load()?;
        let project_root = PathBuf::from(&config.default_project_root);
        let run_id = Uuid::new_v4().to_string();
        let temporary_project = project_root
            .join(".discodex/tmp")
            .join(format!("restart-project-{run_id}"));
        tokio::fs::create_dir_all(&temporary_project).await?;
        let mut resolved = config.resolved()?;
        resolved.project_root = temporary_project.clone();
        crate::config::create_operational_directories(&resolved.data_dir)?;
        let channel_id = config
            .discord
            .allowed_channel_ids
            .first()
            .context("a configured test channel is required")?
            .parse::<u64>()?;
        let conversation = Conversation {
            key: format!("guild/{channel_id}"),
            channel_id,
            author_id: 0,
            kind: "guild".into(),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let mock_discord = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let request = read_http_request(&mut stream).await?;
            let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            stream.write_all(response.as_bytes()).await?;
            Ok::<_, anyhow::Error>(request)
        });
        let mock_http = Arc::new(
            serenity::http::HttpBuilder::new("synthetic-mock-token")
                .proxy(format!("http://{address}"))
                .ratelimiter_disabled(true)
                .build(),
        );

        let (daemon, client, mut events) = crate::app_server::connect(&config, &resolved).await?;
        let event_task = tokio::spawn(async move { while events.recv().await.is_some() {} });
        let first_store = BridgeStore::open(
            &resolved.data_dir.join("state.sqlite"),
            &resolved.project_root,
            "",
        )
        .await?;
        let first_service = Arc::new(BridgeService::new(
            config.clone(),
            resolved.clone(),
            first_store,
            mock_http.clone(),
        )?);
        first_service.accept_connection(&daemon, &client).await?;
        first_service
            .set_connection(
                Some(client.clone()),
                Some(daemon.server_version.clone()),
                "connected",
            )
            .await;

        let marker = format!("DISCODEX-RESTART-{}", Uuid::new_v4().simple());
        first_service
            .submit(SubmitInput {
                event_key: format!("restart-test:{run_id}"),
                conversation: conversation.clone(),
                body: format!(
                    "Reply with exactly this synthetic marker and no other text: {marker}"
                ),
                attachments: Vec::new(),
                explicit_thread_id: None,
                new_session_title: Some(format!("discodex-restart-test-{run_id}")),
                input_kind: "live-restart-test".into(),
                expected_project_version: None,
            })
            .await?;
        let first_status = first_service
            .store
            .latest_status(conversation.key.clone(), channel_id.to_string())
            .await?;
        let first_request = first_status
            .latest_request
            .context("first BridgeService did not persist the synthetic request")?;
        let thread_id = first_request
            .thread_id
            .clone()
            .context("first BridgeService did not bind its synthetic thread")?;
        let turn_id = first_request
            .turn_id
            .clone()
            .context("first BridgeService did not bind its synthetic turn")?;
        let _terminal = wait_for_terminal(&client, &thread_id, &turn_id, 120).await?;

        first_service.shutdown().await;
        event_task.abort();
        let _ = event_task.await;
        drop(first_service);
        drop(client);

        let (reconnected_daemon, reconnected_client, _events) =
            crate::app_server::connect(&config, &resolved).await?;
        if reconnected_daemon.server_version != daemon.server_version {
            bail!("BridgeService recovery reconnected to a different daemon version");
        }
        let restarted_store = BridgeStore::open(
            &resolved.data_dir.join("state.sqlite"),
            &resolved.project_root,
            "",
        )
        .await?;
        let restarted_service = BridgeService::new(
            config.clone(),
            resolved.clone(),
            restarted_store.clone(),
            mock_http,
        )?;
        restarted_service
            .accept_connection(&reconnected_daemon, &reconnected_client)
            .await?;
        restarted_service
            .recover_requests(&reconnected_client)
            .await;

        let mock_request = timeout(Duration::from_secs(10), mock_discord)
            .await
            .context("mock Discord endpoint did not receive the recovered result")???;
        let request_line = mock_request.lines().next().unwrap_or_default();
        if !request_line.starts_with(&format!("POST /api/v10/channels/{channel_id}/messages ")) {
            bail!("recovered result used an unexpected Discord route: {request_line}");
        }
        let body = mock_request
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .context("mock Discord request had no JSON body")?;
        let payload: Value = serde_json::from_str(body)?;
        if !payload
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains(&marker))
        {
            bail!("recovered Discord payload did not contain the synthetic result marker");
        }
        if payload.get("allowed_mentions") != Some(&json!({"parse":[],"users":[],"roles":[]})) {
            bail!("recovered Discord payload did not disable mention parsing");
        }

        let group_id = format!("{thread_id}:{turn_id}");
        let group_state = restarted_store.outbox_group_state(group_id.clone()).await?;
        if group_state != "uncertain" {
            bail!("mock Discord 500 should leave delivery uncertain, got `{group_state}`");
        }
        restarted_service.flush_outbox().await;
        if !restarted_store.pending_outbox().await?.is_empty() {
            bail!("an uncertain Discord result was incorrectly queued for retry");
        }
        let recovered_status = restarted_store
            .latest_status(conversation.key.clone(), channel_id.to_string())
            .await?
            .latest_request
            .context("restarted BridgeService lost its request record")?;
        if recovered_status.status != "uncertain" {
            bail!("restarted request did not report the uncertain Discord result");
        }

        let evidence = json!({
            "runId":run_id,
            "serverVersion":daemon.server_version,
            "projectRoot":resolved.project_root,
            "threadId":thread_id,
            "turnId":turn_id,
            "clientUserMessageId":first_request.client_user_message_id,
            "requestRecoveredAfterBridgeRecreation":true,
            "resultMarkerRecovered":true,
            "destinationChannel":channel_id,
            "discordEndpoint":"local mock",
            "discordMockStatus":500,
            "deliveryState":group_state,
            "uncertainDeliveryWasNotRetried":true,
            "syntheticProjectRetainedUnderOperationalTmp":true,
            "realDiscordMessageSent":false
        });
        let evidence_dir = project_root.join(".discodex/evidence").join(&run_id);
        tokio::fs::create_dir_all(&evidence_dir).await?;
        tokio::fs::write(
            evidence_dir.join("bridge-restart-recovery.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )
        .await?;
        println!(
            "Bridge restart recovery evidence: {}",
            evidence_dir.join("bridge-restart-recovery.json").display()
        );

        restarted_service.shutdown().await;
        drop(restarted_service);
        drop(reconnected_client);
        Ok(())
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Result<String> {
        let mut request = Vec::new();
        let header_end = loop {
            let mut buffer = [0u8; 1024];
            let count = stream.read(&mut buffer).await?;
            if count == 0 {
                bail!("mock Discord request ended before its headers");
            }
            request.extend_from_slice(&buffer[..count]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let mut buffer = [0u8; 1024];
            let count = stream.read(&mut buffer).await?;
            if count == 0 {
                bail!("mock Discord request ended before its body");
            }
            request.extend_from_slice(&buffer[..count]);
        }
        Ok(String::from_utf8_lossy(&request).into_owned())
    }

    async fn wait_for_terminal(
        client: &AppServerClient,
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
                && let Some(status) = turn_status(turn)
                && matches!(
                    status.as_str(),
                    "completed" | "complete" | "failed" | "interrupted" | "cancelled"
                )
            {
                if status != "completed" && status != "complete" {
                    bail!("BridgeService synthetic turn ended in `{status}`");
                }
                return Ok(turn.clone());
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for BridgeService synthetic turn completion");
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    async fn list_turn_items(
        client: &AppServerClient,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<Value>> {
        let mut params =
            json!({"threadId":thread_id,"turnId":turn_id,"limit":100,"sortDirection":"asc"});
        let page = client.call("thread/items/list", params.take()).await?;
        let entries = page
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("thread/items/list response has no data array"))?;
        Ok(entries
            .iter()
            .map(|entry| entry.get("item").cloned().unwrap_or_else(|| entry.clone()))
            .collect())
    }
}

#[cfg(test)]
mod markdown_attachment_tests {
    use super::{mentioned_markdown_files, thread_markdown_attachments};
    use std::path::Path;
    use uuid::Uuid;

    #[test]
    fn resolves_existing_markdown_mentions_and_deduplicates_them() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("discodex-markdown-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("docs"))?;
        std::fs::create_dir_all(root.join("folder with spaces"))?;
        std::fs::write(root.join("README.md"), "root document")?;
        std::fs::write(root.join("docs/REQUIREMENT.md"), "nested document")?;
        std::fs::write(
            root.join("folder with spaces/review notes.md"),
            "spaced path",
        )?;
        std::fs::write(root.join("notes.MD"), "absolute document")?;

        let absolute = std::fs::canonicalize(root.join("notes.MD"))?;
        let answer = format!(
            "See `README.md`, `folder with spaces/review notes.md`, [requirements](docs/REQUIREMENT.md), README.md, {}, missing.md and image.png.",
            absolute.display()
        );
        let mut files = mentioned_markdown_files(&answer, Path::new(&root));
        files.sort();
        let mut expected = vec![
            std::fs::canonicalize(root.join("README.md"))?,
            std::fs::canonicalize(root.join("folder with spaces/review notes.md"))?,
            std::fs::canonicalize(root.join("docs/REQUIREMENT.md"))?,
            absolute,
        ];
        expected.sort();
        assert_eq!(files, expected);
        assert!(thread_markdown_attachments("dm", true, &answer, Path::new(&root)).is_empty());
        assert!(thread_markdown_attachments("guild", false, &answer, Path::new(&root)).is_empty());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
