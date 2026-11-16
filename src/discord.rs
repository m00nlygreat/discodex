use anyhow::{Context as AnyhowContext, Result, anyhow, bail};
use serde_json::Value;
use serenity::builder::{
    CreateAllowedMentions, CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, EditInteractionResponse,
};
use serenity::client::{Client, Context, EventHandler};
use serenity::model::application::{
    Command, CommandDataOptionValue, CommandOptionType, Interaction,
};
use serenity::model::channel::{Channel, Message};
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::{ChannelId, GuildId};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

use crate::app_tools::AppToolsClient;
use crate::config::AppConfig;
use crate::history;
use crate::store::{BridgeStore, RecoverySessionOwnership};

const MAX_DISCORD_MESSAGE_CHARS: usize = 1_850;
const SESSION_TITLE_DISPLAY_CHARS: usize = 40;
const SESSION_STATUS_DISPLAY_CHARS: usize = 12;
const TURN_OBSERVATION_WARNING_AFTER: Duration = Duration::from_secs(3 * 60 * 60);
const TURN_POLL_INTERVAL: Duration = Duration::from_secs(2);
const LONG_TURN_POLL_INTERVAL: Duration = Duration::from_secs(30);
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(10);
const BACKGROUND_RETRY_INTERVAL: Duration = Duration::from_secs(15);
const PROGRESS_THROTTLE: Duration = Duration::from_secs(15);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(8);

#[serenity::async_trait]
trait SafeChannelMessage {
    async fn safe_say<T>(&self, http: &serenity::http::Http, content: T) -> Result<()>
    where
        T: Into<String> + Send;
}

#[serenity::async_trait]
impl SafeChannelMessage for ChannelId {
    async fn safe_say<T>(&self, http: &serenity::http::Http, content: T) -> Result<()>
    where
        T: Into<String> + Send,
    {
        let content = content.into();
        self.send_message(
            http,
            CreateMessage::new()
                .content(limit_discord_message(&content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not send a Discord channel text response")
    }
}

pub async fn run(config: AppConfig, config_path: &Path) -> Result<()> {
    config.validate_app_context()?;
    if config.discord.token.trim().is_empty() {
        bail!("discord.token is empty; fill in the bot token in discodex.toml");
    }
    if config.discord.allowed_channel_ids.is_empty()
        && config.discord.allowed_dm_user_ids.is_empty()
    {
        bail!("configure at least one allowed channel ID or DM user ID before running");
    }

    let allowed_channels = parse_id_set(&config.discord.allowed_channel_ids, "channel")?;
    let allowed_dm_users = parse_id_set(&config.discord.allowed_dm_user_ids, "DM user")?;
    let paths = config.resolved(config_path)?;
    if !paths.project_root.is_dir() {
        bail!(
            "configured project root does not exist: {}",
            paths.project_root.display()
        );
    }
    #[cfg(windows)]
    let _process_lock = crate::process_lock::acquire(&paths.project_root)?;

    let app_tools = AppToolsClient::new(&config, config_path);
    app_tools
        .validate_catalog()
        .await
        .context("installed ChatGPT Desktop App Tools are incompatible with this bridge")?;

    let store = BridgeStore::open(&paths.data_dir.join("state.sqlite"))?;
    let attachment_cache = paths.data_dir.join("attachments");
    let expired = store.expired_attachment_paths(30).await?;
    let cleaned = crate::files::cleanup_expired_cached_paths(&attachment_cache, &expired).await?;
    let metadata_rows = store.forget_attachment_metadata(cleaned).await?;
    if metadata_rows > 0 {
        info!("removed {metadata_rows} expired Discord attachment cache reference(s)");
    }
    let referenced = store.cached_attachment_paths().await?;
    let orphaned =
        crate::files::cleanup_unreferenced_cached_paths(&attachment_cache, &referenced).await?;
    if orphaned > 0 {
        info!("removed {orphaned} unreferenced Discord attachment cache file(s)");
    }
    let file_client = crate::files::build_http_client()?;
    let handler = Handler {
        config: config.clone(),
        project_root: paths.project_root.clone(),
        attachment_cache,
        history_path: paths.codex_home.join("thread_history_1.sqlite"),
        app_tools,
        file_client,
        attachment_cache_lock: Arc::new(tokio::sync::Mutex::new(())),
        outbox_dispatch_lock: Arc::new(tokio::sync::Mutex::new(())),
        active_observations: Arc::new(Mutex::new(HashSet::new())),
        ambiguous_requests: Arc::new(Mutex::new(HashSet::new())),
        background_retry_started: Arc::new(AtomicBool::new(false)),
        tasks: Arc::new(TaskTracker::new()),
        store,
        allowed_channels,
        allowed_dm_users,
    };

    let projects = handler
        .app_tools
        .list_projects()
        .await
        .context("could not read the ChatGPT Desktop project list before Gateway startup")?;
    if find_project_id(&projects, &handler.project_root).is_none() {
        warn!(
            "configured project root is not registered in ChatGPT Desktop; /new will ask for registration"
        );
    }
    let threads = handler
        .app_tools
        .list_recent_threads(1)
        .await
        .context("could not read App Tools sessions before Gateway startup")?;
    if !threads.get("threads").is_some_and(Value::is_array) {
        bail!("App Tools list_threads returned an incompatible response");
    }
    let recovered = handler.store.recover_outbox().await?;
    if recovered > 0 {
        warn!("marked {recovered} interrupted Discord outbox group(s) as uncertain");
    }
    let (failed_file_requests, uncertain_file_uploads) =
        handler.store.recover_requested_file_deliveries().await?;
    if failed_file_requests > 0 || uncertain_file_uploads > 0 {
        warn!(
            "recovered explicit /file requests: {failed_file_requests} failed before upload, {uncertain_file_uploads} uncertain during upload; none will be retried"
        );
    }
    let interrupted = handler.store.recover_interrupted_request_staging().await?;
    if interrupted.failed_before_app_send > 0 {
        warn!(
            "marked {} interrupted requests as failed before App Tools send; they will not be replayed",
            interrupted.failed_before_app_send
        );
    }
    if interrupted.uncertain_session_creations > 0 {
        warn!(
            "marked {} interrupted session creations uncertain; they will not be repeated",
            interrupted.uncertain_session_creations
        );
    }
    handler.store.reconcile_session_owners().await?;

    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;
    let task_tracker = Arc::clone(&handler.tasks);
    let mut client = Client::builder(config.discord.token, intents)
        .event_handler(handler)
        .await
        .context("could not initialize the Discord Gateway client")?;
    let shard_manager = Arc::clone(&client.shard_manager);
    info!("starting Discord Gateway and App Tools bridge");
    tokio::select! {
        result = client.start() => {
            task_tracker.stop_accepting();
            if !task_tracker.wait_for_drain(SHUTDOWN_DRAIN_TIMEOUT).await {
                warn!("Discord bridge stopped with {} task(s) still active; persisted App Tools requests can resume after restart", task_tracker.active_tasks());
            }
            result.context("Discord Gateway stopped")
        },
        signal = tokio::signal::ctrl_c() => {
            signal.context("could not listen for the shutdown signal")?;
            info!("shutdown requested; closing Discord Gateway while accepted Codex work may continue in ChatGPT Desktop");
            task_tracker.stop_accepting();
            shard_manager.shutdown_all().await;
            if !task_tracker.wait_for_drain(SHUTDOWN_DRAIN_TIMEOUT).await {
                warn!("shutdown drain timed out with {} task(s) still active; persisted App Tools requests can resume after restart", task_tracker.active_tasks());
            }
            Ok(())
        }
    }
}

fn parse_id_set(ids: &[String], kind: &str) -> Result<HashSet<u64>> {
    ids.iter()
        .map(|value| {
            value
                .parse::<u64>()
                .with_context(|| format!("configured Discord {kind} ID is not an unsigned integer"))
        })
        .collect()
}

fn allowed_by_config(
    is_guild: bool,
    channel_id: u64,
    user_id: u64,
    allowed_channels: &HashSet<u64>,
    allowed_dm_users: &HashSet<u64>,
) -> bool {
    if is_guild {
        allowed_channels.contains(&channel_id)
    } else {
        allowed_dm_users.contains(&user_id)
    }
}

fn outbox_channel_is_allowed(
    channel: &Channel,
    allowed_channels: &HashSet<u64>,
    allowed_dm_users: &HashSet<u64>,
) -> bool {
    match channel {
        Channel::Guild(channel) => outbox_destination_is_allowed(
            true,
            channel.id.get(),
            None,
            allowed_channels,
            allowed_dm_users,
        ),
        Channel::Private(channel) => outbox_destination_is_allowed(
            false,
            channel.id.get(),
            Some(channel.recipient.id.get()),
            allowed_channels,
            allowed_dm_users,
        ),
        _ => false,
    }
}

fn outbox_destination_is_allowed(
    is_guild: bool,
    channel_id: u64,
    dm_recipient_id: Option<u64>,
    allowed_channels: &HashSet<u64>,
    allowed_dm_users: &HashSet<u64>,
) -> bool {
    if is_guild {
        allowed_channels.contains(&channel_id)
    } else {
        dm_recipient_id.is_some_and(|recipient_id| allowed_dm_users.contains(&recipient_id))
    }
}

fn is_human_message(author_is_bot: bool, has_webhook_id: bool) -> bool {
    !author_is_bot && !has_webhook_id
}

#[derive(Clone)]
struct Handler {
    config: AppConfig,
    project_root: PathBuf,
    attachment_cache: PathBuf,
    history_path: PathBuf,
    app_tools: AppToolsClient,
    file_client: reqwest::Client,
    attachment_cache_lock: Arc<tokio::sync::Mutex<()>>,
    outbox_dispatch_lock: Arc<tokio::sync::Mutex<()>>,
    active_observations: Arc<Mutex<HashSet<u64>>>,
    ambiguous_requests: Arc<Mutex<HashSet<u64>>>,
    background_retry_started: Arc<AtomicBool>,
    tasks: Arc<TaskTracker>,
    store: BridgeStore,
    allowed_channels: HashSet<u64>,
    allowed_dm_users: HashSet<u64>,
}

struct TaskTracker {
    accepting: AtomicBool,
    active: AtomicUsize,
}

struct TrackedTaskGuard {
    tracker: Arc<TaskTracker>,
}

struct ActiveObservationGuard {
    active: Arc<Mutex<HashSet<u64>>>,
    request_id: u64,
}

struct BackgroundRetryGuard(Arc<AtomicBool>);

impl TaskTracker {
    fn new() -> Self {
        Self {
            accepting: AtomicBool::new(true),
            active: AtomicUsize::new(0),
        }
    }

    fn enter(self: &Arc<Self>) -> Option<TrackedTaskGuard> {
        if !self.accepting.load(Ordering::Acquire) {
            return None;
        }
        self.active.fetch_add(1, Ordering::AcqRel);
        if !self.accepting.load(Ordering::Acquire) {
            self.finish_task();
            return None;
        }
        Some(TrackedTaskGuard {
            tracker: Arc::clone(self),
        })
    }

    fn spawn<F>(self: &Arc<Self>, future: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Some(guard) = self.enter() else {
            return false;
        };
        tokio::spawn(async move {
            let _guard = guard;
            future.await;
        });
        true
    }

    fn stop_accepting(&self) {
        self.accepting.store(false, Ordering::Release);
    }

    fn active_tasks(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    async fn wait_for_drain(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.active_tasks() > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(50)).await;
        }
        true
    }

    fn finish_task(&self) {
        let previous = self.active.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "tracked task counter underflowed");
    }
}

impl Drop for TrackedTaskGuard {
    fn drop(&mut self) {
        self.tracker.finish_task();
    }
}

impl Drop for ActiveObservationGuard {
    fn drop(&mut self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(&self.request_id);
    }
}

impl Drop for BackgroundRetryGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
struct SessionSummary {
    id: String,
    title: String,
    status: String,
    host_id: Option<String>,
}

struct IncomingRequest {
    request_id: u64,
    channel_id: u64,
    author_id: u64,
    is_guild: bool,
    prompt: String,
    target_override: Option<String>,
    attachments: Vec<crate::files::CachedAttachment>,
    pre_recorded: bool,
}

struct ObservationTarget {
    request_id: u64,
    thread_id: String,
    prompt: String,
    baseline: i64,
    observed_turn_id: Option<String>,
    observed_input_item_id: Option<String>,
    host_id: Option<String>,
}

struct NewSessionRequest {
    request_id: u64,
    channel_id: u64,
    author_id: u64,
    is_guild: bool,
    prompt: String,
    title: String,
}

impl Handler {
    async fn is_allowed(
        &self,
        ctx: &Context,
        channel_id: u64,
        guild_message: bool,
        user_id: u64,
    ) -> bool {
        if !allowed_by_config(
            guild_message,
            channel_id,
            user_id,
            &self.allowed_channels,
            &self.allowed_dm_users,
        ) {
            return false;
        }
        guild_message
            || matches!(
                ChannelId::new(channel_id).to_channel(&ctx.http).await,
                Ok(Channel::Private(_))
            )
    }

    async fn project_sessions(&self) -> Result<Vec<SessionSummary>> {
        let (listing, caller_host_id) = self.app_tools.list_threads_with_host().await?;
        project_sessions_from_listing(
            &listing,
            &self.project_root,
            caller_host_id.as_deref(),
        )
    }

    async fn handle_command(
        &self,
        ctx: &Context,
        command: serenity::model::application::CommandInteraction,
    ) {
        let channel_id = command.channel_id.get();
        let user_id = command.user.id.get();
        let is_guild = command.guild_id.is_some();
        if defer_ephemeral(ctx, &command).await.is_err() {
            return;
        }
        if !self.is_allowed(ctx, channel_id, is_guild, user_id).await {
            let _ = edit_deferred(
                ctx,
                &command,
                "이 대화는 discodex 허용 목록에 없거나 1:1 DM이 아닙니다.",
            )
            .await;
            return;
        }
        let result = match command.data.name.as_str() {
            "sessions" => {
                match string_option(&command, "page")
                    .unwrap_or("1")
                    .parse::<usize>()
                {
                    Ok(page) if page > 0 => self.sessions_text(page).await,
                    _ => Err(anyhow!("/sessions page must be a positive page number")),
                }
            }
            "use" => self.select_session(&command).await,
            "status" => self.status_text(channel_id).await,
            "file" => match string_option(&command, "path") {
                Some(path) => {
                    self.send_requested_file(&ctx.http, command.id.get(), channel_id, user_id, path)
                        .await
                }
                None => Err(anyhow!("/file requires a local file path")),
            },
            "new" => {
                let Some(prompt) = string_option(&command, "prompt") else {
                    let _ =
                        edit_deferred(ctx, &command, "/new에는 새 세션의 첫 메시지가 필요합니다.")
                            .await;
                    return;
                };
                if prompt.trim().is_empty() {
                    let _ =
                        edit_deferred(ctx, &command, "/new prompt는 비워 둘 수 없습니다.").await;
                    return;
                }
                let request_id = command.id.get();
                let author_id = command.user.id.get();
                let prompt = prompt.to_owned();
                let title = string_option(&command, "title")
                    .unwrap_or_default()
                    .to_owned();
                let _ = edit_deferred(
                    ctx,
                    &command,
                    "프로젝트 세션을 만들고 첫 메시지를 전달합니다.",
                )
                .await;
                let handler = self.clone();
                let context = ctx.clone();
                let task_tracker = Arc::clone(&handler.tasks);
                let started = task_tracker.spawn(async move {
                    handler
                        .create_project_session(
                            &context,
                            NewSessionRequest {
                                request_id,
                                channel_id,
                                author_id,
                                is_guild,
                                prompt,
                                title,
                            },
                        )
                        .await;
                });
                if !started {
                    let _ = edit_deferred(
                        ctx,
                        &command,
                        "브릿지가 종료 중입니다. 다시 시작한 뒤 요청을 보내 주세요.",
                    )
                    .await;
                }
                return;
            }
            "send" => {
                if let (Some(session_id), Some(prompt)) = (
                    string_option(&command, "session_id"),
                    string_option(&command, "prompt"),
                ) {
                    if session_id.trim().is_empty() || prompt.trim().is_empty() {
                        Err(anyhow!("/send session_id and prompt must not be empty"))
                    } else {
                        let session_id = session_id.to_owned();
                        let prompt = prompt.to_owned();
                        let attachments = match attachment_option(&command, "attachment") {
                            Ok(Some(attachment)) => vec![attachment],
                            Ok(None) => Vec::new(),
                            Err(error) => {
                                warn!("could not resolve /send attachment: {error:#}");
                                let _ = edit_deferred(
                                    ctx,
                                    &command,
                                    "Discord 첨부 정보를 읽지 못해 요청을 보내지 않았습니다. 다시 시도해 주세요.",
                                )
                                .await;
                                return;
                            }
                        };
                        let request_id = command.id.get();
                        let _ = edit_deferred(
                            ctx,
                            &command,
                            "요청을 전달하고 있습니다. 최종 답변은 이 대화에 도착합니다.",
                        )
                        .await;
                        let handler = self.clone();
                        let context = ctx.clone();
                        let task_tracker = Arc::clone(&handler.tasks);
                        let started = task_tracker.spawn(async move {
                            match handler
                                .store
                                .record_received(
                                    request_id,
                                    crate::store::RequestOrigin {
                                        channel_id,
                                        author_id: user_id,
                                        is_guild,
                                    },
                                    prompt.clone(),
                                    Some(session_id.clone()),
                                    "receiving_attachments",
                                )
                                .await
                            {
                                Ok(true) => {}
                                Ok(false) => return,
                                Err(error) => {
                                    error!(
                                        "could not record /send before attachment handling: {error:#}"
                                    );
                                    let _ = ChannelId::new(channel_id)
                                        .safe_say(&context.http, "요청을 로컬 상태 DB에 저장하지 못해 전달하지 않았습니다.")
                                        .await;
                                    return;
                                }
                            }
                            let cached = if attachments.is_empty() {
                                Ok(Vec::new())
                            } else {
                                let _cache_guard = handler.attachment_cache_lock.lock().await;
                                crate::files::cache_attachments(
                                    &handler.file_client,
                                    &handler.attachment_cache,
                                    request_id,
                                    &attachments,
                                )
                                .await
                            };
                            let cached = match cached {
                                Ok(cached) => cached,
                                Err(error) => {
                                    crate::files::warn_cache_failure(&error);
                                    if let Err(status_error) = handler
                                        .store
                                        .set_request_status(
                                            request_id,
                                            "attachment_failed",
                                            Some(session_id.clone()),
                                        )
                                        .await
                                    {
                                        error!("could not persist /send attachment failure: {status_error:#}");
                                    }
                                    let _ = ChannelId::new(channel_id)
                                        .safe_say(
                                            &context.http,
                                            "첨부를 안전하게 저장하지 못해 요청을 보내지 않았습니다. 파일 크기와 Discord 첨부를 확인해 주세요.",
                                        )
                                        .await;
                                    return;
                                }
                            };
                            handler
                                .submit_prompt(
                                    &context,
                                    IncomingRequest {
                                        request_id,
                                        channel_id,
                                        author_id: user_id,
                                        is_guild,
                                        prompt,
                                        target_override: Some(session_id),
                                        attachments: cached,
                                        pre_recorded: true,
                                    },
                                )
                                .await;
                        });
                        if !started {
                            let _ = edit_deferred(
                                ctx,
                                &command,
                                "브릿지가 종료 중입니다. 다시 시작한 뒤 요청을 보내 주세요.",
                            )
                            .await;
                        }
                        return;
                    }
                } else {
                    Err(anyhow!("/send requires session_id and prompt"))
                }
            }
            _ => Err(anyhow!("unknown discodex command")),
        };

        let content =
            result.unwrap_or_else(|error| format!("요청을 처리하지 못했습니다: {error:#}"));
        if let Err(error) = edit_deferred(ctx, &command, &content).await {
            warn!("could not edit a Discord interaction response: {error}");
        }
    }

    async fn send_requested_file(
        &self,
        http: &serenity::http::Http,
        interaction_id: u64,
        channel_id: u64,
        author_id: u64,
        requested_path: &str,
    ) -> Result<String> {
        let path = crate::files::requested_file_path(&self.project_root, requested_path);
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        let recorded = self
            .store
            .record_requested_file(
                interaction_id,
                channel_id,
                author_id,
                path.display().to_string(),
                filename.clone(),
            )
            .await?;
        if !recorded {
            return Ok("이미 처리한 `/file` 요청입니다. 중복 첨부는 보내지 않았습니다.".to_owned());
        }

        let attachment = match crate::files::prepare_local_file(&path).await {
            Ok(attachment) => attachment,
            Err(error) => {
                if let Err(persist_error) = self
                    .store
                    .mark_requested_file_failed(interaction_id, format!("{error:#}"))
                    .await
                {
                    warn!("could not persist a local /file preparation failure: {persist_error:#}");
                }
                return Err(error);
            }
        };
        if !self.store.claim_requested_file(interaction_id).await? {
            return Ok(
                "이 `/file` 요청은 이미 처리됐습니다. 중복 첨부는 보내지 않았습니다.".to_owned(),
            );
        }

        match crate::files::send_prepared_file(http, ChannelId::new(channel_id), attachment).await {
            Ok(message_id) => {
                if let Err(error) = self
                    .store
                    .mark_requested_file_delivered(interaction_id, message_id.to_string())
                    .await
                {
                    error!(
                        "Discord accepted /file upload but local confirmation failed: {error:#}"
                    );
                    Ok(format!(
                        "`{filename}` 파일은 이 대화에 첨부됐지만 상태 저장에 실패했습니다. `/status`에서 확인해 주세요."
                    ))
                } else {
                    Ok(format!("`{filename}` 파일을 이 대화에 첨부했습니다."))
                }
            }
            Err(error) => {
                let uncertain = outbox_error_is_uncertain(&error);
                let reason = if uncertain {
                    format!("Discord file upload outcome is uncertain: {error:#}")
                } else {
                    format!("Discord rejected the requested file upload: {error:#}")
                };
                let persistence = if uncertain {
                    self.store
                        .mark_requested_file_uncertain(interaction_id, reason)
                        .await
                } else {
                    self.store
                        .mark_requested_file_failed(interaction_id, reason)
                        .await
                };
                if let Err(persist_error) = persistence {
                    error!("could not persist /file upload failure: {persist_error:#}");
                }
                Err(error)
            }
        }
    }

    async fn sessions_text(&self, page: usize) -> Result<String> {
        let sessions = self.project_sessions().await?;
        if sessions.is_empty() {
            return Ok(format!(
                "설정한 프로젝트 경로와 일치하는 세션이 없습니다. ChatGPT Desktop에 `{}` 프로젝트를 등록한 뒤 다시 확인해 주세요.",
                self.project_root.display()
            ));
        }
        Ok(sessions_page_text(&sessions, page))
    }

    async fn select_session(
        &self,
        command: &serenity::model::application::CommandInteraction,
    ) -> Result<String> {
        let requested = string_option(command, "session_id")
            .ok_or_else(|| anyhow!("/use requires a session_id"))?;
        let sessions = self.project_sessions().await?;
        let session = sessions
            .iter()
            .find(|session| session.id == requested)
            .ok_or_else(|| {
                anyhow!("세션 ID가 현재 프로젝트 경로와 일치하는 앱 세션 목록에 없습니다")
            })?;
        self.store
            .set_selected_session(command.channel_id.get(), session.id.clone())
            .await?;
        Ok(format!(
            "이 대화의 기본 세션을 `{}` ({})로 저장했습니다.",
            session.title, session.id
        ))
    }

    async fn status_text(&self, channel_id: u64) -> Result<String> {
        let session = self.store.selected_session(channel_id).await?;
        let latest_request = self.store.latest_request(channel_id).await?;
        let delivery = self.store.latest_delivery_items(channel_id).await?;
        let requested_file = self
            .store
            .latest_requested_file_delivery(channel_id)
            .await?;
        let status_thread_id = latest_request
            .as_ref()
            .and_then(|request| request.thread_id.as_deref())
            .or(session.as_deref());
        let app_state = if let Some(thread_id) = status_thread_id {
            let status = self
                .app_tools
                .read_thread_status_from_caller(thread_id)
                .await;
            match status {
                Ok(Some(status)) => describe_thread_status(&status),
                Ok(None) | Err(_) => {
                    let database = self.history_path.clone();
                    let thread_id = thread_id.to_owned();
                    match tokio::task::spawn_blocking(move || {
                        history::latest_turn_status(&database, &thread_id)
                    })
                    .await
                    {
                        Ok(Ok(Some(status))) => format!("앱 미확인 · 이력 {status}"),
                        _ => "앱 상태 확인 실패".to_owned(),
                    }
                }
            }
        } else {
            "세션 미선택".to_owned()
        };
        Ok(format!(
            "Discord: 연결됨\n선택 세션: {}\n상태 확인 세션: {}\n앱 세션 상태: {}\n최근 요청: {}\n최근 결과 전달: {}\n최근 /file: {}",
            session
                .as_deref()
                .unwrap_or("없음 — 먼저 /sessions와 /use를 실행하세요"),
            status_thread_id.unwrap_or("없음"),
            app_state,
            latest_request
                .as_ref()
                .map(|request| describe_request_status(&request.status))
                .unwrap_or("없음"),
            describe_delivery_items(&delivery),
            requested_file
                .as_ref()
                .map(|item| describe_delivery_items(std::slice::from_ref(item)))
                .unwrap_or_else(|| "없음".to_owned())
        ))
    }

    async fn create_project_session(&self, ctx: &Context, request: NewSessionRequest) {
        let NewSessionRequest {
            request_id,
            channel_id,
            author_id,
            is_guild,
            prompt,
            title,
        } = request;
        let channel = ChannelId::new(channel_id);
        match self
            .store
            .record_received(
                request_id,
                crate::store::RequestOrigin {
                    channel_id,
                    author_id,
                    is_guild,
                },
                prompt.clone(),
                None,
                "received",
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                error!("could not persist a new-session request: {error:#}");
                let _ = channel
                    .safe_say(&ctx.http, "새 세션 요청을 로컬 DB에 저장하지 못했습니다.")
                    .await;
                return;
            }
        }

        let projects = match self.app_tools.list_projects().await {
            Ok(projects) => projects,
            Err(error) => {
                error!("could not read ChatGPT Desktop projects: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "failed", None)
                    .await
                {
                    error!("could not persist failed project-list lookup status: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "앱의 프로젝트 목록을 읽지 못해 세션을 만들지 않았습니다.",
                    )
                    .await;
                return;
            }
        };
        let Some(project_id) = find_project_id(&projects, &self.project_root) else {
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "project_unregistered", None)
                .await
            {
                error!("could not persist unregistered-project status: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    format!(
                        "ChatGPT Desktop에 `{}` 프로젝트가 등록되지 않아 세션을 만들지 않았습니다. 해당 폴더를 프로젝트로 등록한 뒤 다시 시도해 주세요.",
                        self.project_root.display()
                    ),
                )
                .await;
            return;
        };

        let mut arguments = serde_json::json!({
            "target": {
                "type": "project",
                "projectId": project_id,
                "environment": { "type": "local" }
            },
            "prompt": prompt,
        });
        if !title.trim().is_empty() {
            arguments["title"] = Value::String(title.clone());
        }
        if let Err(error) = self
            .store
            .set_request_status(request_id, "preparing_create", None)
            .await
        {
            error!("could not persist session creation before App Tools call: {error:#}");
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "failed", None)
                .await
            {
                error!("could not persist the failed session creation preparation: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "세션 생성 준비 상태를 저장하지 못해 앱에 요청하지 않았습니다.",
                )
                .await;
            return;
        }
        let store = self.store.clone();
        let created = match self
            .app_tools
            .create_thread(arguments, move |trace| async move {
                store
                    .set_app_tools_call_trace(
                        request_id,
                        trace.call_id,
                        trace.caller_turn_id,
                        "preparing_create",
                        "creating",
                    )
                    .await
            })
            .await
        {
            Ok(created) => created,
            Err(error) if crate::app_tools::is_before_send_failure(&error) => {
                error!("App Tools session creation was not sent: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "failed", None)
                    .await
                {
                    error!("could not persist unsent session-creation status: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "App Tools 호출을 시작하지 못해 새 세션 생성을 요청하지 않았습니다.",
                    )
                    .await;
                return;
            }
            Err(error) => {
                // The new thread may exist despite the failed response; never repeat create_thread.
                error!("create_thread outcome is uncertain: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "uncertain", None)
                    .await
                {
                    error!("could not persist uncertain session-creation status: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "세션 생성 결과가 불확실합니다. 중복 생성을 막기 위해 자동 재시도하지 않았습니다. `/sessions`에서 생성 여부를 확인해 주세요.",
                    )
                    .await;
                return;
            }
        };
        let Some(thread_id) = find_created_thread_id(&created).map(ToOwned::to_owned) else {
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "uncertain", None)
                .await
            {
                error!("could not persist missing-thread-ID status: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "앱은 세션 생성에 응답했지만 새 세션 ID를 확인하지 못했습니다. `/sessions`에서 생성 여부를 확인해 주세요.",
                )
                .await;
            return;
        };
        let Some(observation_guard) = self.reserve_observation(request_id) else {
            error!("new-session request {request_id} already has an active observer");
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "uncertain", Some(thread_id.clone()))
                .await
            {
                error!("could not persist duplicate new-session observer state: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "새 세션 생성은 완료됐지만 같은 요청의 응답 관찰이 이미 진행 중입니다. 중복 관찰은 시작하지 않았습니다.",
                )
                .await;
            return;
        };
        if let Err(error) = self
            .store
            .set_observation_state(
                request_id,
                thread_id.clone(),
                prompt.clone(),
                -1,
                "observing",
            )
            .await
        {
            error!("could not persist the new-session observation cursor: {error:#}");
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "uncertain", Some(thread_id.clone()))
                .await
            {
                error!("could not persist uncertain new-session observation state: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "세션은 생성됐지만 복구 정보를 저장하지 못했습니다. 중복 작업을 막기 위해 자동 재시도하지 않습니다. `/sessions`에서 확인해 주세요.",
                )
                .await;
            return;
        }

        // create_thread already received the project ID resolved from the exact configured root.
        // App Tools history can lag behind creation, so list visibility must not orphan an
        // accepted prompt or prevent selecting and observing the returned thread ID.
        let listed_session = match self.project_sessions().await {
            Ok(sessions) => sessions.into_iter().find(|session| session.id == thread_id),
            Err(_) => None,
        };
        let session = listed_session.unwrap_or_else(|| {
            info!("new project thread is not yet visible in the App Tools history listing");
            created_session_summary(
                thread_id.clone(),
                &title,
                &prompt,
                None,
            )
        });
        let selected_as_default = match self
            .store
            .set_selected_session(channel_id, session.id.clone())
            .await
        {
            Ok(()) => true,
            Err(error) => {
                error!("new session exists but could not be selected: {error:#}");
                false
            }
        };
        if let Err(error) = self
            .store
            .set_request_status(request_id, "observing", Some(session.id.clone()))
            .await
        {
            error!("could not persist new-session request status: {error:#}");
        }
        match self
            .store
            .acquire_session(session.id.clone(), channel_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "blocked_busy", Some(session.id))
                    .await
                {
                    error!("could not persist busy status for the new session: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "새 세션 작업의 소유권을 확보하지 못했습니다. `/status`로 확인해 주세요.",
                    )
                    .await;
                return;
            }
            Err(error) => {
                error!("could not claim the new session: {error:#}");
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "새 세션은 생성됐지만 소유권 상태를 저장하지 못해 응답 관찰을 시작하지 못했습니다. 요청은 저장돼 있어 브릿지 재시작 후 복구됩니다.",
                    )
                    .await;
                return;
            }
        }

        let notice = if selected_as_default {
            format!(
                "새 프로젝트 세션 `{}`을 만들고 이 대화의 기본값으로 선택했습니다.",
                session.title
            )
        } else {
            format!(
                "새 프로젝트 세션 `{}`을 만들었습니다. 기본 세션 저장은 실패했지만 이 요청의 답변은 이 대화로 전달합니다.",
                session.title
            )
        };
        let _ = send_safe_message(&ctx.http, channel, notice).await;
        self.observe_request_reserved(
            &ctx.http,
            channel,
            ObservationTarget {
                request_id,
                thread_id: session.id,
                prompt,
                baseline: -1,
                observed_turn_id: None,
                observed_input_item_id: None,
                host_id: session.host_id,
            },
            observation_guard,
        )
        .await;
    }

    async fn submit_prompt(&self, ctx: &Context, request: IncomingRequest) {
        let IncomingRequest {
            request_id,
            channel_id,
            author_id,
            is_guild,
            prompt,
            target_override,
            attachments,
            pre_recorded,
        } = request;
        let channel = ChannelId::new(channel_id);
        let record_result = if pre_recorded {
            self.store
                .set_request_status(request_id, "received", target_override.clone())
                .await
                .map(|_| true)
        } else {
            self.store
                .record_received(
                    request_id,
                    crate::store::RequestOrigin {
                        channel_id,
                        author_id,
                        is_guild,
                    },
                    prompt.clone(),
                    target_override.clone(),
                    "received",
                )
                .await
        };
        let inserted = match record_result {
            Ok(inserted) => inserted,
            Err(error) => {
                error!("could not persist an incoming Discord request: {error:#}");
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "요청을 로컬 상태 DB에 저장하지 못해 전달하지 않았습니다.",
                    )
                    .await;
                return;
            }
        };
        if !inserted {
            return;
        }
        if let Err(error) = self
            .store
            .record_attachments(request_id, attachments.clone())
            .await
        {
            error!("could not persist incoming attachment metadata: {error:#}");
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "failed", target_override)
                .await
            {
                error!("could not persist failed attachment metadata status: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "첨부 파일 정보를 저장하지 못해 요청을 전달하지 않았습니다.",
                )
                .await;
            return;
        }
        let selected = if let Some(thread_id) = target_override {
            thread_id
        } else {
            match self.store.selected_session(channel_id).await {
                Ok(Some(thread_id)) => thread_id,
                Ok(None) => {
                    if let Err(error) = self
                        .store
                        .set_request_status(request_id, "no_session", None)
                        .await
                    {
                        error!("could not persist a request without a selected session: {error:#}");
                    }
                    let _ = channel
                        .safe_say(
                            &ctx.http,
                            "먼저 `/sessions`에서 프로젝트 세션을 확인하고 `/use session_id`로 선택해 주세요.",
                        )
                        .await;
                    return;
                }
                Err(error) => {
                    error!("could not read the selected session: {error:#}");
                    if let Err(status_error) = self
                        .store
                        .set_request_status(request_id, "failed", None)
                        .await
                    {
                        error!("could not persist selected-session lookup failure: {status_error:#}");
                    }
                    let _ = channel
                        .safe_say(&ctx.http, "브릿지 상태 DB를 읽지 못했습니다.")
                        .await;
                    return;
                }
            }
        };

        let sessions = match self.project_sessions().await {
            Ok(sessions) => sessions,
            Err(error) => {
                error!("could not verify the selected project session: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "failed", Some(selected.clone()))
                    .await
                {
                    error!("could not persist project-session verification failure: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "앱 세션 목록을 확인하지 못해 요청을 보내지 않았습니다.",
                    )
                    .await;
                return;
            }
        };
        let Some(session) = sessions.iter().find(|session| session.id == selected) else {
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "session_missing", Some(selected))
                .await
            {
                error!("could not persist missing-session status: {status_error:#}");
            }
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "선택한 세션이 더 이상 설정한 프로젝트 경로에 없습니다. `/sessions`에서 다시 선택해 주세요.",
                )
                .await;
            return;
        };

        if let Err(error) = self
            .store
            .set_request_status(request_id, "received", Some(selected.clone()))
            .await
        {
            error!(
                "could not attach a verified project session to the incoming request: {error:#}"
            );
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "요청 상태를 저장하지 못해 Codex에 전달하지 않았습니다.",
                )
                .await;
            return;
        }
        let app_prompt = crate::files::compose_prompt(&prompt, &attachments);

        match self
            .store
            .acquire_session(selected.clone(), channel_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "blocked_busy", Some(selected))
                    .await
                {
                    error!("could not persist busy status for /send: {status_error:#}");
                }
                let _ = channel
                    .safe_say(&ctx.http, "이 세션은 다른 Discord 대화의 작업이 사용 중입니다. 다른 세션을 선택해 주세요.")
                    .await;
                return;
            }
            Err(error) => {
                error!("could not claim the target session: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "failed", Some(selected.clone()))
                    .await
                {
                    error!("could not persist the failed session claim: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "세션 소유권을 저장하지 못해 요청을 Codex에 전달하지 않았습니다. 다시 시도해 주세요.",
                    )
                    .await;
                return;
            }
        }

        let database = self.history_path.clone();
        let thread_for_cursor = selected.clone();
        let baseline = match tokio::task::spawn_blocking(move || {
            history::max_rollout_ordinal(&database, &thread_for_cursor)
        })
        .await
        {
            Ok(Ok(baseline)) => baseline,
            Ok(Err(error)) => {
                error!("could not read the target session history cursor: {error:#}");
                self.fail_before_send(&ctx.http, channel, request_id, selected, channel_id)
                    .await;
                return;
            }
            Err(error) => {
                error!("history cursor worker stopped: {error}");
                self.fail_before_send(&ctx.http, channel, request_id, selected, channel_id)
                    .await;
                return;
            }
        };

        if let Err(error) = self
            .store
            .set_observation_state(
                request_id,
                selected.clone(),
                app_prompt.clone(),
                baseline,
                "preparing_send",
            )
            .await
        {
            error!("could not mark request as sending: {error:#}");
            if let Err(status_error) = self
                .store
                .set_request_status(request_id, "failed", Some(selected.clone()))
                .await
            {
                error!("could not persist the failed send preparation: {status_error:#}");
            }
            self.release_selected_session(selected, channel_id).await;
            let _ = channel
                .safe_say(
                    &ctx.http,
                    "요청 상태를 저장하지 못해 앱에 전달하지 않았습니다.",
                )
                .await;
            return;
        }

        let store = self.store.clone();
        let send_result = self
            .app_tools
            .send_message(
                &selected,
                session.host_id.as_deref(),
                &app_prompt,
                move |trace| async move {
                    store
                        .set_app_tools_call_trace(
                            request_id,
                            trace.call_id,
                            trace.caller_turn_id,
                            "preparing_send",
                            "sending",
                        )
                        .await
                },
            )
            .await;
        match send_result {
            Ok(_) => {
                if let Err(error) = self
                    .store
                    .set_request_status(request_id, "observing", Some(selected.clone()))
                    .await
                {
                    error!("app accepted input but request state update failed: {error:#}");
                }
                let _ = send_safe_message(
                    &ctx.http,
                    channel,
                    format!(
                        "요청을 `{}` 세션에 전달했습니다. 완료 답변을 기다립니다.",
                        session.title
                    ),
                )
                .await;
                self.observe_request_once(
                    &ctx.http,
                    channel,
                    ObservationTarget {
                        request_id,
                        thread_id: selected,
                        prompt: app_prompt,
                        baseline,
                        observed_turn_id: None,
                        observed_input_item_id: None,
                        host_id: session.host_id.clone(),
                    },
                )
                .await;
            }
            Err(error) if crate::app_tools::is_before_send_failure(&error) => {
                error!("App Tools input was not sent: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "failed", Some(selected.clone()))
                    .await
                {
                    error!("could not persist unsent App Tools input status: {status_error:#}");
                }
                self.release_selected_session(selected, channel_id).await;
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "App Tools 호출을 시작하지 못해 요청을 전달하지 않았습니다.",
                    )
                    .await;
            }
            Err(error) => {
                // The app may have accepted the request before the transport failed. Do not retry.
                error!("App Tools send outcome is uncertain: {error:#}");
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "uncertain", Some(selected.clone()))
                    .await
                {
                    error!("could not persist uncertain App Tools input status: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        &ctx.http,
                        "App Tools 연결 오류로 접수 여부가 불확실합니다. 중복 실행을 막기 위해 재전송하지 않았습니다.",
                    )
                    .await;
                self.observe_request_once(
                    &ctx.http,
                    channel,
                    ObservationTarget {
                        request_id,
                        thread_id: selected,
                        prompt: app_prompt,
                        baseline,
                        observed_turn_id: None,
                        observed_input_item_id: None,
                        host_id: session.host_id.clone(),
                    },
                )
                .await;
            }
        }
    }

    async fn fail_before_send(
        &self,
        http: &serenity::http::Http,
        channel: ChannelId,
        request_id: u64,
        thread_id: String,
        channel_id: u64,
    ) {
        if let Err(status_error) = self
            .store
            .set_request_status(request_id, "failed", Some(thread_id.clone()))
            .await
        {
            error!("could not persist pre-send failure status: {status_error:#}");
        }
        self.release_selected_session(thread_id, channel_id).await;
        let _ = channel
            .safe_say(
                http,
                "세션 이력을 확인하지 못해 요청을 전달하지 않았습니다.",
            )
            .await;
    }

    async fn observe_request_once(
        &self,
        http: &serenity::http::Http,
        channel: ChannelId,
        target: ObservationTarget,
    ) {
        let request_id = target.request_id;
        let Some(active_guard) = self.reserve_observation(request_id) else {
            return;
        };
        self.observe_request_reserved(http, channel, target, active_guard)
            .await;
    }

    fn reserve_observation(&self, request_id: u64) -> Option<ActiveObservationGuard> {
        let mut active = self
            .active_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active
            .insert(request_id)
            .then(|| ActiveObservationGuard {
                active: Arc::clone(&self.active_observations),
                request_id,
            })
    }

    async fn observe_request_reserved(
        &self,
        http: &serenity::http::Http,
        channel: ChannelId,
        target: ObservationTarget,
        _active_guard: ActiveObservationGuard,
    ) {
        self.observe_and_deliver(http, channel, target).await;
    }

    async fn observe_and_deliver(
        &self,
        http: &serenity::http::Http,
        channel: ChannelId,
        target: ObservationTarget,
    ) {
        let ObservationTarget {
            request_id,
            thread_id,
            prompt,
            baseline,
            mut observed_turn_id,
            mut observed_input_item_id,
            host_id,
        } = target;
        let mut observed_turn_persisted = observed_turn_id.is_some();
        let mut observed_input_item_persisted = observed_input_item_id.is_some();
        let warning_at = Instant::now() + TURN_OBSERVATION_WARNING_AFTER;
        let mut long_turn_notice_sent = false;
        let mut correlation_persistence_warning_sent = false;
        let mut last_commentary_identity: Option<(String, String)> = None;
        let mut pending_commentary: Option<String> = None;
        let mut last_progress_sent = None;
        let mut last_status_check = None;
        let mut approval_notice_sent = false;
        loop {
            let database = self.history_path.clone();
            let observed_thread = thread_id.clone();
            let observed_prompt = prompt.clone();
            let observed_turn = observed_turn_id.clone();
            let observed_input_item = observed_input_item_id.clone();
            let observation = tokio::task::spawn_blocking(move || {
                history::observe_prompt_detailed(
                    &database,
                    &observed_thread,
                    &observed_prompt,
                    baseline,
                    observed_turn.as_deref(),
                    observed_input_item.as_deref(),
                )
            })
            .await;
            let turn = match observation {
                Ok(Ok(history::PromptObservation::Matched(turn))) => Some(turn),
                Ok(Ok(history::PromptObservation::Pending)) => None,
                Ok(Ok(history::PromptObservation::Ambiguous)) => {
                    self.ambiguous_requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(request_id);
                    warn!(
                        request_id,
                        "multiple matching App Tools inputs follow the saved history cursor; refusing to attribute a reply"
                    );
                    if let Err(error) = self
                        .store
                        .set_request_status(
                            request_id,
                            "correlation_ambiguous",
                            Some(thread_id.clone()),
                        )
                        .await
                    {
                        error!("could not persist an ambiguous App Tools correlation: {error:#}");
                    }
                    let _ = channel
                        .safe_say(
                            http,
                            "앱 이력에서 같은 입력이 여러 개 발견되어 어느 항목이 이 Discord 요청인지 확인할 수 없습니다. 잘못된 대화에 답을 보내지 않도록 자동 전달을 멈췄습니다. ChatGPT Desktop에서 해당 실행을 확인해 주세요.",
                        )
                        .await;
                    return;
                }
                Ok(Err(error)) => {
                    error!("could not observe App Tools input in history: {error:#}");
                    None
                }
                Err(error) => {
                    error!("history observer worker stopped: {error}");
                    None
                }
            };

            if let Some(current) = turn.as_ref() {
                let mut correlation_persisted = true;
                let mut correlation_errors = Vec::new();
                if !observed_input_item_persisted {
                    match self
                        .store
                        .set_observed_input(request_id, current.input_item_id.clone())
                        .await
                    {
                        Ok(()) => observed_input_item_persisted = true,
                        Err(error) => {
                            correlation_errors.push(format!(
                                "could not persist the observed App Tools input item ID: {error:#}"
                            ));
                            correlation_persisted = false;
                        }
                    }
                }
                if observed_input_item_id.is_none() {
                    observed_input_item_id = Some(current.input_item_id.clone());
                }
                if !observed_turn_persisted {
                    match self
                        .store
                        .set_observed_turn(request_id, current.turn_id.clone())
                        .await
                    {
                        Ok(()) => observed_turn_persisted = true,
                        Err(error) => {
                            correlation_errors.push(format!(
                                "could not persist the observed Codex turn ID: {error:#}"
                            ));
                            correlation_persisted = false;
                        }
                    }
                }
                if observed_turn_id.is_none() {
                    observed_turn_id = Some(current.turn_id.clone());
                }
                if !correlation_persisted {
                    if !correlation_persistence_warning_sent {
                        error!("{}", correlation_errors.join("; "));
                        correlation_persistence_warning_sent = true;
                        if let Err(error) = send_safe_message(
                            http,
                            channel,
                            "응답 상태 저장에 실패해 자동 전달을 잠시 보류했습니다. 저장이 복구되면 이어서 처리합니다."
                                .to_owned(),
                        )
                        .await
                        {
                            warn!("could not notify Discord about paused result delivery: {error:#}");
                        }
                    }
                    sleep(TURN_POLL_INTERVAL).await;
                    continue;
                }
                if let (Some(item_id), Some(commentary)) = (
                    current.commentary_item_id.as_deref(),
                    current.commentary_text.as_deref(),
                ) {
                    let identity = (item_id.to_owned(), commentary.to_owned());
                    if last_commentary_identity.as_ref() != Some(&identity) {
                        pending_commentary = Some(commentary.to_owned());
                        last_commentary_identity = Some(identity);
                    }
                }
                if let Some(commentary) = pending_commentary.as_deref()
                    && last_progress_sent
                        .is_none_or(|last: Instant| last.elapsed() >= PROGRESS_THROTTLE)
                {
                    if let Some(current) = turn.as_ref() {
                        let item_id = current.commentary_item_id.as_deref().unwrap_or("unknown");
                        let source_id = outbox_notice_source("progress", item_id, commentary);
                        self.queue_turn_notice(
                            http,
                            &thread_id,
                            &current.turn_id,
                            channel,
                            source_id,
                            format!("진행: {}", truncate_progress(commentary)),
                        )
                        .await;
                    }
                    last_progress_sent = Some(Instant::now());
                    pending_commentary = None;
                }
            }

            if last_status_check.is_none_or(|last: Instant| last.elapsed() >= STATUS_POLL_INTERVAL)
            {
                match self
                    .app_tools
                    .read_thread_status(&thread_id, host_id.as_deref())
                    .await
                {
                    Ok(Some(status)) => {
                        let waiting = is_waiting_on_approval(&status);
                        if waiting {
                            if !approval_notice_sent && let Some(current) = turn.as_ref() {
                                self.queue_turn_notice(
                                    http,
                                    &thread_id,
                                    &current.turn_id,
                                    channel,
                                    format!("approval:{}", current.turn_id),
                                    "ChatGPT Desktop에서 예외 승인 대기 중입니다. 앱에서 승인 여부를 처리해 주세요. 이 브릿지는 승인 응답이나 작업 중단을 대신하지 않습니다.".to_owned(),
                                )
                                .await;
                                approval_notice_sent = true;
                            }
                        } else {
                            approval_notice_sent = false;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!("could not read App Tools status during observation: {error:#}")
                    }
                }
                last_status_check = Some(Instant::now());
            }

            if let Some(turn) = turn
                && matches!(turn.status.as_str(), "completed" | "failed" | "interrupted")
            {
                let successful = turn.status == "completed";
                let request_status = if successful { "completed" } else { "failed" };
                let mut drafts = Vec::new();
                if successful {
                    if let Some(answer) = turn
                        .final_text
                        .as_deref()
                        .filter(|text| !text.trim().is_empty())
                    {
                        drafts.extend(
                            split_message(answer, MAX_DISCORD_MESSAGE_CHARS)
                                .into_iter()
                                .map(|payload| crate::store::OutboxDraft {
                                    kind: "text".to_owned(),
                                    payload,
                                }),
                        );
                    } else {
                        drafts.push(crate::store::OutboxDraft {
                            kind: "text".to_owned(),
                            payload: "Codex 작업은 완료됐지만 최종 답변 본문을 읽지 못했습니다."
                                .to_owned(),
                        });
                    }
                } else {
                    drafts.push(crate::store::OutboxDraft {
                        kind: "text".to_owned(),
                        payload: format!("Codex 작업이 `{}` 상태로 끝났습니다.", turn.status),
                    });
                }
                if let Err(error) = self
                    .store
                    .stage_turn_delivery(
                        thread_id.clone(),
                        turn.turn_id.clone(),
                        channel.get(),
                        drafts,
                    )
                    .await
                {
                    error!("could not stage the terminal result in the Discord outbox: {error:#}");
                    sleep(TURN_POLL_INTERVAL).await;
                    continue;
                }
                if let Err(error) = self
                    .store
                    .set_request_status(request_id, request_status, Some(thread_id.clone()))
                    .await
                {
                    error!("could not persist terminal request status: {error:#}");
                }
                match self
                    .store
                    .turn_outbox(thread_id.clone(), turn.turn_id.clone())
                    .await
                {
                    Ok(entries) => self.dispatch_outbox_entries(http, entries).await,
                    Err(error) => error!("could not read staged Discord result items: {error:#}"),
                }
                self.release_selected_session(thread_id, channel.get())
                    .await;
                return;
            }

            if !long_turn_notice_sent && Instant::now() >= warning_at {
                if let Err(status_error) = self
                    .store
                    .set_request_status(request_id, "observing_timeout", Some(thread_id.clone()))
                    .await
                {
                    error!("could not persist long-running observation status: {status_error:#}");
                }
                let _ = channel
                    .safe_say(
                        http,
                        "작업 완료를 기다리는 시간이 길어졌습니다. 세션은 작업 소유 상태로 유지해 다른 대화가 끼어들지 않게 했습니다.",
                    )
                    .await;
                long_turn_notice_sent = true;
            }
            sleep(if long_turn_notice_sent {
                LONG_TURN_POLL_INTERVAL
            } else {
                TURN_POLL_INTERVAL
            })
            .await;
        }
    }

    async fn resume_incomplete_requests(&self, ctx: &Context) {
        let requests = match self.store.recoverable_requests().await {
            Ok(requests) => requests,
            Err(error) => {
                error!("could not list requests for observation recovery: {error:#}");
                return;
            }
        };
        if requests.is_empty() {
            return;
        }
        let requests = {
            let active = self
                .active_observations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ambiguous = self
                .ambiguous_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            requests
                .into_iter()
                .filter(|request| {
                    !active.contains(&request.request_id)
                        && !ambiguous.contains(&request.request_id)
                })
                .collect::<Vec<_>>()
        };
        if requests.is_empty() {
            return;
        }
        let sessions = match self.project_sessions().await {
            Ok(sessions) => sessions,
            Err(error) => {
                error!("could not resolve sessions for request recovery: {error:#}");
                return;
            }
        };
        for request in requests {
            let permitted = if request.is_guild {
                self.allowed_channels.contains(&request.channel_id)
            } else {
                self.allowed_dm_users.contains(&request.author_id)
            };
            if !permitted {
                warn!(
                    "not resuming request {} because its Discord destination is no longer allowed",
                    request.request_id
                );
                let persisted = match self
                    .store
                    .set_request_status(
                        request.request_id,
                        "access_revoked",
                        Some(request.thread_id.clone()),
                    )
                    .await
                {
                    Ok(()) => true,
                    Err(error) => {
                        error!("could not persist revoked request recovery state: {error:#}");
                        false
                    }
                };
                if persisted {
                    self.release_selected_session(request.thread_id, request.channel_id)
                        .await;
                }
                continue;
            }
            let Some(session) = sessions
                .iter()
                .find(|session| session.id == request.thread_id)
            else {
                warn!(
                    "not resuming request {} because its session is not in the configured project",
                    request.request_id
                );
                match self
                    .store
                    .set_request_status(
                        request.request_id,
                        "session_missing",
                        Some(request.thread_id.clone()),
                    )
                    .await
                {
                    Ok(()) => {
                        self.release_selected_session(request.thread_id, request.channel_id)
                            .await;
                    }
                    Err(error) => {
                        error!("could not persist missing-session recovery state: {error:#}");
                    }
                }
                continue;
            };
            match self
                .store
                .ensure_recovery_session_owner(
                    request.request_id,
                    request.thread_id.clone(),
                    request.channel_id,
                )
                .await
            {
                Ok(RecoverySessionOwnership::Ready) => {}
                Ok(RecoverySessionOwnership::RequestNoLongerRecoverable) => continue,
                Ok(RecoverySessionOwnership::HeldByAnotherChannel) => {
                    match self
                        .store
                        .set_request_status(
                            request.request_id,
                            "blocked_busy",
                            Some(request.thread_id.clone()),
                        )
                        .await
                    {
                        Ok(()) => {
                            let _ = ChannelId::new(request.channel_id)
                                .safe_say(
                                    &ctx.http,
                                    "복구 중인 요청의 세션을 다른 Discord 대화가 사용 중이라 응답 관찰을 멈췄습니다. 대화가 섞이지 않도록 자동 복구하지 않았습니다. ChatGPT Desktop에서 확인해 주세요.",
                                )
                                .await;
                        }
                        Err(error) => {
                            error!(
                                "could not persist an ownership conflict during request recovery: {error:#}"
                            );
                        }
                    }
                    continue;
                }
                Err(error) => {
                    error!(
                        "could not restore session ownership for request {} recovery: {error:#}",
                        request.request_id
                    );
                    continue;
                }
            }
            let host_id = session.host_id.clone();
            let handler = self.clone();
            let context = ctx.clone();
            let task_tracker = Arc::clone(&handler.tasks);
            let started = task_tracker.spawn(async move {
                handler
                    .observe_request_once(
                        &context.http,
                        ChannelId::new(request.channel_id),
                        ObservationTarget {
                            request_id: request.request_id,
                            thread_id: request.thread_id,
                            prompt: request.prompt,
                            baseline: request.baseline,
                            observed_turn_id: request.observed_turn_id,
                            observed_input_item_id: request.observed_input_item_id,
                            host_id,
                        },
                    )
                    .await;
            });
            if !started {
                info!(
                    "leaving request {} persisted for the next startup because shutdown has started",
                    request.request_id
                );
            }
        }
    }

    async fn release_selected_session(&self, thread_id: String, channel_id: u64) {
        if let Err(error) = self.store.release_session(thread_id, channel_id).await {
            error!("could not release session ownership: {error:#}");
        }
    }

    async fn dispatch_pending_outbox(&self, http: &serenity::http::Http) {
        match self.store.pending_outbox().await {
            Ok(entries) => self.dispatch_outbox_entries(http, entries).await,
            Err(error) => error!("could not read pending Discord outbox items: {error:#}"),
        }
    }

    fn start_background_retry_loop(&self, ctx: Context) {
        if self.background_retry_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let handler = self.clone();
        let started = self.tasks.spawn(async move {
            let _retry_guard =
                BackgroundRetryGuard(Arc::clone(&handler.background_retry_started));
            loop {
                sleep(BACKGROUND_RETRY_INTERVAL).await;
                if !handler.tasks.is_accepting() {
                    break;
                }
                handler.dispatch_pending_outbox(&ctx.http).await;
                handler.resume_incomplete_requests(&ctx).await;
            }
        });
        if !started {
            self.background_retry_started.store(false, Ordering::Release);
        }
    }

    async fn check_outbox_destination(
        &self,
        http: &serenity::http::Http,
        channel_id: ChannelId,
    ) -> std::result::Result<bool, String> {
        match timeout(Duration::from_secs(8), http.get_channel(channel_id)).await {
            Err(_) => Err("channel lookup timed out".to_owned()),
            Ok(Err(error)) => {
                let status = match &error {
                    serenity::Error::Http(http_error) => {
                        http_error.status_code().map(|status| status.as_u16())
                    }
                    _ => None,
                };
                if matches!(status, Some(403 | 404)) {
                    Ok(false)
                } else {
                    Err(status.map_or_else(
                        || "Discord channel lookup failed".to_owned(),
                        |status| format!("Discord channel lookup failed with HTTP {status}"),
                    ))
                }
            }
            Ok(Ok(channel)) => Ok(outbox_channel_is_allowed(
                &channel,
                &self.allowed_channels,
                &self.allowed_dm_users,
            )),
        }
    }

    async fn queue_turn_notice(
        &self,
        http: &serenity::http::Http,
        thread_id: &str,
        turn_id: &str,
        channel: ChannelId,
        source_id: String,
        text: String,
    ) {
        match self
            .store
            .stage_turn_notice(
                thread_id.to_owned(),
                turn_id.to_owned(),
                channel.get(),
                source_id,
                text,
            )
            .await
        {
            Ok(true) => match self
                .store
                .turn_outbox(thread_id.to_owned(), turn_id.to_owned())
                .await
            {
                Ok(entries) => self.dispatch_outbox_entries(http, entries).await,
                Err(error) => error!("could not read staged progress outbox items: {error:#}"),
            },
            Ok(false) => {}
            Err(error) => error!("could not stage a progress outbox item: {error:#}"),
        }
    }

    async fn dispatch_outbox_entries(
        &self,
        http: &serenity::http::Http,
        entries: Vec<crate::store::OutboxEntry>,
    ) {
        let _dispatch_guard = self.outbox_dispatch_lock.lock().await;
        match self.store.recover_outbox().await {
            Ok(recovered) if recovered > 0 => warn!(
                "marked {recovered} interrupted Discord outbox group(s) as uncertain before dispatch"
            ),
            Ok(_) => {}
            Err(error) => {
                error!("could not recover interrupted Discord outbox sends: {error:#}");
                return;
            }
        }
        match self
            .store
            .suppress_unreachable_terminal_outbox_chunks()
            .await
        {
            Ok(suppressed) if suppressed > 0 => warn!(
                "withheld {suppressed} later Discord result chunk(s) after an earlier chunk became unresolved"
            ),
            Ok(_) => {}
            Err(error) => {
                error!("could not verify ordered Discord result delivery: {error:#}");
                return;
            }
        }
        let mut failed_groups = HashSet::new();
        let mut destination_checks = HashMap::<u64, Result<bool, String>>::new();
        for entry in entries {
            let group = (entry.thread_id.clone(), entry.turn_id.clone());
            if failed_groups.contains(&group) {
                continue;
            }
            let channel_id = match entry.channel_id.parse::<u64>() {
                Ok(channel_id) => ChannelId::new(channel_id),
                Err(_) => {
                    if let Err(error) = self
                        .store
                        .mark_outbox_item_failed(entry.id, "invalid target channel id".to_owned())
                        .await
                    {
                        error!("could not persist an invalid outbox target: {error:#}");
                        failed_groups.insert(group);
                    }
                    continue;
                }
            };
            let destination_access = if let Some(access) = destination_checks.get(&channel_id.get())
            {
                access.clone()
            } else {
                let access = self.check_outbox_destination(http, channel_id).await;
                destination_checks.insert(channel_id.get(), access.clone());
                access
            };
            match destination_access {
                Ok(true) => {}
                Ok(false) => {
                    let reason = "Discord result destination is no longer in the current allowlist";
                    if let Err(error) = self
                        .store
                        .mark_outbox_item_failed(entry.id.clone(), reason.to_owned())
                        .await
                    {
                        error!("could not persist revoked outbox destination: {error:#}");
                        failed_groups.insert(group);
                    } else {
                        warn!(
                            "not delivering Discord outbox item {} because its destination is no longer allowed",
                            entry.id
                        );
                    }
                    continue;
                }
                Err(reason) => {
                    warn!(
                        "could not verify Discord outbox destination for item {}; leaving it pending ({reason})",
                        entry.id
                    );
                    failed_groups.insert(group);
                    continue;
                }
            }
            let claimed = match self.store.claim_outbox_entry(entry.id.clone()).await {
                Ok(claimed) => claimed,
                Err(error) => {
                    error!("could not claim a Discord outbox item: {error:#}");
                    failed_groups.insert(group);
                    continue;
                }
            };
            if !claimed {
                continue;
            }
            let result: Result<u64> = match entry.kind.as_str() {
                "text" => channel_id
                    .send_message(
                        http,
                        CreateMessage::new()
                            .content(entry.payload)
                            .allowed_mentions(CreateAllowedMentions::new()),
                    )
                    .await
                    .map(|message| message.id.get())
                    .map_err(anyhow::Error::from)
                    .context("Discord could not send this result text"),
                "file" => Err(anyhow!(
                    "automatic result-file delivery is disabled; use /file to request a local file"
                )),
                _ => Err(anyhow!("unsupported Discord outbox item kind")),
            };
            match result {
                Ok(message_id) => {
                    if let Err(error) = self
                        .store
                        .mark_outbox_delivered(entry.id, message_id.to_string())
                        .await
                    {
                        error!(
                            "Discord accepted an outbox item but local confirmation failed: {error:#}"
                        );
                        failed_groups.insert(group);
                    }
                }
                Err(error) => {
                    let uncertain = outbox_error_is_uncertain(&error);
                    let reason = if uncertain {
                        format!("Discord delivery outcome is uncertain: {error:#}")
                    } else {
                        format!("Discord rejected or could not prepare this item: {error:#}")
                    };
                    let persistence = if uncertain {
                        self.store
                            .mark_outbox_item_uncertain(entry.id.clone(), reason)
                            .await
                    } else {
                        self.store
                            .mark_outbox_item_failed(entry.id.clone(), reason)
                            .await
                    };
                    if let Err(persist_error) = persistence {
                        error!("could not persist a Discord delivery failure: {persist_error:#}");
                        failed_groups.insert(group);
                    } else {
                        match self
                            .store
                            .suppress_unreachable_terminal_outbox_chunks()
                            .await
                        {
                            Ok(suppressed) if suppressed > 0 => warn!(
                                "withheld {suppressed} later Discord result chunk(s) after an earlier chunk became unresolved"
                            ),
                            Ok(_) => {}
                            Err(suppress_error) => {
                                error!(
                                    "could not stop later Discord result chunks after a delivery failure: {suppress_error:#}"
                                );
                                failed_groups.insert(group);
                            }
                        }
                        if uncertain {
                            warn!(
                                "Discord outbox item {} is uncertain; it will not be retried automatically",
                                entry.id
                            );
                        } else {
                            warn!(
                                "Discord outbox item {} failed before acceptance; it will not be retried automatically",
                                entry.id
                            );
                        }
                    }
                }
            }
        }
    }
}

fn outbox_error_is_uncertain(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(serenity_error) = cause.downcast_ref::<serenity::Error>() {
            return match serenity_error {
                serenity::Error::Http(http_error) => {
                    outbox_http_status_is_uncertain(http_error.status_code())
                }
                _ => true,
            };
        }
    }
    false
}

fn outbox_http_status_is_uncertain(status: Option<serenity::http::StatusCode>) -> bool {
    match status {
        Some(status) => !status.is_client_error() || matches!(status.as_u16(), 408 | 425),
        None => true,
    }
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let Some(_callback_guard) = self.tasks.enter() else {
            return;
        };
        info!("connected to Discord as {}", ready.user.name);
        if let Err(error) = register_commands(&ctx, &self.allowed_channels).await {
            error!("could not register discodex slash commands: {error:#}");
        }
        self.dispatch_pending_outbox(&ctx.http).await;
        self.resume_incomplete_requests(&ctx).await;
        self.start_background_retry_loop(ctx.clone());
    }

    async fn message(&self, ctx: Context, message: Message) {
        let Some(_callback_guard) = self.tasks.enter() else {
            return;
        };
        if !is_human_message(message.author.bot, message.webhook_id.is_some()) {
            return;
        }
        if !self
            .is_allowed(
                &ctx,
                message.channel_id.get(),
                message.guild_id.is_some(),
                message.author.id.get(),
            )
            .await
        {
            return;
        }
        if message.content.trim().is_empty() && message.attachments.is_empty() {
            return;
        }

        let remote_attachments = message
            .attachments
            .iter()
            .map(|attachment| crate::files::RemoteAttachment {
                url: attachment.url.clone(),
                filename: attachment.filename.clone(),
                size: u64::from(attachment.size),
                content_type: attachment.content_type.clone(),
            })
            .collect::<Vec<_>>();
        let handler = self.clone();
        let task_tracker = Arc::clone(&handler.tasks);
        let response_channel = message.channel_id;
        let response_http = ctx.http.clone();
        let started = task_tracker.spawn(async move {
            let is_guild = message.guild_id.is_some();
            match handler
                .store
                .record_received(
                    message.id.get(),
                    crate::store::RequestOrigin {
                        channel_id: message.channel_id.get(),
                        author_id: message.author.id.get(),
                        is_guild,
                    },
                    message.content.clone(),
                    None,
                    "receiving_attachments",
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    error!(
                        "could not record a Discord message before attachment handling: {error:#}"
                    );
                    let _ = message
                        .channel_id
                        .safe_say(
                            &ctx.http,
                            "요청을 로컬 상태 DB에 저장하지 못해 전달하지 않았습니다.",
                        )
                        .await;
                    return;
                }
            }
            let cached = {
                let _cache_guard = handler.attachment_cache_lock.lock().await;
                crate::files::cache_attachments(
                    &handler.file_client,
                    &handler.attachment_cache,
                    message.id.get(),
                    &remote_attachments,
                )
                .await
            };
            let cached = match cached {
                Ok(cached) => cached,
                Err(error) => {
                    crate::files::warn_cache_failure(&error);
                    if let Err(status_error) = handler
                        .store
                        .set_request_status(message.id.get(), "attachment_failed", None)
                        .await
                    {
                        error!("could not persist incoming attachment failure: {status_error:#}");
                    }
                    let _ = message
                        .channel_id
                        .safe_say(
                            &ctx.http,
                            "첨부를 안전하게 저장하지 못해 요청 전체를 보내지 않았습니다. 파일 크기와 Discord 첨부를 확인해 주세요.",
                        )
                        .await;
                    return;
                }
            };
            handler
                .submit_prompt(
                    &ctx,
                    IncomingRequest {
                        request_id: message.id.get(),
                        channel_id: message.channel_id.get(),
                        author_id: message.author.id.get(),
                        is_guild,
                        prompt: message.content,
                        target_override: None,
                        attachments: cached,
                        pre_recorded: true,
                    },
                )
                .await;
        });
        if !started {
            let _ = response_channel
                .safe_say(
                    &response_http,
                    "브릿지가 종료 중입니다. 다시 시작한 뒤 요청을 보내 주세요.",
                )
                .await;
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Some(_callback_guard) = self.tasks.enter() else {
            return;
        };
        if let Interaction::Command(command) = interaction {
            self.handle_command(&ctx, command).await;
        }
    }
}

async fn register_commands(ctx: &Context, allowed_channels: &HashSet<u64>) -> Result<()> {
    let definitions = vec![
        (
            "sessions",
            CreateCommand::new("sessions")
                .description("현재 프로젝트의 Codex 세션을 페이지별로 나열합니다")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "page",
                        "목록 페이지 번호 (기본 1)",
                    )
                    .required(false),
                ),
        ),
        (
            "use",
            CreateCommand::new("use")
                .description("이 Discord 대화의 기본 Codex 세션을 선택합니다")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "session_id",
                        "세션 ID (/sessions에서 확인)",
                    )
                    .required(true),
                ),
        ),
        (
            "send",
            CreateCommand::new("send")
                .description("기본 선택을 바꾸지 않고 지정 세션에 메시지를 보냅니다")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "session_id",
                        "대상 세션 ID",
                    )
                    .required(true),
                )
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "prompt",
                        "Codex에 전달할 메시지",
                    )
                    .required(true),
                )
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::Attachment,
                        "attachment",
                        "선택 사항인 첨부 파일",
                    )
                    .required(false),
                ),
        ),
        (
            "new",
            CreateCommand::new("new")
                .description("프로젝트에 새 세션을 만들고 첫 메시지를 보냅니다")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "prompt",
                        "새 세션에서 시작할 첫 메시지",
                    )
                    .required(true),
                )
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "title",
                        "선택 사항인 세션 제목",
                    )
                    .required(false),
                ),
        ),
        (
            "status",
            CreateCommand::new("status")
                .description("이 Discord 대화의 세션과 최근 요청 상태를 봅니다"),
        ),
        (
            "file",
            CreateCommand::new("file")
                .description("파일 경로의 파일을 이 대화에 첨부합니다")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "path",
                        "상대 경로는 프로젝트 기준, 절대 경로는 지정한 위치",
                    )
                    .required(true),
                ),
        ),
    ];

    let commands = definitions
        .into_iter()
        .map(|(_, definition)| definition)
        .collect();
    let registered = Command::set_global_commands(&ctx.http, commands)
        .await
        .context("could not replace the Discord application's global commands")?;
    info!(
        "replaced global Discord application commands with {} discodex commands",
        registered.len()
    );
    clear_allowed_guild_commands(ctx, allowed_channels).await;
    Ok(())
}

async fn clear_allowed_guild_commands(ctx: &Context, allowed_channels: &HashSet<u64>) {
    let mut channel_ids = allowed_channels.iter().copied().collect::<Vec<_>>();
    channel_ids.sort_unstable();
    let mut guild_ids = HashSet::new();

    for channel_id in channel_ids {
        match timeout(
            COMMAND_REGISTRATION_TIMEOUT,
            ChannelId::new(channel_id).to_channel(&ctx.http),
        )
        .await
        {
            Ok(Ok(Channel::Guild(channel))) => {
                guild_ids.insert(channel.guild_id.get());
            }
            Ok(Ok(_)) => {
                warn!("could not determine a guild for one configured command-cleanup channel");
            }
            Ok(Err(_)) => {
                warn!("could not resolve a configured channel for guild command cleanup");
            }
            Err(_) => {
                warn!("configured channel lookup timed out during guild command cleanup");
            }
        }
    }

    let mut guild_ids = guild_ids.into_iter().collect::<Vec<_>>();
    guild_ids.sort_unstable();
    let mut cleared_guilds = 0usize;
    for guild_id in guild_ids {
        match timeout(
            COMMAND_REGISTRATION_TIMEOUT,
            GuildId::new(guild_id).set_commands(&ctx.http, Vec::new()),
        )
        .await
        {
            Ok(Ok(removed)) => {
                cleared_guilds += 1;
                info!(
                    "cleared {} guild-scoped command(s) owned by this application in an allowed guild",
                    removed.len()
                );
            }
            Ok(Err(_)) => {
                warn!(
                    "could not clear this application's guild-scoped commands in an allowed guild"
                );
            }
            Err(_) => {
                warn!("guild command cleanup timed out for an allowed guild");
            }
        }
    }

    info!(
        "cleared guild-scoped commands for this application in {cleared_guilds} allowed guild(s)"
    );
}

fn string_option<'a>(
    command: &'a serenity::model::application::CommandInteraction,
    name: &str,
) -> Option<&'a str> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => Some(value.as_str()),
            _ => None,
        })
}

fn attachment_option(
    command: &serenity::model::application::CommandInteraction,
    name: &str,
) -> Result<Option<crate::files::RemoteAttachment>> {
    let Some(option) = command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
    else {
        return Ok(None);
    };
    let attachment_id = match &option.value {
        CommandDataOptionValue::Attachment(id) => id,
        _ => bail!("Discord returned an invalid /send attachment option"),
    };
    let attachment = command
        .data
        .resolved
        .attachments
        .get(attachment_id)
        .ok_or_else(|| anyhow!("Discord did not resolve the /send attachment"))?;
    Ok(Some(crate::files::RemoteAttachment {
        url: attachment.url.clone(),
        filename: attachment.filename.clone(),
        size: u64::from(attachment.size),
        content_type: attachment.content_type.clone(),
    }))
}

async fn defer_ephemeral(
    ctx: &Context,
    command: &serenity::model::application::CommandInteraction,
) -> Result<()> {
    command
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new()
                    .allowed_mentions(CreateAllowedMentions::new())
                    .ephemeral(true),
            ),
        )
        .await
        .context("could not defer a Discord command response")
}

async fn edit_deferred(
    ctx: &Context,
    command: &serenity::model::application::CommandInteraction,
    content: &str,
) -> Result<()> {
    command
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(limit_discord_message(content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not edit a deferred Discord command response")
}

fn is_waiting_on_approval(status: &Value) -> bool {
    status
        .pointer("/thread/status/activeFlags")
        .and_then(Value::as_array)
        .is_some_and(|flags| {
            flags
                .iter()
                .any(|flag| flag.as_str() == Some("waitingOnApproval"))
        })
}

fn describe_thread_status(status: &Value) -> String {
    let state = status
        .pointer("/thread/status/type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match (state, is_waiting_on_approval(status)) {
        ("idle", _) => "대기".to_owned(),
        ("active", true) => "실행 중 · 앱 승인 대기".to_owned(),
        ("active", false) => "실행 중".to_owned(),
        (other, _) if other != "unknown" => other.to_owned(),
        _ => "확인 불가".to_owned(),
    }
}

fn describe_request_status(status: &str) -> &'static str {
    match status {
        "receiving_attachments" => "첨부 저장 중",
        "received" => "접수됨 · 앱 전달 전",
        "preparing_create" => "새 세션 생성 준비 중",
        "creating" => "세션 생성 결과 확인 중",
        "preparing_send" => "앱 전송 준비 중",
        "sending" => "앱으로 전달 중",
        "observing" => "앱 작업 관찰 중",
        "observing_timeout" => "장기 작업 관찰 중 · 세션 점유 유지",
        "correlation_ambiguous" => "입력 귀속 모호 · 세션 점유 유지",
        "completed" => "완료",
        "failed" => "실패",
        "uncertain" => "확인 필요 · 자동 재시도 안 함",
        "no_session" => "세션 선택 필요",
        "blocked_busy" => "다른 대화 작업 중",
        "session_missing" => "선택 세션이 프로젝트에 없음",
        "project_unregistered" => "Desktop 프로젝트 미등록",
        "attachment_failed" => "첨부 저장 실패",
        "access_revoked" => "허용 목록 변경으로 복구하지 않음",
        _ => "상태 확인 필요",
    }
}

fn describe_delivery_items(items: &[crate::store::DeliveryStatusItem]) -> String {
    if items.is_empty() {
        return "없음".to_owned();
    }

    const MAX_STATUS_ITEMS: usize = 10;
    let summary = items
        .iter()
        .take(MAX_STATUS_ITEMS)
        .map(|item| {
            let label = item
                .label
                .chars()
                .filter(|character| !character.is_control())
                .take(60)
                .collect::<String>();
            let status = match item.status.as_str() {
                "pending" => "대기",
                "sending" => "전송 중",
                "delivered" => "전달됨",
                "failed" => "실패",
                "uncertain" => "확인 필요 · 자동 재전송 안 함",
                _ => "상태 확인 필요",
            };
            format!("{label}: {status}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    let remaining = items.len().saturating_sub(MAX_STATUS_ITEMS);
    if remaining == 0 {
        summary
    } else {
        format!("{summary}; 외 {remaining}개")
    }
}

fn truncate_progress(value: &str) -> String {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(1_700).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn outbox_notice_source(kind: &str, item_id: &str, text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{kind}:{item_id}:{:016x}", hasher.finish())
}

async fn send_safe_message(
    http: &serenity::http::Http,
    channel: ChannelId,
    content: String,
) -> Result<()> {
    channel
        .send_message(
            http,
            CreateMessage::new()
                .content(limit_discord_message(&content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not send a Discord status message")
}

fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }
    let mut parts = Vec::new();
    let mut remaining = text;
    let mut code_fence_open = false;
    while !remaining.is_empty() {
        let prefix = if code_fence_open { "```\n" } else { "" };
        let closing_reserve = if remaining.chars().count() > max_chars {
            4
        } else {
            0
        };
        let content_limit = max_chars.saturating_sub(prefix.chars().count() + closing_reserve);
        if remaining.chars().count() <= content_limit {
            let mut part = String::from(prefix);
            part.push_str(remaining);
            parts.push(part);
            break;
        }
        let end = remaining
            .char_indices()
            .nth(content_limit)
            .map(|(index, _)| index)
            .unwrap_or(remaining.len());
        let candidate = &remaining[..end];
        let split_at = candidate
            .rfind('\n')
            .filter(|index| *index > content_limit / 2)
            .map(|index| index + 1)
            .unwrap_or(end);
        let body = &remaining[..split_at];
        let fence_count = body.matches("```").count();
        if fence_count % 2 == 1 {
            code_fence_open = !code_fence_open;
        }
        let mut part = String::from(prefix);
        part.push_str(body);
        if code_fence_open {
            part.push_str("\n```");
        }
        parts.push(part);
        remaining = &remaining[split_at..];
    }
    parts
}

fn normalize_windows_path(value: &str) -> String {
    let mut normalized = value.trim().replace('/', "\\").to_lowercase();
    if let Some(unc_path) = normalized.strip_prefix("\\\\?\\unc\\") {
        normalized = format!("\\\\{unc_path}");
    } else if let Some(path) = normalized.strip_prefix("\\\\?\\") {
        normalized = path.to_owned();
    }

    let bytes = normalized.as_bytes();
    let is_drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2..].iter().all(|byte| *byte == b'\\');
    if is_drive_root {
        normalized.truncate(2);
        normalized.push('\\');
        normalized
    } else if normalized == "\\" {
        normalized
    } else {
        normalized.trim_end_matches('\\').to_owned()
    }
}

fn project_sessions_from_listing(
    listing: &Value,
    project_root: &Path,
    caller_host: Option<&str>,
) -> Result<Vec<SessionSummary>> {
    let threads = listing
        .get("threads")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("App Tools list_threads response has no threads array"))?;
    let expected_root = normalize_windows_path(&project_root.to_string_lossy());
    let mut sessions = Vec::new();
    for thread in threads {
        let Some(object) = thread.as_object() else {
            bail!("App Tools returned a thread summary with an incompatible shape");
        };
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("App Tools thread summary is missing its id"))?;
        let Some(cwd) = object.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        if normalize_windows_path(cwd) != expected_root {
            continue;
        }
        let host_id = object
            .get("hostId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if caller_host.is_some() && host_id.as_deref() != caller_host {
            continue;
        }
        sessions.push(SessionSummary {
            id: id.to_owned(),
            title: truncate(
                object
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("(제목 없음)"),
                SESSION_TITLE_DISPLAY_CHARS,
            ),
            status: truncate(
                object
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                SESSION_STATUS_DISPLAY_CHARS,
            ),
            host_id,
        });
    }
    Ok(sessions)
}

fn find_project_id<'a>(value: &'a Value, expected_root: &Path) -> Option<&'a str> {
    let expected = normalize_windows_path(&expected_root.to_string_lossy());
    match value {
        Value::Object(object) => {
            let project_id = object
                .get("id")
                .or_else(|| object.get("projectId"))
                .and_then(Value::as_str);
            if let Some(project_id) = project_id.filter(|id| !id.is_empty())
                && project_object_has_root(value, &expected)
            {
                return Some(project_id);
            }
            object
                .values()
                .find_map(|child| find_project_id(child, expected_root))
        }
        Value::Array(values) => values
            .iter()
            .find_map(|child| find_project_id(child, expected_root)),
        _ => None,
    }
}

fn project_object_has_root(value: &Value, expected: &str) -> bool {
    match value {
        Value::Object(object) => {
            for key in ["path", "cwd", "projectPath", "rootPath", "folderPath"] {
                if object
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|path| normalize_windows_path(path) == expected)
                {
                    return true;
                }
            }
            object
                .values()
                .any(|child| project_object_has_root(child, expected))
        }
        Value::Array(values) => values
            .iter()
            .any(|child| project_object_has_root(child, expected)),
        _ => false,
    }
}

fn find_created_thread_id(value: &Value) -> Option<&str> {
    match value {
        Value::Object(object) => {
            if let Some(id) = object
                .get("threadId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                return Some(id);
            }
            if let Some(thread) = object.get("thread")
                && let Some(id) = thread
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            {
                return Some(id);
            }
            if (object.contains_key("cwd") || object.contains_key("title"))
                && let Some(id) = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            {
                return Some(id);
            }
            ["thread", "threadInfo", "result", "data", "content"]
                .iter()
                .filter_map(|key| object.get(*key))
                .find_map(find_created_thread_id)
        }
        Value::Array(values) => values.iter().find_map(find_created_thread_id),
        _ => None,
    }
}

fn created_session_summary(
    thread_id: String,
    requested_title: &str,
    prompt: &str,
    host_id: Option<String>,
) -> SessionSummary {
    let title = if requested_title.trim().is_empty() {
        prompt
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("새 프로젝트 세션")
    } else {
        requested_title.trim()
    };
    SessionSummary {
        id: thread_id,
        title: truncate(title, SESSION_TITLE_DISPLAY_CHARS),
        status: "unknown".to_owned(),
        host_id,
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    let single_line = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if single_line.chars().count() <= max_chars {
        return single_line;
    }
    let mut shortened = single_line
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    shortened.push('…');
    shortened
}

fn limit_discord_message(content: &str) -> String {
    if content.chars().count() <= MAX_DISCORD_MESSAGE_CHARS {
        return content.to_owned();
    }
    let mut shortened = content
        .chars()
        .take(MAX_DISCORD_MESSAGE_CHARS.saturating_sub(1))
        .collect::<String>();
    shortened.push('…');
    shortened
}

fn sessions_page_text(sessions: &[SessionSummary], page: usize) -> String {
    const PAGE_SIZE: usize = 15;
    if page == 0 {
        return "세션 목록 페이지는 1부터 시작합니다.".to_owned();
    }
    let page_count = sessions.len().div_ceil(PAGE_SIZE);
    if page > page_count {
        return format!("세션 목록은 {page_count}페이지까지 있습니다.");
    }
    let start = (page - 1) * PAGE_SIZE;
    let mut lines = vec![format!(
        "프로젝트 세션 {}개 · {page}/{page_count}페이지",
        sessions.len()
    )];
    for session in sessions.iter().skip(start).take(PAGE_SIZE) {
        lines.push(format!(
            "• {} — `{}` · {}",
            truncate(&session.title, SESSION_TITLE_DISPLAY_CHARS),
            session.id,
            truncate(&session.status, SESSION_STATUS_DISPLAY_CHARS)
        ));
    }
    if page < page_count {
        lines.push(format!("다음 페이지: `/sessions page:{}`", page + 1));
    }
    if page > 1 {
        lines.push(format!("이전 페이지: `/sessions page:{}`", page - 1));
    }
    lines.push("`/use session_id`로 이 대화의 기본 세션을 선택하세요.".to_owned());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        SessionSummary, TaskTracker, allowed_by_config, created_session_summary,
        describe_delivery_items, describe_request_status, find_created_thread_id, find_project_id,
        is_human_message, normalize_windows_path, outbox_destination_is_allowed,
        outbox_error_is_uncertain, outbox_http_status_is_uncertain, project_sessions_from_listing,
        sessions_page_text, split_message,
    };
    use crate::store::DeliveryStatusItem;
    use serde_json::json;
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn request_status_labels_explain_recovery_and_uncertain_delivery() {
        assert_eq!(
            describe_request_status("uncertain"),
            "확인 필요 · 자동 재시도 안 함"
        );
        assert_eq!(
            describe_request_status("receiving_attachments"),
            "첨부 저장 중"
        );
        assert_eq!(describe_request_status("failed"), "실패");
        assert_eq!(describe_request_status("unrecognized"), "상태 확인 필요");
    }

    #[test]
    fn outbox_delivery_errors_separate_definitive_rejections_from_uncertainty() {
        use serenity::http::StatusCode;

        assert!(!outbox_error_is_uncertain(&anyhow::anyhow!(
            "local file is missing"
        )));
        assert!(!outbox_http_status_is_uncertain(Some(
            StatusCode::BAD_REQUEST
        )));
        assert!(!outbox_http_status_is_uncertain(Some(
            StatusCode::TOO_MANY_REQUESTS
        )));
        assert!(outbox_http_status_is_uncertain(Some(
            StatusCode::REQUEST_TIMEOUT
        )));
        assert!(outbox_http_status_is_uncertain(Some(
            StatusCode::from_u16(425).expect("valid HTTP status")
        )));
        assert!(outbox_http_status_is_uncertain(Some(
            StatusCode::INTERNAL_SERVER_ERROR
        )));
        assert!(outbox_http_status_is_uncertain(None));
    }

    #[tokio::test]
    async fn serenity_rate_limit_hook_uses_retry_after_from_local_429() {
        use serenity::http::{LightMethod, Ratelimit, RatelimitInfo, Request, Route, StatusCode};
        use serenity::model::id::ChannelId;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local rate-limit test server");
        let address = listener.local_addr().expect("read local test address");
        let mut server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept HTTP request");
            let mut stream = BufReader::new(stream);
            let mut request_line = String::new();
            stream
                .read_line(&mut request_line)
                .await
                .expect("read request line");
            assert!(!request_line.is_empty());
            loop {
                let mut header = String::new();
                stream
                    .read_line(&mut header)
                    .await
                    .expect("read request header");
                if header == "\r\n" || header.is_empty() {
                    break;
                }
            }
            let body = r#"{"message":"rate limited","retry_after":0.05,"global":false}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 0.05\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset-After: 0.05\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .expect("write local HTTP response");
            stream
                .get_mut()
                .shutdown()
                .await
                .expect("close local HTTP connection");
            request_line.trim().to_owned()
        });

        let response = reqwest::Client::new()
            .get(format!("http://{address}/rate-limit-test"))
            .send()
            .await
            .expect("get a local rate-limited response");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        let request = Request::new(
            Route::ChannelMessages {
                channel_id: ChannelId::new(42),
            },
            LightMethod::Get,
        );
        let mut ratelimit = Ratelimit::default();
        let callback = |_: RatelimitInfo| {};
        let started = tokio::time::Instant::now();
        let retry = ratelimit
            .post_hook(&response, &request, &callback, false)
            .await
            .expect("process retry-after for local 429");
        let elapsed = started.elapsed();
        let request_line = match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
            Ok(Ok(request_line)) => request_line,
            _ => {
                server.abort();
                panic!("local rate-limit response was not observed");
            }
        };

        assert!(retry);
        assert_eq!(request_line, "GET /rate-limit-test HTTP/1.1");
        assert!(elapsed >= Duration::from_millis(40));
    }

    #[test]
    fn message_splitting_preserves_unicode_content_and_limit() {
        let text = "보고서🙂입니다. ".repeat(30);
        let chunks = split_message(&text, 40);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 40));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn message_splitting_keeps_code_fences_balanced_across_chunks() {
        let text = format!(
            "요약\n```rust\n{}```\n완료",
            "fn example() { println!(\"ok\"); }\n".repeat(20)
        );
        let chunks = split_message(&text, 64);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 64);
            assert_eq!(chunk.matches("```").count() % 2, 0, "{chunk}");
        }
        let reconstructed = chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| {
                let without_prefix = if index > 0 {
                    chunk.strip_prefix("```\n").expect("reopened code fence")
                } else {
                    chunk.as_str()
                };
                if index + 1 < chunks.len() {
                    without_prefix
                        .strip_suffix("\n```")
                        .expect("closed code fence")
                } else {
                    without_prefix
                }
            })
            .collect::<String>();
        assert_eq!(reconstructed, text);
    }

    #[test]
    fn windows_path_normalization_handles_extended_prefix_and_component_boundaries() {
        assert_eq!(
            normalize_windows_path(r"\\?\C:/Users/Moon/Repo/"),
            r"c:\users\moon\repo"
        );
        assert_ne!(
            normalize_windows_path(r"C:\Users\Moon\Repo-sibling"),
            normalize_windows_path(r"C:\Users\Moon\Repo")
        );
    }

    #[test]
    fn channel_and_dm_permissions_are_independent_and_ignore_channel_authors() {
        let channels = HashSet::from([10]);
        let dm_users = HashSet::from([20]);
        assert!(allowed_by_config(true, 10, 999, &channels, &dm_users));
        assert!(!allowed_by_config(true, 11, 20, &channels, &dm_users));
        assert!(allowed_by_config(false, 11, 20, &channels, &dm_users));
        assert!(!allowed_by_config(false, 10, 21, &channels, &dm_users));
    }

    #[test]
    fn recovered_outbox_uses_current_channel_or_dm_allowlist() {
        let channels = HashSet::from([10]);
        let users = HashSet::from([20]);
        assert!(outbox_destination_is_allowed(
            true, 10, None, &channels, &users
        ));
        assert!(!outbox_destination_is_allowed(
            true,
            20,
            Some(20),
            &channels,
            &users
        ));
        assert!(outbox_destination_is_allowed(
            false,
            99,
            Some(20),
            &channels,
            &users
        ));
        assert!(!outbox_destination_is_allowed(
            false, 99, None, &channels, &users
        ));
    }

    #[test]
    fn message_policy_rejects_bots_and_webhooks() {
        assert!(is_human_message(false, false));
        assert!(!is_human_message(true, false));
        assert!(!is_human_message(false, true));
        assert!(!is_human_message(true, true));
    }

    #[test]
    fn project_session_filter_uses_exact_cwd_host_and_session_ids() {
        let listing = json!({
            "threads": [
                {
                    "id": "session-a",
                    "cwd": "\\\\?\\C:/Work/Repo/",
                    "hostId": "host-a",
                    "title": "same title",
                    "status": "idle"
                },
                {
                    "id": "session-b",
                    "cwd": "c:\\work\\repo",
                    "hostId": "host-a",
                    "title": "same title",
                    "status": "inProgress"
                },
                {
                    "id": "other-host",
                    "cwd": "C:\\Work\\Repo",
                    "hostId": "host-b",
                    "title": "same title"
                },
                {
                    "id": "sibling",
                    "cwd": "C:\\Work\\Repository",
                    "hostId": "host-a"
                }
            ]
        });
        let sessions =
            project_sessions_from_listing(&listing, Path::new("C:\\Work\\Repo"), Some("host-a"))
                .expect("valid thread listing");
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["session-a", "session-b"]
        );
        assert_eq!(sessions[0].title, "same title");
        assert_eq!(sessions[1].title, "same title");
        assert_eq!(sessions[0].host_id.as_deref(), Some("host-a"));
        assert_eq!(sessions[1].status, "inProgress");
    }

    #[test]
    fn project_session_filter_rejects_incompatible_thread_summaries() {
        assert!(
            project_sessions_from_listing(
                &json!({ "notThreads": [] }),
                Path::new("C:\\Work\\Repo"),
                None,
            )
            .is_err()
        );
        assert!(
            project_sessions_from_listing(
                &json!({ "threads": [{ "cwd": "C:\\Work\\Repo" }] }),
                Path::new("C:\\Work\\Repo"),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn project_lookup_requires_the_exact_registered_root() {
        let projects = json!({
            "projects": [
                { "id": "sibling", "path": "C:\\Work\\Repository" },
                { "id": "match", "path": "\\\\?\\C:/Work/Repo/" }
            ]
        });
        assert_eq!(
            find_project_id(&projects, Path::new("C:\\Work\\Repo")),
            Some("match")
        );
        assert_eq!(
            find_project_id(&projects, Path::new("C:\\Work\\Repo-sibling")),
            None
        );
    }

    #[test]
    fn created_thread_parser_accepts_supported_shapes_only() {
        assert_eq!(
            find_created_thread_id(&json!({ "threadId": "thread-a" })),
            Some("thread-a")
        );
        assert_eq!(
            find_created_thread_id(&json!({ "thread": { "id": "thread-b" } })),
            Some("thread-b")
        );
        assert_eq!(
            find_created_thread_id(&json!({ "result": { "ok": true } })),
            None
        );
    }

    #[test]
    fn created_session_summary_works_before_history_listing_catches_up() {
        let session = created_session_summary(
            "created-thread".to_owned(),
            "  ",
            "First line\nsecond line",
            Some("local-host".to_owned()),
        );
        assert_eq!(session.id, "created-thread");
        assert_eq!(session.title, "First line");
        assert_eq!(session.status, "unknown");
        assert_eq!(session.host_id.as_deref(), Some("local-host"));
    }

    #[test]
    fn session_pages_keep_distinct_ids_and_navigation_boundaries() {
        let sessions = (1..=16)
            .map(|index| SessionSummary {
                id: format!("session-{index:02}"),
                title: "same title".to_owned(),
                status: "idle".to_owned(),
                host_id: Some("host-a".to_owned()),
            })
            .collect::<Vec<_>>();

        let first_page = sessions_page_text(&sessions, 1);
        assert!(first_page.contains("프로젝트 세션 16개 · 1/2페이지"));
        assert!(first_page.contains("session-01"));
        assert!(first_page.contains("session-15"));
        assert!(!first_page.contains("session-16"));
        assert!(first_page.contains("다음 페이지: `/sessions page:2`"));
        assert!(!first_page.contains("이전 페이지"));

        let second_page = sessions_page_text(&sessions, 2);
        assert!(second_page.contains("2/2페이지"));
        assert!(second_page.contains("session-16"));
        assert!(second_page.contains("이전 페이지: `/sessions page:1`"));
        assert!(!second_page.contains("다음 페이지"));

        assert!(sessions_page_text(&sessions, 3).contains("2페이지까지"));
        assert!(sessions_page_text(&sessions, 0).contains("1부터"));
    }

    #[test]
    fn delivery_summary_reports_each_file_without_exposing_its_local_path() {
        let summary = describe_delivery_items(&[
            DeliveryStatusItem {
                label: "report.png".to_owned(),
                status: "delivered".to_owned(),
            },
            DeliveryStatusItem {
                label: "draft.txt".to_owned(),
                status: "failed".to_owned(),
            },
            DeliveryStatusItem {
                label: "data.csv".to_owned(),
                status: "uncertain".to_owned(),
            },
        ]);
        assert!(summary.contains("report.png: 전달됨"));
        assert!(summary.contains("draft.txt: 실패"));
        assert!(summary.contains("data.csv: 확인 필요"));
        assert!(!summary.contains(r"C:\"));
    }

    #[tokio::test]
    async fn task_tracker_stops_accepting_and_waits_for_active_work() {
        let tracker = Arc::new(TaskTracker::new());
        let (release, wait) = tokio::sync::oneshot::channel();
        assert!(tracker.spawn(async move {
            let _ = wait.await;
        }));
        assert_eq!(tracker.active_tasks(), 1);
        assert!(!tracker.wait_for_drain(Duration::from_millis(5)).await);
        release.send(()).expect("release tracked task");
        assert!(tracker.wait_for_drain(Duration::from_secs(1)).await);
        tracker.stop_accepting();
        assert!(!tracker.spawn(async {}));
    }

    #[tokio::test]
    async fn task_tracker_drains_callbacks_entered_before_shutdown() {
        let tracker = Arc::new(TaskTracker::new());
        let callback_guard = tracker.enter().expect("accept Gateway callback");
        assert_eq!(tracker.active_tasks(), 1);

        tracker.stop_accepting();
        assert!(tracker.enter().is_none());
        assert!(!tracker.wait_for_drain(Duration::from_millis(5)).await);

        drop(callback_guard);
        assert!(tracker.wait_for_drain(Duration::from_secs(1)).await);
    }
}
