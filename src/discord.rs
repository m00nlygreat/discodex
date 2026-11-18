use anyhow::{Context as AnyhowContext, Result, anyhow, bail};
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};
use serenity::builder::{
    CreateActionRow, CreateAllowedMentions, CreateAutocompleteResponse, CreateButton,
    CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, EditInteractionResponse,
};
use serenity::client::{Client, Context, EventHandler};
use serenity::http::Http;
use serenity::model::Permissions;
use serenity::model::application::ButtonStyle;
use serenity::model::application::{
    Command, CommandDataOptionValue, CommandOptionType, ComponentInteraction, Interaction,
    ModalInteraction,
};
use serenity::model::channel::{Channel, Message};
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::ChannelId;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::{error, info, warn};

use crate::bridge::{BridgeService, Conversation, SubmitInput, sessions_page_text};
use crate::config::{AppConfig, ResolvedConfig};
use crate::store::{ThreadPreference, ThreadPreferencePatch};

const MAX_DISCORD_MESSAGE_CHARS: usize = 1_850;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
const INTERACTION_RESPONSE_BUDGET: Duration = Duration::from_millis(2_500);
const DISCORD_API_BASE_URL: &str = "https://discord.com/api/v10";
const PROJECT_CONFIRMATION_LIFETIME: Duration = Duration::from_secs(10 * 60);

pub async fn run(config: AppConfig, resolved: &ResolvedConfig) -> Result<()> {
    if config.discord.token.trim().is_empty() {
        bail!("discord.token is empty; fill in the token in the central config.toml");
    }
    if config.discord.allowed_channel_ids.is_empty()
        && config.discord.allowed_dm_user_ids.is_empty()
    {
        bail!("configure at least one allowed channel ID or DM user ID before running");
    }
    let allowed_channels = parse_id_set(&config.discord.allowed_channel_ids, "channel")?;
    let allowed_dm_users = parse_id_set(&config.discord.allowed_dm_user_ids, "DM user")?;
    if !resolved.project_root.is_dir() {
        bail!(
            "project root does not exist: {}",
            resolved.project_root.display()
        );
    }
    #[cfg(windows)]
    let _process_lock = crate::process_lock::acquire(&resolved.data_dir)?;
    let store = crate::store::BridgeStore::open(
        &resolved.data_dir.join("state.sqlite"),
        &resolved.project_root,
        "",
    )
    .await?;
    let http = Arc::new(Http::new(&config.discord.token));
    let service = Arc::new(BridgeService::new(
        config.clone(),
        resolved.clone(),
        store,
        http.clone(),
    )?);
    let supervisor_service = Arc::clone(&service);
    let supervisor = tokio::spawn(async move {
        supervisor_service.run_supervisor().await;
    });
    let interaction_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(INTERACTION_RESPONSE_BUDGET)
        .build()
        .context("could not initialize the Discord interaction API client")?;
    let handler = Handler {
        service: Arc::clone(&service),
        interaction_client,
        allowed_channels,
        allowed_dm_users,
        pending_projects: Arc::new(ProjectConfirmations::default()),
    };
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;
    let mut client = Client::builder(config.discord.token.clone(), intents)
        .event_handler(handler)
        .await
        .context("could not initialize the Discord Gateway client")?;
    let shard_manager = Arc::clone(&client.shard_manager);
    info!("starting Discord Gateway; App Server connection is supervised independently");
    let result = tokio::select! {
        result=client.start()=>result.context("Discord Gateway stopped"),
        signal=tokio::signal::ctrl_c()=>{signal.context("could not listen for shutdown signal")?;service.stop_accepting_callbacks();shard_manager.shutdown_all().await;Ok(())}
    };
    service.stop_accepting_callbacks();
    if !service
        .drain_callbacks(Duration::from_secs(
            config.behavior.shutdown_drain_seconds.min(20),
        ))
        .await
    {
        warn!("timed out while draining active Discord callbacks");
    }
    service.shutdown().await;
    supervisor.abort();
    result
}

pub(crate) async fn cleanup_attachment_cache(
    store: &crate::store::BridgeStore,
    resolved: &ResolvedConfig,
) -> Result<()> {
    let cache = resolved.data_dir.join("attachments");
    let expired = store.expired_attachment_paths(30).await?;
    let removed = crate::files::cleanup_expired_cached_paths(&cache, &expired).await?;
    let _ = store.forget_attachment_paths(removed).await?;
    let referenced = store.cached_attachment_paths().await?;
    let _ = crate::files::cleanup_unreferenced_cached_paths(&cache, &referenced).await?;
    Ok(())
}

pub async fn doctor_read_only(config: &AppConfig, resolved: &ResolvedConfig) -> Result<String> {
    doctor_read_only_at(config, resolved, DISCORD_API_BASE_URL).await
}

async fn doctor_read_only_at(
    config: &AppConfig,
    resolved: &ResolvedConfig,
    api_base_url: &str,
) -> Result<String> {
    if config.discord.token.trim().is_empty() {
        bail!("Discord token is not configured");
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()?;
    let bot = get_discord_json(&client, &config.discord.token, api_base_url, "users/@me").await?;
    let bot_id = bot
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Discord did not return the bot identity"))?;
    let mut checked = 0usize;
    for id in &config.discord.allowed_channel_ids {
        let channel = get_discord_json(
            &client,
            &config.discord.token,
            api_base_url,
            &format!("channels/{id}"),
        )
        .await?;
        let kind = channel
            .get("type")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        if kind == 1 || kind == 3 {
            continue;
        }
        if !matches!(kind, 0 | 5) {
            bail!("configured guild channel {id} is not a text or announcement channel");
        }
        let guild_id = channel
            .get("guild_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("an allowed channel is not a guild channel"))?;
        let member = get_discord_json(
            &client,
            &config.discord.token,
            api_base_url,
            &format!("guilds/{guild_id}/members/{bot_id}"),
        )
        .await?;
        let roles = get_discord_json(
            &client,
            &config.discord.token,
            api_base_url,
            &format!("guilds/{guild_id}/roles"),
        )
        .await?;
        if !can_create_and_send_work_thread(&channel, &member, &roles, guild_id, bot_id) {
            bail!(
                "bot does not have view, send, public thread creation, and thread send permissions for configured Discord channel {id}"
            );
        }
        checked += 1;
    }
    let _ = resolved;
    Ok(format!(
        "bot authenticated; read-only channel permission checks passed for {checked} guild channel(s); {} DM recipient(s) configured",
        config.discord.allowed_dm_user_ids.len()
    ))
}

async fn get_discord_json(
    client: &reqwest::Client,
    token: &str,
    api_base_url: &str,
    path: &str,
) -> Result<Value> {
    let response = client
        .get(format!("{}/{path}", api_base_url.trim_end_matches('/')))
        .header(AUTHORIZATION, format!("Bot {token}"))
        .send()
        .await
        .map_err(|_| anyhow!("Discord GET request failed"))?;
    if !response.status().is_success() {
        bail!(
            "Discord GET request returned HTTP {}",
            response.status().as_u16()
        );
    }
    response
        .json()
        .await
        .map_err(|_| anyhow!("Discord GET response was not valid JSON"))
}

fn effective_channel_permissions(
    channel: &Value,
    member: &Value,
    roles: &Value,
    guild_id: &str,
    bot_id: &str,
) -> Option<u64> {
    let roles = roles.as_array()?;
    let member_roles = member
        .get("roles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<HashSet<_>>();
    let mut permissions = 0u64;
    for role in roles {
        let Some(id) = role.get("id").and_then(Value::as_str) else {
            continue;
        };
        if id == guild_id || member_roles.contains(id) {
            permissions |= parse_permission(role.get("permissions"));
        }
    }
    const ADMINISTRATOR: u64 = 1 << 3;
    if permissions & ADMINISTRATOR != 0 {
        return Some(u64::MAX);
    }
    let overwrites = channel
        .get("permission_overwrites")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    apply_overwrite(
        &mut permissions,
        overwrites.iter().find(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(guild_id)
                && entry.get("type").and_then(Value::as_u64) == Some(0)
        }),
    );
    let mut role_allow = 0u64;
    let mut role_deny = 0u64;
    for overwrite in &overwrites {
        if overwrite.get("type").and_then(Value::as_u64) == Some(0)
            && overwrite
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| member_roles.contains(id))
        {
            role_allow |= parse_permission(overwrite.get("allow"));
            role_deny |= parse_permission(overwrite.get("deny"));
        }
    }
    permissions = (permissions & !role_deny) | role_allow;
    apply_overwrite(
        &mut permissions,
        overwrites.iter().find(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(bot_id)
                && entry.get("type").and_then(Value::as_u64) == Some(1)
        }),
    );
    Some(permissions)
}

fn can_create_and_send_work_thread(
    channel: &Value,
    member: &Value,
    roles: &Value,
    guild_id: &str,
    bot_id: &str,
) -> bool {
    const VIEW_CHANNEL: u64 = 1 << 10;
    const SEND_MESSAGES: u64 = 1 << 11;
    const CREATE_PUBLIC_THREADS: u64 = 1 << 35;
    const SEND_MESSAGES_IN_THREADS: u64 = 1 << 38;
    let required = VIEW_CHANNEL | SEND_MESSAGES | CREATE_PUBLIC_THREADS | SEND_MESSAGES_IN_THREADS;
    effective_channel_permissions(channel, member, roles, guild_id, bot_id)
        .is_some_and(|permissions| permissions & required == required)
}

fn apply_overwrite(permissions: &mut u64, overwrite: Option<&Value>) {
    if let Some(overwrite) = overwrite {
        let allow = parse_permission(overwrite.get("allow"));
        let deny = parse_permission(overwrite.get("deny"));
        *permissions = (*permissions & !deny) | allow;
    }
}

fn parse_permission(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_str)
        .and_then(|value| value.parse().ok())
        .or_else(|| value.and_then(Value::as_u64))
        .unwrap_or(0)
}

#[derive(Clone)]
struct Handler {
    service: Arc<BridgeService>,
    interaction_client: reqwest::Client,
    allowed_channels: HashSet<u64>,
    allowed_dm_users: HashSet<u64>,
    pending_projects: Arc<ProjectConfirmations>,
}

#[derive(Clone)]
struct PendingProject {
    author_id: u64,
    channel_id: u64,
    is_guild: bool,
    path: std::path::PathBuf,
    project_version: i64,
    expires_at: Instant,
    claimed: bool,
}

#[derive(Default)]
struct ProjectConfirmations {
    pending: Mutex<HashMap<String, PendingProject>>,
}

enum ConfirmationDecision {
    Create(PendingProject),
    Cancelled,
    Expired,
    Unauthorized,
    AlreadyProcessing,
}

impl ProjectConfirmations {
    async fn insert(&self, pending: PendingProject) -> String {
        let mut items = self.pending.lock().await;
        loop {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            if let std::collections::hash_map::Entry::Vacant(slot) = items.entry(nonce.clone()) {
                slot.insert(pending);
                return nonce;
            }
        }
    }

    async fn decide(
        &self,
        nonce: &str,
        action: &str,
        author_id: u64,
        channel_id: u64,
        is_guild: bool,
    ) -> ConfirmationDecision {
        let mut items = self.pending.lock().await;
        let Some(pending) = items.get_mut(nonce) else {
            return ConfirmationDecision::Expired;
        };
        if pending.expires_at <= Instant::now() {
            items.remove(nonce);
            return ConfirmationDecision::Expired;
        }
        if pending.author_id != author_id
            || pending.channel_id != channel_id
            || pending.is_guild != is_guild
        {
            return ConfirmationDecision::Unauthorized;
        }
        if action == "cancel" {
            items.remove(nonce);
            return ConfirmationDecision::Cancelled;
        }
        if pending.claimed {
            return ConfirmationDecision::AlreadyProcessing;
        }
        pending.claimed = true;
        ConfirmationDecision::Create(pending.clone())
    }

    async fn finish(&self, nonce: &str) {
        self.pending.lock().await.remove(nonce);
    }

    async fn release(&self, nonce: &str) {
        if let Some(pending) = self.pending.lock().await.get_mut(nonce) {
            pending.claimed = false;
        }
    }
}

impl Handler {
    fn conversation(&self, channel_id: u64, author_id: u64, is_guild: bool) -> Conversation {
        let kind = if is_guild { "guild" } else { "dm" };
        let key = if is_guild {
            format!("guild/{channel_id}")
        } else {
            format!("dm/{channel_id}/{author_id}")
        };
        Conversation {
            key,
            channel_id,
            author_id,
            kind: kind.to_owned(),
        }
    }

    fn allowed(&self, channel_id: u64, author_id: u64, is_guild: bool) -> bool {
        is_allowed(
            channel_id,
            author_id,
            is_guild,
            &self.allowed_channels,
            &self.allowed_dm_users,
        )
    }

    async fn handle_message(&self, ctx: &Context, message: Message) {
        if message.author.bot || message.webhook_id.is_some() {
            return;
        }
        let is_guild = message.guild_id.is_some();
        let input_channel_id = message.channel_id.get();
        let author_id = message.author.id.get();
        let thread_binding = if is_guild {
            match self.service.discord_thread_binding(input_channel_id).await {
                Ok(binding) => binding,
                Err(error) => {
                    warn!("could not resolve Discord work thread: {error:#}");
                    None
                }
            }
        } else {
            None
        };
        let conversation = if let Some(binding) = &thread_binding {
            let Ok(parent_channel_id) = binding.parent_channel_id.parse::<u64>() else {
                return;
            };
            Conversation {
                key: binding.conversation_key.clone(),
                channel_id: parent_channel_id,
                author_id,
                kind: "guild".into(),
            }
        } else {
            self.conversation(input_channel_id, author_id, is_guild)
        };
        if !self.allowed(conversation.channel_id, author_id, is_guild)
            || message.content.trim().is_empty() && message.attachments.is_empty()
        {
            return;
        }
        let attachments = message
            .attachments
            .iter()
            .map(|attachment| crate::files::RemoteAttachment {
                url: attachment.url.clone(),
                filename: attachment.filename.clone(),
                size: u64::from(attachment.size),
                content_type: attachment.content_type.clone(),
            })
            .collect();
        let event_key = format!("message:{}", message.id.get());
        let input = SubmitInput {
            event_key: event_key.clone(),
            conversation,
            body: message.content,
            attachments,
            explicit_thread_id: thread_binding
                .as_ref()
                .map(|binding| binding.app_thread_id.clone()),
            new_session_title: None,
            input_kind: if thread_binding.is_some() {
                "thread_message".into()
            } else {
                "message".into()
            },
            expected_project_version: None,
        };
        let result = if let Some(binding) = thread_binding {
            self.service
                .submit_thread_message(input, input_channel_id, binding.turn_id)
                .await
        } else {
            self.service.submit(input).await
        };
        if let Err(error) = self
            .service
            .sync_submitted_request_reaction(&event_key)
            .await
        {
            warn!("could not synchronize Discord request reaction: {error:#}");
        }
        match result {
            Ok(_) => {}
            Err(error) => {
                warn!("Discord message request failed: {error:#}");
                let _ = safe_message(
                    &ctx.http,
                    message.channel_id,
                    &format!("요청을 처리하지 못했습니다: {}", error),
                )
                .await;
            }
        }
    }

    async fn handle_command(
        &self,
        ctx: &Context,
        command: serenity::model::application::CommandInteraction,
    ) {
        let interaction_deadline = Instant::now() + INTERACTION_RESPONSE_BUDGET;
        let channel = command.channel_id;
        let guild = command.guild_id.is_some();
        let author = command.user.id.get();
        if !self.allowed(channel.get(), author, guild) {
            let _ = command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("허용된 Discord 대화에서만 사용할 수 있습니다.")
                            .ephemeral(true)
                            .allowed_mentions(CreateAllowedMentions::new()),
                    ),
                )
                .await;
            return;
        }
        let conversation = self.conversation(channel.get(), author, guild);
        if command.data.name == "project" && guild && !command_is_admin(&command) {
            let _ = command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("서버에서는 Discord Administrator 권한이 있어야 프로젝트를 바꿀 수 있습니다.")
                            .ephemeral(true)
                            .allowed_mentions(CreateAllowedMentions::new()),
                    ),
                )
                .await;
            return;
        }
        match command.data.name.as_str() {
            "new" => {
                match self.service.project_snapshot(&conversation).await {
                    Ok(project) => {
                        self.open_modal(
                            &command,
                            new_session_modal(project.project_version),
                            interaction_deadline,
                        )
                        .await
                    }
                    Err(error) => {
                        warn!("could not resolve conversation project: {error:#}");
                        self.respond_ephemeral_callback(
                            command.id.get(),
                            &command.token,
                            "대화 프로젝트를 확인하지 못했습니다.",
                            interaction_deadline,
                        )
                        .await;
                    }
                }
                return;
            }
            "use" | "send" => {
                let snapshot = match timeout(
                    Duration::from_millis(1_200),
                    self.service.sessions_for_modal(&conversation),
                )
                .await
                {
                    Ok(Ok(snapshot)) => snapshot,
                    Err(error) => {
                        warn!("could not read conversation sessions for modal: {error}");
                        self.respond_ephemeral_callback(
                            command.id.get(),
                            &command.token,
                            "세션 목록 조회 시간이 초과됐습니다.",
                            interaction_deadline,
                        )
                        .await;
                        return;
                    }
                    Ok(Err(error)) => {
                        warn!("could not list conversation sessions for modal: {error:#}");
                        self.respond_ephemeral_callback(
                            command.id.get(),
                            &command.token,
                            "세션 목록을 불러오지 못했습니다.",
                            interaction_deadline,
                        )
                        .await;
                        return;
                    }
                };
                let (sessions, project_version, refresh_stale_cache) = snapshot;
                if refresh_stale_cache {
                    let service = Arc::clone(&self.service);
                    let conversation = conversation.clone();
                    tokio::spawn(async move {
                        if let Err(error) = service.list_sessions_for(&conversation).await {
                            warn!("could not refresh conversation session cache: {error:#}");
                        }
                    });
                }
                if !sessions
                    .iter()
                    .any(|session| session.id.chars().count() <= 100)
                {
                    self.respond_ephemeral_callback(
                        command.id.get(),
                        &command.token,
                        "사용할 수 있는 세션이 없습니다. 먼저 `/new`로 세션을 만들어 주세요.",
                        interaction_deadline,
                    )
                    .await;
                    return;
                }
                let modal = if command.data.name == "use" {
                    use_session_modal(&sessions, project_version)
                } else {
                    send_message_modal(&sessions, project_version)
                };
                self.open_modal(&command, modal, interaction_deadline).await;
                return;
            }
            "file" => {
                match self.service.project_snapshot(&conversation).await {
                    Ok(project) => {
                        self.open_modal(
                            &command,
                            send_file_modal(project.project_version),
                            interaction_deadline,
                        )
                        .await
                    }
                    Err(error) => {
                        warn!("could not resolve project for file modal: {error:#}");
                        self.respond_ephemeral_callback(
                            command.id.get(),
                            &command.token,
                            "대화 프로젝트를 확인하지 못했습니다.",
                            interaction_deadline,
                        )
                        .await;
                    }
                }
                return;
            }
            "project" => {
                match command
                    .data
                    .options
                    .first()
                    .map(|option| option.name.as_str())
                {
                    Some("set") => match self.service.project_snapshot(&conversation).await {
                        Ok(project) => {
                            self.open_modal(
                                &command,
                                project_set_modal(
                                    project.project_version,
                                    &project.project_root.to_string_lossy(),
                                ),
                                interaction_deadline,
                            )
                            .await
                        }
                        Err(error) => {
                            warn!("could not resolve project for project modal: {error:#}");
                            self.respond_ephemeral_callback(
                                command.id.get(),
                                &command.token,
                                "대화 프로젝트를 확인하지 못했습니다.",
                                interaction_deadline,
                            )
                            .await;
                        }
                    },
                    Some("reset") => {
                        if let Err(error) = defer_ephemeral(ctx, &command).await {
                            warn!("could not defer project reset command: {error}");
                            return;
                        }
                        let result = async {
                            let project = self.service.project_snapshot(&conversation).await?;
                            self.service
                                .assign_project(
                                    &conversation,
                                    self.service.resolved_project_root(),
                                    project.project_version,
                                    false,
                                )
                                .await
                        }
                        .await;
                        let text = match result {
                            Ok(crate::bridge::ProjectAssignment::Selected(path)) => format!(
                                "이 대화를 기본 프로젝트로 되돌렸습니다: `{}`",
                                path.display()
                            ),
                            Ok(crate::bridge::ProjectAssignment::Unchanged(path)) => {
                                format!("이미 기본 프로젝트를 사용 중입니다: `{}`", path.display())
                            }
                            Ok(crate::bridge::ProjectAssignment::NeedsConfirmation(path)) => {
                                format!(
                                    "기본 프로젝트 경로를 찾을 수 없습니다: `{}`",
                                    path.display()
                                )
                            }
                            Err(error) => format!("프로젝트를 되돌리지 못했습니다: {error}"),
                        };
                        let _ = edit_deferred(ctx, &command, &text).await;
                    }
                    _ => {
                        self.respond_ephemeral_callback(
                            command.id.get(),
                            &command.token,
                            "`/project set` 또는 `/project reset`을 사용하세요.",
                            interaction_deadline,
                        )
                        .await
                    }
                }
                return;
            }
            _ => {}
        }
        if let Err(error) = defer_ephemeral(ctx, &command).await {
            warn!("could not defer Discord command: {error}");
            return;
        }
        let result: Result<String> = match command.data.name.as_str() {
            "sessions" => {
                let page = integer_option(&command, "page").unwrap_or(1).max(1) as usize;
                self.service
                    .list_sessions_for(&conversation)
                    .await
                    .map(|sessions| sessions_page_text(&sessions, page))
            }
            "status" => self.service.status_text(&conversation).await,
            _ => Err(anyhow!("unknown slash command")),
        };
        let text = match result {
            Ok(text) => text,
            Err(error) => {
                warn!("Discord slash command failed: {error:#}");
                format!("요청을 처리하지 못했습니다: {}", error)
            }
        };
        let _ = edit_deferred(ctx, &command, &text).await;
    }

    async fn handle_modal_submit(&self, ctx: &Context, modal: ModalInteraction) {
        let channel = modal.channel_id;
        let guild = modal.guild_id.is_some();
        let author = modal.user.id.get();
        let (modal_kind, project_version) = parse_versioned_custom_id(&modal.data.custom_id);
        if !self.allowed(channel.get(), author, guild) {
            self.respond_ephemeral_modal(
                ctx,
                &modal,
                "허용된 Discord 대화에서만 사용할 수 있습니다.",
            )
            .await;
            return;
        }
        if modal_kind == "project-set" && guild && !modal_is_admin(&modal) {
            self.respond_ephemeral_modal(
                ctx,
                &modal,
                "서버에서는 Discord Administrator 권한이 있어야 프로젝트를 바꿀 수 있습니다.",
            )
            .await;
            return;
        }
        if let Err(error) = defer_ephemeral_modal(ctx, &modal).await {
            warn!("could not defer Discord modal submission: {error}");
            return;
        }

        let conversation = self.conversation(channel.get(), author, guild);
        if modal_kind == "project-set" {
            let result = async {
                let version = project_version.ok_or_else(|| anyhow!("이 프로젝트 모달이 오래됐습니다. `/project set`을 다시 실행하세요."))?;
                let requested = modal_text_value(&modal, "path").unwrap_or_default().trim();
                if requested.is_empty() {
                    bail!("절대 경로를 입력하세요.");
                }
                let path = std::path::PathBuf::from(requested);
                match self.service.assign_project(&conversation, &path, version, false).await? {
                    crate::bridge::ProjectAssignment::Selected(path) => {
                        edit_deferred_modal(ctx, &modal, &format!("이 대화의 프로젝트를 지정했습니다: `{}`", path.display())).await?;
                    }
                    crate::bridge::ProjectAssignment::Unchanged(path) => {
                        edit_deferred_modal(ctx, &modal, &format!("이미 이 프로젝트를 사용 중입니다: `{}`", path.display())).await?;
                    }
                    crate::bridge::ProjectAssignment::NeedsConfirmation(path) => {
                        let nonce = self.pending_projects.insert(PendingProject {
                            author_id: author,
                            channel_id: channel.get(),
                            is_guild: guild,
                            path: path.clone(),
                            project_version: version,
                            expires_at: Instant::now() + PROJECT_CONFIRMATION_LIFETIME,
                            claimed: false,
                        }).await;
                        edit_deferred_modal_with_components(
                            ctx,
                            &modal,
                            &format!("다음 폴더를 만들고 이 대화의 프로젝트로 지정할까요?\n`{}`\n확인은 10분 동안 유효합니다.", path.display()),
                            project_confirmation_buttons(&nonce),
                        ).await?;
                    }
                }
                Ok::<(), anyhow::Error>(())
            }.await;
            if let Err(error) = result {
                warn!("project path selection failed: {error:#}");
                let _ = edit_deferred_modal(
                    ctx,
                    &modal,
                    &format!("프로젝트를 바꾸지 못했습니다: {error}"),
                )
                .await;
            }
            return;
        }

        let result: Result<String> = match modal_kind.as_str() {
            "new" => {
                let version = project_version
                    .ok_or_else(|| anyhow!("이 `/new` 모달이 오래됐습니다. 다시 실행하세요."));
                let version = match version {
                    Ok(version) => version,
                    Err(error) => {
                        let _ = edit_deferred_modal(ctx, &modal, &error.to_string()).await;
                        return;
                    }
                };
                let prompt = modal_text_value(&modal, "prompt").unwrap_or_default();
                let title = modal_text_value(&modal, "title")
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let patch = modal_preference_patch(&modal);
                let has_patch = !patch.is_empty();
                self.service
                    .submit_with_preferences(
                        SubmitInput {
                            event_key: format!("modal:{}", modal.id.get()),
                            conversation: conversation.clone(),
                            body: prompt.to_owned(),
                            attachments: Vec::new(),
                            explicit_thread_id: None,
                            new_session_title: Some(title),
                            input_kind: "new".into(),
                            expected_project_version: Some(version),
                        },
                        patch,
                    )
                    .await
                    .map(|text| {
                        if has_patch {
                            format!("{text} 모델/추론 깊이 설정은 첫 입력부터 적용됩니다.")
                        } else {
                            text
                        }
                    })
            }
            "use" => {
                let Some(version) = project_version else {
                    let _ = edit_deferred_modal(
                        ctx,
                        &modal,
                        "이 `/use` 모달이 오래됐습니다. 다시 실행하세요.",
                    )
                    .await;
                    return;
                };
                if let Some(session_reference) = modal_selected_value(&modal, "session_id")
                    .or_else(|| modal_text_value(&modal, "session_reference_fallback"))
                    .map(str::trim)
                    .filter(|reference| !reference.is_empty())
                    .map(ToOwned::to_owned)
                {
                    let patch = modal_preference_patch(&modal);
                    let has_patch = !patch.is_empty();
                    match self
                        .service
                        .resolve_session_reference(&conversation, &session_reference, version)
                        .await
                    {
                        Ok(session) => {
                            let label = session.display_label();
                            self.service
                                .select_session_with_preferences_at_version(
                                    &conversation,
                                    &session.id,
                                    patch,
                                    Some(version),
                                )
                                .await
                                .map(|_| {
                                    let updated = if has_patch {
                                        " 모델/추론 깊이 설정은 다음 새 턴부터 적용됩니다."
                                    } else {
                                        ""
                                    };
                                    format!(
                                        "이 대화의 기본 세션을 **{label}**로 선택했습니다.{updated}"
                                    )
                                })
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    Err(anyhow!("모달에서 세션을 선택하세요."))
                }
            }
            "send" => {
                let Some(version) = project_version else {
                    let _ = edit_deferred_modal(
                        ctx,
                        &modal,
                        "이 `/send` 모달이 오래됐습니다. 다시 실행하세요.",
                    )
                    .await;
                    return;
                };
                let prompt = modal_text_value(&modal, "prompt").unwrap_or_default();
                if let Some(session_reference) = modal_selected_value(&modal, "session_id")
                    .or_else(|| modal_text_value(&modal, "session_reference_fallback"))
                    .map(str::trim)
                    .filter(|reference| !reference.is_empty())
                    .map(ToOwned::to_owned)
                {
                    let patch = modal_preference_patch(&modal);
                    let has_patch = !patch.is_empty();
                    match self
                        .service
                        .resolve_session_reference(&conversation, &session_reference, version)
                        .await
                    {
                        Ok(session) => {
                            self.service
                                .submit_with_preferences(
                                    SubmitInput {
                                        event_key: format!("modal:{}", modal.id.get()),
                                        conversation: conversation.clone(),
                                        body: prompt.to_owned(),
                                        attachments: Vec::new(),
                                        explicit_thread_id: Some(session.id),
                                        new_session_title: None,
                                        input_kind: "send".into(),
                                        expected_project_version: Some(version),
                                    },
                                    patch,
                                )
                                .await
                                .map(|text| {
                                    if has_patch {
                                        if text.contains("대기열에 추가했습니다") {
                                            format!("{text} 지정한 모델/추론 설정은 이 요청이 실행될 때 적용됩니다.")
                                        } else {
                                            format!("{text} 모델/추론 설정은 이 입력이 전송될 때 적용됩니다.")
                                        }
                                    } else {
                                        text
                                    }
                                })
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    Err(anyhow!("모달에서 대상 세션을 선택하세요."))
                }
            }
            "file" => {
                let Some(version) = project_version else {
                    let _ = edit_deferred_modal(
                        ctx,
                        &modal,
                        "이 `/file` 모달이 오래됐습니다. 다시 실행하세요.",
                    )
                    .await;
                    return;
                };
                let requested = modal_text_value(&modal, "path").unwrap_or_default();
                self.send_file(
                    ctx,
                    &conversation,
                    version,
                    modal.channel_id,
                    format!("modal:{}", modal.id.get()),
                    requested,
                )
                .await
            }
            _ => Err(anyhow!("unknown Discord modal")),
        };
        if result.is_ok()
            && matches!(modal_kind.as_str(), "new" | "send")
            && result
                .as_ref()
                .is_ok_and(|text| !text.contains("대기열에 추가했습니다"))
        {
            if let Err(error) = modal.delete_response(&ctx.http).await {
                warn!("could not remove successful Discord request acknowledgement: {error}");
            }
            return;
        }
        let text = match result {
            Ok(text) => text,
            Err(error) => {
                warn!("Discord modal submission failed: {error:#}");
                format!("요청을 처리하지 못했습니다: {}", error)
            }
        };
        let _ = edit_deferred_modal(ctx, &modal, &text).await;
    }

    async fn send_file(
        &self,
        ctx: &Context,
        conversation: &Conversation,
        project_version: i64,
        channel_id: ChannelId,
        event_key: String,
        requested: &str,
    ) -> Result<String> {
        if requested.trim().is_empty() {
            bail!("파일 경로를 입력하세요.");
        }
        let (path, inserted) = self
            .service
            .begin_file_delivery(
                conversation,
                project_version,
                event_key.clone(),
                requested,
                channel_id.get(),
            )
            .await?;
        if !inserted {
            return Ok("이 `/file` 요청은 이미 처리됐습니다.".into());
        }
        let attachment = match crate::files::prepare_local_file(&path).await {
            Ok(file) => file,
            Err(error) => {
                self.service
                    .file_delivery_state(event_key, "failed", None)
                    .await?;
                return Err(error);
            }
        };
        self.service
            .file_delivery_state(event_key.clone(), "sending", None)
            .await?;
        match crate::files::send_prepared_file(&ctx.http, channel_id, attachment).await {
            Ok(message_id) => {
                match self
                    .service
                    .file_delivery_state(event_key, "delivered", Some(message_id))
                    .await
                {
                    Ok(()) => Ok(format!("파일을 첨부했습니다: `{}`", path.display())),
                    Err(error) => {
                        warn!(
                            "Discord file was uploaded but its delivery record could not be saved: {error:#}"
                        );
                        Ok(format!(
                            "파일을 Discord에 첨부했습니다: `{}`. 전달 기록 저장에 실패해 상태를 확인해야 합니다. 중복 방지를 위해 자동 재전송하지 않았습니다.",
                            path.display()
                        ))
                    }
                }
            }
            Err(_error) => {
                self.service
                    .file_delivery_state(event_key, "uncertain", None)
                    .await?;
                Err(anyhow!(
                    "파일 전송 결과가 불확실합니다. 자동 재전송하지 않았습니다."
                ))
            }
        }
    }

    async fn handle_component(&self, ctx: &Context, component: ComponentInteraction) {
        let Some((action, nonce)) = parse_project_button_id(&component.data.custom_id) else {
            return;
        };
        let channel = component.channel_id;
        let guild = component.guild_id.is_some();
        let author = component.user.id.get();
        if !self.allowed(channel.get(), author, guild) {
            respond_component_ephemeral(
                ctx,
                &component,
                "허용된 Discord 대화에서만 사용할 수 있습니다.",
            )
            .await;
            return;
        }
        if guild && !component_is_admin(&component) {
            respond_component_ephemeral(
                ctx,
                &component,
                "서버에서는 Discord Administrator 권한이 있어야 프로젝트를 바꿀 수 있습니다.",
            )
            .await;
            return;
        }

        let pending = match self
            .pending_projects
            .decide(nonce, action, author, channel.get(), guild)
            .await
        {
            ConfirmationDecision::Create(pending) => pending,
            ConfirmationDecision::Cancelled => {
                self.update_component_message(
                    ctx,
                    &component,
                    "폴더 생성과 프로젝트 변경을 취소했습니다.",
                )
                .await;
                return;
            }
            ConfirmationDecision::Expired => {
                self.update_component_message(
                    ctx,
                    &component,
                    "이 확인 요청은 만료됐거나 봇이 재시작되어 무효입니다. `/project set`을 다시 실행하세요.",
                )
                .await;
                return;
            }
            ConfirmationDecision::Unauthorized => {
                respond_component_ephemeral(
                    ctx,
                    &component,
                    "이 확인 버튼을 만든 사용자만 사용할 수 있습니다.",
                )
                .await;
                return;
            }
            ConfirmationDecision::AlreadyProcessing => {
                respond_component_ephemeral(
                    ctx,
                    &component,
                    "이 프로젝트 변경은 이미 처리 중입니다.",
                )
                .await;
                return;
            }
        };

        let conversation = self.conversation(channel.get(), author, guild);
        match self
            .service
            .assign_project(&conversation, &pending.path, pending.project_version, true)
            .await
        {
            Ok(crate::bridge::ProjectAssignment::Selected(path)) => {
                self.pending_projects.finish(nonce).await;
                self.update_component_message(
                    ctx,
                    &component,
                    &format!(
                        "폴더를 만들고 이 대화의 프로젝트로 지정했습니다: `{}`",
                        path.display()
                    ),
                )
                .await;
            }
            Ok(crate::bridge::ProjectAssignment::Unchanged(path)) => {
                self.pending_projects.finish(nonce).await;
                self.update_component_message(
                    ctx,
                    &component,
                    &format!("이미 이 프로젝트를 사용 중입니다: `{}`", path.display()),
                )
                .await;
            }
            Ok(crate::bridge::ProjectAssignment::NeedsConfirmation(_)) => {
                self.release_project_claim(nonce).await;
                respond_component_ephemeral(
                    ctx,
                    &component,
                    "프로젝트 경로가 여전히 존재하지 않습니다. 다시 시도하거나 취소하세요.",
                )
                .await;
            }
            Err(error) => {
                self.release_project_claim(nonce).await;
                respond_component_ephemeral(
                    ctx,
                    &component,
                    &format!("프로젝트를 바꾸지 못했습니다: {error}. 선택은 유지했습니다. 이미 만들어진 폴더는 남아 있을 수 있습니다."),
                )
                .await;
            }
        }
    }

    async fn release_project_claim(&self, nonce: &str) {
        self.pending_projects.release(nonce).await;
    }

    async fn update_component_message(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
        content: &str,
    ) {
        let result = component
            .create_response(
                &ctx.http,
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .content(limit_message(content))
                        .components(Vec::new())
                        .allowed_mentions(CreateAllowedMentions::new()),
                ),
            )
            .await;
        if let Err(error) = result {
            warn!("could not update project confirmation message: {error}");
        }
    }

    async fn open_modal(
        &self,
        command: &serenity::model::application::CommandInteraction,
        modal: Value,
        deadline: Instant,
    ) {
        let callback = json!({"type": 9, "data": modal});
        if let Err(error) = self
            .post_interaction_callback(command.id.get(), &command.token, &callback, deadline)
            .await
        {
            warn!("could not open Discord modal: {error}");
        }
    }

    async fn post_interaction_callback(
        &self,
        interaction_id: u64,
        token: &str,
        payload: &Value,
        deadline: Instant,
    ) -> Result<()> {
        let url = format!("{DISCORD_API_BASE_URL}/interactions/{interaction_id}/{token}/callback");
        let started = Instant::now();
        let mut attempts = 0;
        let response = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "Discord interaction response deadline elapsed after {attempts} callback attempt(s)"
                );
            }
            attempts += 1;
            match self
                .interaction_client
                .post(&url)
                .timeout(remaining)
                .json(payload)
                .send()
                .await
            {
                Ok(response) => break response,
                Err(error) => {
                    let kind = if error.is_timeout() {
                        "timeout"
                    } else if error.is_connect() {
                        "connect"
                    } else {
                        "request"
                    };
                    // A connection failure happens before Discord can receive the
                    // callback. Retrying that case is safe; timeouts and other
                    // request errors may have an ambiguous delivery outcome.
                    if error.is_connect()
                        && attempts == 1
                        && deadline.saturating_duration_since(Instant::now())
                            > Duration::from_millis(100)
                    {
                        warn!(
                            "Discord interaction callback connection failed before delivery; retrying once"
                        );
                        continue;
                    }
                    bail!(
                        "Discord interaction callback request failed (kind={kind}, attempts={attempts}, elapsed_ms={})",
                        started.elapsed().as_millis()
                    );
                }
            }
        };
        if !response.status().is_success() {
            bail!(
                "Discord interaction callback returned HTTP {}",
                response.status().as_u16()
            );
        }
        Ok(())
    }

    async fn respond_ephemeral_callback(
        &self,
        interaction_id: u64,
        token: &str,
        content: &str,
        deadline: Instant,
    ) {
        let payload = json!({
            "type": 4,
            "data": {
                "content": content,
                "flags": 64,
                "allowed_mentions": {"parse": []},
            },
        });
        if let Err(error) = self
            .post_interaction_callback(interaction_id, token, &payload, deadline)
            .await
        {
            warn!("could not respond to Discord interaction: {error}");
        }
    }

    async fn respond_ephemeral_modal(
        &self,
        ctx: &Context,
        modal: &ModalInteraction,
        content: &str,
    ) {
        let _ = modal
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(content)
                        .ephemeral(true)
                        .allowed_mentions(CreateAllowedMentions::new()),
                ),
            )
            .await;
    }
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let Some(_guard) = self.service.begin_callback() else {
            return;
        };
        info!("connected to Discord as {}", ready.user.name);
        if let Err(error) = register_commands(&ctx, &self.allowed_channels).await {
            error!("could not register Discord commands: {error}");
        }
        self.service.flush_outbox().await;
    }

    async fn message(&self, ctx: Context, message: Message) {
        let Some(_guard) = self.service.begin_callback() else {
            return;
        };
        self.handle_message(&ctx, message).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Some(_guard) = self.service.begin_callback() else {
            return;
        };
        match interaction {
            Interaction::Command(command) => self.handle_command(&ctx, command).await,
            Interaction::Autocomplete(command) => {
                let _ = command
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Autocomplete(CreateAutocompleteResponse::new()),
                    )
                    .await;
            }
            Interaction::Modal(modal) => self.handle_modal_submit(&ctx, modal).await,
            Interaction::Component(component) => self.handle_component(&ctx, component).await,
            _ => {}
        }
    }
}

async fn register_commands(ctx: &Context, allowed_channels: &HashSet<u64>) -> Result<()> {
    let registered_count = replace_global_commands(&ctx.http, slash_command_definitions()).await?;
    info!(
        "replaced global Discord application commands with {} discodex commands",
        registered_count
    );
    clear_allowed_guild_commands(ctx, allowed_channels).await;
    Ok(())
}

async fn replace_global_commands(http: &Http, commands: Vec<CreateCommand>) -> Result<usize> {
    let registered = Command::set_global_commands(http, commands)
        .await
        .context("could not replace the Discord application's global commands")?;
    Ok(registered.len())
}

fn slash_command_definitions() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("sessions")
            .description("현재 프로젝트의 Codex 세션을 페이지별로 나열합니다")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "page",
                    "목록 페이지 번호 (기본 1)",
                )
                .required(false),
            ),
        CreateCommand::new("use")
            .description("세션을 선택해 이 대화의 기본값으로 설정하는 폼을 엽니다"),
        CreateCommand::new("new").description("새 세션 입력 폼을 엽니다"),
        CreateCommand::new("send").description("세션을 선택해 메시지 입력 폼을 엽니다"),
        CreateCommand::new("status")
            .description("이 Discord 대화의 세션과 최근 요청 상태를 봅니다"),
        CreateCommand::new("file").description("파일 경로 입력 폼을 엽니다"),
        CreateCommand::new("project")
            .description("이 Discord 대화의 Codex 프로젝트를 지정합니다")
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "set",
                "프로젝트 절대 경로를 지정합니다",
            ))
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "reset",
                "기본 프로젝트로 되돌립니다",
            )),
    ]
}

fn new_session_modal(project_version: i64) -> Value {
    json!({
        "custom_id": format!("new:{project_version}"),
        "title": "새 Codex 세션",
        "components": [
            text_input_field("세션 제목 (선택)", "title", 1, 100, "비워 두면 Codex가 제목을 정합니다.", false),
            text_input_field("첫 메시지", "prompt", 2, 4000, "Codex에 전달할 작업을 적어 주세요.", true),
            text_input_field("모델 (선택)", "model", 1, 100, "비우면 기본값, default는 프로젝트 기본값", false),
            text_input_field("추론 깊이 (선택)", "reasoning_effort", 1, 40, "예: low, medium, high, xhigh 또는 default", false),
        ],
    })
}

fn use_session_modal(sessions: &[crate::bridge::SessionSummary], project_version: i64) -> Value {
    json!({
        "custom_id": format!("use:{project_version}"),
        "title": "기본 세션 선택",
        "components": [
            session_select_field("세션", sessions),
            text_input_field("세션 제목 / preview (목록 밖인 경우)", "session_reference_fallback", 1, 100, "제목이나 preview로 찾으세요. ID는 보조 입력입니다.", false),
            text_input_field("모델 (선택)", "model", 1, 100, "비우면 유지, default는 프로젝트 기본값", false),
            text_input_field("추론 깊이 (선택)", "reasoning_effort", 1, 40, "예: low, medium, high, xhigh 또는 default", false),
        ],
    })
}

fn send_message_modal(sessions: &[crate::bridge::SessionSummary], project_version: i64) -> Value {
    json!({
        "custom_id": format!("send:{project_version}"),
        "title": "세션에 메시지 보내기",
        "components": [
            session_select_field("대상 세션", sessions),
            text_input_field("세션 제목 / preview (목록 밖인 경우)", "session_reference_fallback", 1, 100, "제목이나 preview로 찾으세요. ID는 보조 입력입니다.", false),
            text_input_field("메시지", "prompt", 2, 4000, "Codex에 전달할 메시지를 적어 주세요.", true),
            text_input_field("모델 (선택)", "model", 1, 100, "비우면 유지, default는 프로젝트 기본값", false),
            text_input_field("추론 깊이 (선택)", "reasoning_effort", 1, 40, "예: low, medium, high, xhigh 또는 default", false),
        ],
    })
}

fn send_file_modal(project_version: i64) -> Value {
    json!({
        "custom_id": format!("file:{project_version}"),
        "title": "파일 첨부",
        "components": [
            text_input_field("파일 경로", "path", 1, 4000, "상대 경로는 프로젝트 기준, 절대 경로도 사용할 수 있습니다.", true),
        ],
    })
}

fn project_set_modal(project_version: i64, project_path: &str) -> Value {
    json!({
        "custom_id": format!("project-set:{project_version}"),
        "title": "프로젝트 지정",
        "components": [
            text_input_field_with_value(
                "절대 경로",
                "path",
                1,
                4000,
                "예: C:\\Users\\Moon\\projects\\my-project",
                true,
                project_path,
            ),
        ],
    })
}

fn project_confirmation_buttons(nonce: &str) -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(format!("project-create:{nonce}"))
            .label("폴더 생성")
            .style(ButtonStyle::Success),
        CreateButton::new(format!("project-cancel:{nonce}"))
            .label("취소")
            .style(ButtonStyle::Secondary),
    ])]
}

fn text_input_field(
    label: &str,
    custom_id: &str,
    style: u8,
    max_length: u16,
    placeholder: &str,
    required: bool,
) -> Value {
    json!({
        "type": 18,
        "label": label,
        "component": {
            "type": 4,
            "custom_id": custom_id,
            "style": style,
            "max_length": max_length,
            "placeholder": placeholder,
            "required": required,
        },
    })
}

fn text_input_field_with_value(
    label: &str,
    custom_id: &str,
    style: u8,
    max_length: u16,
    placeholder: &str,
    required: bool,
    value: &str,
) -> Value {
    let mut field = text_input_field(label, custom_id, style, max_length, placeholder, required);
    field["component"]["value"] = Value::String(value.to_owned());
    field
}

fn session_select_field(label: &str, sessions: &[crate::bridge::SessionSummary]) -> Value {
    let options: Vec<_> = sessions
        .iter()
        .filter(|session| session.id.chars().count() <= 100)
        .take(25)
        .map(|session| {
            json!({
                "label": session_choice_label(session.display_title()),
                "value": session.id,
                "description": session_choice_description(session),
            })
        })
        .collect();
    json!({
        "type": 18,
        "label": label,
        "component": {
            "type": 3,
            "custom_id": "session_id",
            "placeholder": "세션을 선택하세요",
            "options": options,
            "min_values": 0,
            "max_values": 1,
            "required": false,
        },
    })
}

fn session_choice_label(title: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        "(제목 없음)".to_owned()
    } else {
        title.chars().take(100).collect()
    }
}

fn session_choice_description(session: &crate::bridge::SessionSummary) -> String {
    let preview = session.preview.trim();
    let description = if !preview.is_empty()
        && preview.to_lowercase() != session.display_title().trim().to_lowercase()
    {
        format!("{preview} · {}", session.status)
    } else {
        session.status.clone()
    };
    description.chars().take(100).collect()
}

async fn clear_allowed_guild_commands(ctx: &Context, allowed_channels: &HashSet<u64>) {
    let mut guild_ids = HashSet::new();
    for channel in allowed_channels {
        if let Ok(Ok(Channel::Guild(channel))) = timeout(
            COMMAND_TIMEOUT,
            ChannelId::new(*channel).to_channel(&ctx.http),
        )
        .await
        {
            guild_ids.insert(channel.guild_id);
        }
    }
    for guild in guild_ids {
        if timeout(COMMAND_TIMEOUT, guild.set_commands(&ctx.http, Vec::new()))
            .await
            .is_err()
        {
            warn!("timed out while clearing guild-scoped commands");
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

fn is_allowed(
    channel_id: u64,
    author_id: u64,
    is_guild: bool,
    allowed_channels: &HashSet<u64>,
    allowed_dm_users: &HashSet<u64>,
) -> bool {
    if is_guild {
        allowed_channels.contains(&channel_id)
    } else {
        allowed_dm_users.contains(&author_id)
    }
}

fn modal_component<'a>(modal: &'a ModalInteraction, custom_id: &str) -> Option<&'a Value> {
    let components = modal.data.raw_components.as_array()?;
    for wrapper in components {
        if wrapper.get("type").and_then(Value::as_u64) == Some(18) {
            if let Some(component) = wrapper.get("component")
                && component.get("custom_id").and_then(Value::as_str) == Some(custom_id)
            {
                return Some(component);
            }
        } else if wrapper.get("type").and_then(Value::as_u64) == Some(1)
            && let Some(nested) = wrapper.get("components").and_then(Value::as_array)
            && let Some(component) = nested.iter().find(|component| {
                component.get("custom_id").and_then(Value::as_str) == Some(custom_id)
            })
        {
            return Some(component);
        }
    }
    None
}

fn modal_text_value<'a>(modal: &'a ModalInteraction, custom_id: &str) -> Option<&'a str> {
    modal_component(modal, custom_id)?
        .get("value")
        .and_then(Value::as_str)
}

fn modal_selected_value<'a>(modal: &'a ModalInteraction, custom_id: &str) -> Option<&'a str> {
    modal_component(modal, custom_id)?
        .get("values")?
        .as_array()?
        .first()?
        .as_str()
}

fn parse_versioned_custom_id(custom_id: &str) -> (String, Option<i64>) {
    if let Some((kind, version)) = custom_id.split_once(':') {
        return (kind.to_owned(), version.parse::<i64>().ok());
    }
    (custom_id.to_owned(), None)
}

fn parse_project_button_id(custom_id: &str) -> Option<(&str, &str)> {
    let (prefix, nonce) = custom_id.split_once(':')?;
    let action = match prefix {
        "project-create" => "create",
        "project-cancel" => "cancel",
        _ => return None,
    };
    (!nonce.is_empty()).then_some((action, nonce))
}

fn command_is_admin(command: &serenity::model::application::CommandInteraction) -> bool {
    has_administrator_permission(
        command
            .member
            .as_ref()
            .and_then(|member| member.permissions),
    )
}

fn modal_is_admin(modal: &ModalInteraction) -> bool {
    has_administrator_permission(modal.member.as_ref().and_then(|member| member.permissions))
}

fn component_is_admin(component: &ComponentInteraction) -> bool {
    has_administrator_permission(
        component
            .member
            .as_ref()
            .and_then(|member| member.permissions),
    )
}

fn has_administrator_permission(permissions: Option<Permissions>) -> bool {
    permissions.is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
}

fn modal_preference_patch(modal: &ModalInteraction) -> ThreadPreferencePatch {
    let preference = |name| {
        modal_text_value(modal, name).and_then(|value| {
            let value = value.trim();
            if value.is_empty() {
                None
            } else if value.eq_ignore_ascii_case("default") {
                Some(ThreadPreference::ProjectDefault)
            } else {
                Some(ThreadPreference::Value(value.to_owned()))
            }
        })
    };
    ThreadPreferencePatch {
        model: preference("model"),
        reasoning_effort: preference("reasoning_effort"),
    }
}

fn integer_option(
    command: &serenity::model::application::CommandInteraction,
    name: &str,
) -> Option<i64> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::Integer(value) => Some(*value),
            _ => None,
        })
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
        .context("could not defer a Discord slash command")
}

async fn defer_ephemeral_modal(ctx: &Context, modal: &ModalInteraction) -> Result<()> {
    modal
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new()
                    .allowed_mentions(CreateAllowedMentions::new())
                    .ephemeral(true),
            ),
        )
        .await
        .context("could not defer a Discord modal submission")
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
                .content(limit_message(content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not edit the deferred Discord response")
}

async fn edit_deferred_modal(ctx: &Context, modal: &ModalInteraction, content: &str) -> Result<()> {
    modal
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(limit_message(content))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not edit the deferred modal response")
}

async fn edit_deferred_modal_with_components(
    ctx: &Context,
    modal: &ModalInteraction,
    content: &str,
    components: Vec<CreateActionRow>,
) -> Result<()> {
    modal
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(limit_message(content))
                .components(components)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
        .map(|_| ())
        .context("could not show folder creation confirmation")
}

async fn respond_component_ephemeral(
    ctx: &Context,
    component: &ComponentInteraction,
    content: &str,
) {
    let _ = component
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(limit_message(content))
                    .ephemeral(true)
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await;
}

async fn safe_message(http: &Http, channel: ChannelId, content: &str) -> Result<()> {
    let chunks = split_message(content, MAX_DISCORD_MESSAGE_CHARS);
    for chunk in chunks {
        channel
            .send_message(
                http,
                serenity::builder::CreateMessage::new()
                    .content(chunk)
                    .allowed_mentions(CreateAllowedMentions::new()),
            )
            .await
            .context("could not send a Discord message")?;
    }
    Ok(())
}

fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }
    let mut result = Vec::new();
    let mut remaining = text;
    while !remaining.is_empty() {
        let end = remaining
            .char_indices()
            .nth(max_chars)
            .map(|(index, _)| index)
            .unwrap_or(remaining.len());
        let piece = &remaining[..end];
        let split = piece
            .rfind('\n')
            .filter(|index| *index > max_chars / 2)
            .map(|index| index + 1)
            .unwrap_or(end);
        result.push(remaining[..split].to_owned());
        remaining = &remaining[split..];
    }
    result
}

fn limit_message(value: &str) -> String {
    value.chars().take(1_900).collect()
}

#[cfg(test)]
mod http_tests {
    use super::{doctor_read_only_at, replace_global_commands, slash_command_definitions};
    use crate::config::{
        AppConfig, AppServerConfig, BehaviorConfig, DiscordConfig, ResolvedConfig,
    };
    use serenity::http::HttpBuilder;
    use serenity::model::id::ApplicationId;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn doctor_uses_replaceable_http_boundary_and_redacts_token_on_error() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Discord API");
        let address = listener.local_addr().expect("mock API address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept doctor request");
            let mut request = Vec::new();
            loop {
                let mut buffer = [0u8; 1024];
                let count = stream.read(&mut buffer).await.expect("read HTTP request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = "{}";
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write mock response");
            String::from_utf8_lossy(&request).into_owned()
        });

        let token = "sentinel-secret";
        let config = AppConfig {
            schema_version: crate::config::SCHEMA_VERSION,
            default_project_root: "C:\\synthetic-project".into(),
            discord: DiscordConfig {
                token: token.to_owned(),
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
        let project_root = PathBuf::from("C:\\synthetic-project");
        let resolved = ResolvedConfig {
            project_root: project_root.clone(),
            data_dir: project_root.join(".discodex"),
            codex_executable: project_root.join("codex.exe"),
            codex_home: project_root.join(".codex"),
            socket_path: None,
            model: None,
        };
        let api_base = format!("http://{address}/api/v10");

        let error = doctor_read_only_at(&config, &resolved, &api_base)
            .await
            .expect_err("mock Discord API should reject the token");
        assert_eq!(error.to_string(), "Discord GET request returned HTTP 401");
        assert!(!format!("{error:#}").contains(token));

        let request = timeout(Duration::from_secs(1), server)
            .await
            .expect("mock HTTP server timeout")
            .expect("mock HTTP server task");
        assert!(request.starts_with("GET /api/v10/users/@me HTTP/1.1"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bot sentinel-secret")
        );
    }

    #[tokio::test]
    async fn command_registration_uses_discord_http_contract_and_redacts_failures() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Discord API");
        let address = listener.local_addr().expect("mock API address");
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, reason, body) in [
                (200, "OK", "[]"),
                (
                    401,
                    "Unauthorized",
                    r#"{"message":"invalid token","code":0}"#,
                ),
            ] {
                let (mut stream, _) = listener
                    .accept()
                    .await
                    .expect("accept command registration request");
                let mut request = Vec::new();
                let header_end = loop {
                    let mut buffer = [0u8; 1024];
                    let count = stream.read(&mut buffer).await.expect("read HTTP request");
                    assert_ne!(count, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break index + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().expect("valid content length"))
                    })
                    .unwrap_or(0);
                while request.len() < header_end + content_length {
                    let mut buffer = [0u8; 1024];
                    let count = stream.read(&mut buffer).await.expect("read HTTP body");
                    assert_ne!(count, 0, "request body ended early");
                    request.extend_from_slice(&buffer[..count]);
                }
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write mock command response");
                requests.push(String::from_utf8_lossy(&request).into_owned());
            }
            requests
        });

        let token = "sentinel-command-token";
        let http = HttpBuilder::new(token)
            .application_id(ApplicationId::new(123))
            .proxy(format!("http://{address}"))
            .ratelimiter_disabled(true)
            .build();
        assert_eq!(
            replace_global_commands(&http, slash_command_definitions())
                .await
                .expect("mock registration succeeds"),
            0
        );
        let error = replace_global_commands(&http, slash_command_definitions())
            .await
            .expect_err("mock registration rejects the second request");
        assert!(error.to_string().contains("could not replace"));
        assert!(!format!("{error:#}").contains(token));

        let requests = timeout(Duration::from_secs(2), server)
            .await
            .expect("mock HTTP server timeout")
            .expect("mock HTTP server task");
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert!(request.starts_with("PUT /api/v10/applications/123/commands HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bot sentinel-command-token")
            );
        }
        let body = requests[0]
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .expect("command registration body");
        let commands: serde_json::Value = serde_json::from_str(body).expect("command JSON");
        let names = commands
            .as_array()
            .expect("command list")
            .iter()
            .filter_map(|command| command.get("name").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "sessions", "use", "new", "send", "status", "file", "project"
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConfirmationDecision, CreateAllowedMentions, PendingProject, ProjectConfirmations,
        can_create_and_send_work_thread, has_administrator_permission, is_allowed, parse_id_set,
        parse_versioned_custom_id, session_choice_description, session_choice_label,
        slash_command_definitions, split_message, use_session_modal,
    };
    use serde_json::json;
    use serenity::model::Permissions;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn registers_the_seven_existing_commands_in_order() {
        let names = slash_command_definitions()
            .into_iter()
            .map(|command| {
                serde_json::to_value(command)
                    .expect("serialize command")
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .expect("command name")
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "sessions", "use", "new", "send", "status", "file", "project"
            ]
        );
    }

    #[test]
    fn channel_and_dm_allowlists_use_their_own_identifiers() {
        let channels = HashSet::from([10]);
        let users = HashSet::from([20]);
        assert!(is_allowed(10, 99, true, &channels, &users));
        assert!(!is_allowed(11, 20, true, &channels, &users));
        assert!(is_allowed(99, 20, false, &channels, &users));
        assert!(!is_allowed(10, 21, false, &channels, &users));
    }

    #[test]
    fn parses_only_unsigned_discord_ids() {
        assert_eq!(
            parse_id_set(&["10".into(), "20".into()], "channel").unwrap(),
            HashSet::from([10, 20])
        );
        assert!(parse_id_set(&["not-an-id".into()], "channel").is_err());
    }

    #[test]
    fn splits_unicode_text_at_character_boundaries_and_keeps_all_content() {
        let value = "🙂é漢字\n".repeat(12);
        let chunks = split_message(&value, 9);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 9));
        assert_eq!(chunks.concat(), value);
    }

    #[test]
    fn session_modal_shows_title_and_preview_while_id_stays_only_in_value() {
        let session = crate::bridge::SessionSummary {
            id: "internal-thread-id".into(),
            title: "Planning notes".into(),
            preview: "Draft the quarterly plan".into(),
            status: "idle".into(),
        };
        let modal = use_session_modal(std::slice::from_ref(&session), 7);
        let option = &modal["components"][0]["component"]["options"][0];
        assert_eq!(option["label"], "Planning notes");
        assert_eq!(option["value"], "internal-thread-id");
        assert_eq!(option["description"], "Draft the quarterly plan · idle");
        assert!(!option["label"].as_str().unwrap().contains(&session.id));
        assert!(
            !option["description"]
                .as_str()
                .unwrap()
                .contains(&session.id)
        );

        let fallback = &modal["components"][1];
        assert!(
            fallback["label"]
                .as_str()
                .unwrap()
                .contains("제목 / preview")
        );
        assert!(
            fallback["component"]["placeholder"]
                .as_str()
                .unwrap()
                .contains("ID는 보조")
        );
        assert_eq!(
            session_choice_label(session.display_title()),
            "Planning notes"
        );
        assert_eq!(
            session_choice_description(&session),
            "Draft the quarterly plan · idle"
        );
    }

    #[test]
    fn default_allowed_mentions_disables_every_mention_kind() {
        let value =
            serde_json::to_value(CreateAllowedMentions::new()).expect("serialize allowed mentions");
        assert_eq!(value, json!({"parse": [], "users": [], "roles": []}));
    }

    #[test]
    fn project_admin_gate_requires_the_administrator_bit() {
        assert!(!has_administrator_permission(None));
        assert!(!has_administrator_permission(Some(
            Permissions::VIEW_CHANNEL
        )));
        assert!(has_administrator_permission(Some(
            Permissions::ADMINISTRATOR
        )));
    }

    #[test]
    fn doctor_work_thread_permission_check_applies_bot_overwrites() {
        const VIEW_CHANNEL: u64 = 1 << 10;
        const SEND_MESSAGES: u64 = 1 << 11;
        const CREATE_PUBLIC_THREADS: u64 = 1 << 35;
        const SEND_MESSAGES_IN_THREADS: u64 = 1 << 38;
        let channel = json!({"permission_overwrites": []});
        let member = json!({"roles": ["bot-role"]});
        let roles = json!([
            {"id": "guild-id", "permissions": VIEW_CHANNEL.to_string()},
            {
                "id": "bot-role",
                "permissions": (SEND_MESSAGES | CREATE_PUBLIC_THREADS | SEND_MESSAGES_IN_THREADS).to_string()
            }
        ]);
        assert!(can_create_and_send_work_thread(
            &channel, &member, &roles, "guild-id", "bot-id"
        ));

        let denied_channel = json!({
            "permission_overwrites": [{
                "id": "bot-id",
                "type": 1,
                "allow": "0",
                "deny": SEND_MESSAGES_IN_THREADS.to_string()
            }]
        });
        assert!(!can_create_and_send_work_thread(
            &denied_channel,
            &member,
            &roles,
            "guild-id",
            "bot-id"
        ));
    }

    #[test]
    fn modal_custom_ids_keep_the_project_change_number() {
        assert_eq!(
            parse_versioned_custom_id("project-set:12"),
            ("project-set".into(), Some(12))
        );
        assert_eq!(parse_versioned_custom_id("file:bad"), ("file".into(), None));
    }

    #[tokio::test]
    async fn folder_confirmation_checks_owner_expiry_cancel_and_duplicate_clicks() {
        let confirmations = ProjectConfirmations::default();
        let nonce = confirmations
            .insert(PendingProject {
                author_id: 11,
                channel_id: 22,
                is_guild: true,
                path: PathBuf::from("C:\\synthetic\\new-project"),
                project_version: 3,
                expires_at: Instant::now() + Duration::from_secs(30),
                claimed: false,
            })
            .await;
        assert!(matches!(
            confirmations.decide(&nonce, "create", 12, 22, true).await,
            ConfirmationDecision::Unauthorized
        ));
        assert!(matches!(
            confirmations.decide(&nonce, "create", 11, 22, true).await,
            ConfirmationDecision::Create(_)
        ));
        assert!(matches!(
            confirmations.decide(&nonce, "create", 11, 22, true).await,
            ConfirmationDecision::AlreadyProcessing
        ));
        confirmations.release(&nonce).await;
        assert!(matches!(
            confirmations.decide(&nonce, "create", 11, 22, true).await,
            ConfirmationDecision::Create(_)
        ));
        confirmations.finish(&nonce).await;
        assert!(matches!(
            confirmations.decide(&nonce, "create", 11, 22, true).await,
            ConfirmationDecision::Expired
        ));

        let cancel_nonce = confirmations
            .insert(PendingProject {
                author_id: 11,
                channel_id: 22,
                is_guild: true,
                path: PathBuf::from("C:\\synthetic\\cancelled"),
                project_version: 4,
                expires_at: Instant::now() + Duration::from_secs(30),
                claimed: false,
            })
            .await;
        assert!(matches!(
            confirmations
                .decide(&cancel_nonce, "cancel", 11, 22, true)
                .await,
            ConfirmationDecision::Cancelled
        ));

        let expired_nonce = confirmations
            .insert(PendingProject {
                author_id: 11,
                channel_id: 22,
                is_guild: true,
                path: PathBuf::from("C:\\synthetic\\expired"),
                project_version: 5,
                expires_at: Instant::now() - Duration::from_secs(1),
                claimed: false,
            })
            .await;
        assert!(matches!(
            confirmations
                .decide(&expired_nonce, "create", 11, 22, true)
                .await,
            ConfirmationDecision::Expired
        ));

        let restart_nonce = confirmations
            .insert(PendingProject {
                author_id: 11,
                channel_id: 22,
                is_guild: true,
                path: PathBuf::from("C:\\synthetic\\restart-invalidates"),
                project_version: 6,
                expires_at: Instant::now() + Duration::from_secs(30),
                claimed: false,
            })
            .await;
        let restarted = ProjectConfirmations::default();
        assert!(matches!(
            restarted
                .decide(&restart_nonce, "create", 11, 22, true)
                .await,
            ConfirmationDecision::Expired
        ));
    }
}
