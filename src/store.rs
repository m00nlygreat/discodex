use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone)]
pub struct BridgeStore {
    connection: Arc<Mutex<Connection>>,
}

#[derive(Clone, Debug)]
pub struct OutboxDraft {
    pub kind: String,
    pub payload: String,
}

#[derive(Clone, Debug)]
pub struct OutboxEntry {
    pub id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub channel_id: String,
    pub kind: String,
    pub payload: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryStatusItem {
    pub label: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestRequestStatus {
    pub status: String,
    pub thread_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RecoverableRequest {
    pub request_id: u64,
    pub channel_id: u64,
    pub author_id: u64,
    pub is_guild: bool,
    pub thread_id: String,
    pub prompt: String,
    pub baseline: i64,
    pub observed_turn_id: Option<String>,
    pub observed_input_item_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySessionOwnership {
    Ready,
    HeldByAnotherChannel,
    RequestNoLongerRecoverable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterruptedRequestRecovery {
    pub failed_before_app_send: usize,
    pub uncertain_session_creations: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct RequestOrigin {
    pub channel_id: u64,
    pub author_id: u64,
    pub is_guild: bool,
}

impl BridgeStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("could not create state directory {}", parent.display())
            })?;
        }

        let mut connection = Connection::open(path)
            .with_context(|| format!("could not open bridge state database {}", path.display()))?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .context("could not configure bridge database timeout")?;
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE IF NOT EXISTS conversation_sessions (
                     channel_id TEXT PRIMARY KEY,
                     thread_id TEXT NOT NULL,
                     updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE TABLE IF NOT EXISTS requests (
                     discord_message_id TEXT PRIMARY KEY,
                     channel_id TEXT NOT NULL,
                     author_id TEXT NOT NULL,
                     prompt TEXT NOT NULL,
                     thread_id TEXT,
                     status TEXT NOT NULL,
                     observation_prompt TEXT,
                     baseline_ordinal INTEGER,
                     observed_turn_id TEXT,
                     observed_input_item_id TEXT,
                     app_tools_call_id TEXT,
                     app_tools_caller_turn_id TEXT,
                     is_guild INTEGER NOT NULL DEFAULT 1,
                     received_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                     updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE INDEX IF NOT EXISTS requests_channel_received
                     ON requests(channel_id, received_at DESC);
                 CREATE TABLE IF NOT EXISTS request_attachments (
                     discord_message_id TEXT NOT NULL,
                     filename TEXT NOT NULL,
                     local_path TEXT NOT NULL,
                     content_type TEXT,
                     byte_size INTEGER NOT NULL CHECK(byte_size >= 0),
                     PRIMARY KEY(discord_message_id, local_path),
                     FOREIGN KEY(discord_message_id)
                         REFERENCES requests(discord_message_id) ON DELETE CASCADE
                 );
                 CREATE TABLE IF NOT EXISTS session_owners (
                     thread_id TEXT PRIMARY KEY,
                     channel_id TEXT NOT NULL,
                     active_requests INTEGER NOT NULL CHECK(active_requests > 0),
                     updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE TABLE IF NOT EXISTS delivered_turns (
                     thread_id TEXT NOT NULL,
                     turn_id TEXT NOT NULL,
                     channel_id TEXT NOT NULL,
                     delivered_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                     PRIMARY KEY(thread_id, turn_id)
                 );
                 CREATE TABLE IF NOT EXISTS delivery_outbox (
                     delivery_id TEXT PRIMARY KEY,
                     thread_id TEXT NOT NULL,
                     turn_id TEXT NOT NULL,
                     channel_id TEXT NOT NULL,
                     sequence INTEGER NOT NULL,
                     source_item_id TEXT,
                     kind TEXT NOT NULL CHECK(kind IN ('text', 'file')),
                     payload TEXT NOT NULL,
                     status TEXT NOT NULL CHECK(status IN ('pending', 'sending', 'delivered', 'failed', 'uncertain')),
                     discord_message_id TEXT,
                     last_error TEXT,
                     created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                     updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                     UNIQUE(thread_id, turn_id, sequence)
                 );
                 CREATE INDEX IF NOT EXISTS delivery_outbox_pending
                     ON delivery_outbox(status, created_at);
                 CREATE INDEX IF NOT EXISTS delivery_outbox_channel
                     ON delivery_outbox(channel_id, created_at DESC);
                 CREATE UNIQUE INDEX IF NOT EXISTS delivery_outbox_source
                     ON delivery_outbox(thread_id, turn_id, source_item_id);
                 CREATE TABLE IF NOT EXISTS requested_file_deliveries (
                     interaction_id TEXT PRIMARY KEY,
                     channel_id TEXT NOT NULL,
                     author_id TEXT NOT NULL,
                     file_path TEXT NOT NULL,
                     filename TEXT NOT NULL,
                     status TEXT NOT NULL CHECK(status IN ('pending', 'sending', 'delivered', 'failed', 'uncertain')),
                     discord_message_id TEXT,
                     last_error TEXT,
                     created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                     updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE INDEX IF NOT EXISTS requested_file_deliveries_channel
                     ON requested_file_deliveries(channel_id, created_at DESC);",
            )
            .context("could not initialize bridge state schema")?;

        ensure_outbox_failed_status(&mut connection)?;
        suppress_pending_terminal_successors(&connection)
            .context("could not suppress result chunks after an unresolved earlier chunk")?;

        for definition in [
            "observation_prompt TEXT",
            "baseline_ordinal INTEGER",
            "observed_turn_id TEXT",
            "observed_input_item_id TEXT",
            "app_tools_call_id TEXT",
            "app_tools_caller_turn_id TEXT",
            "is_guild INTEGER NOT NULL DEFAULT 1",
        ] {
            ensure_request_column(&connection, definition)?;
        }

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    pub async fn selected_session(&self, channel_id: u64) -> Result<Option<String>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            connection
                .query_row(
                    "SELECT thread_id FROM conversation_sessions WHERE channel_id = ?1",
                    [channel_id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .context("could not read the conversation's selected session")
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_selected_session(&self, channel_id: u64, thread_id: String) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            connection
                .execute(
                    "INSERT INTO conversation_sessions(channel_id, thread_id, updated_at)
                     VALUES (?1, ?2, CURRENT_TIMESTAMP)
                     ON CONFLICT(channel_id) DO UPDATE SET
                         thread_id = excluded.thread_id,
                         updated_at = CURRENT_TIMESTAMP",
                    params![channel_id.to_string(), thread_id],
                )
                .context("could not save the conversation's selected session")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn record_received(
        &self,
        message_id: u64,
        origin: RequestOrigin,
        prompt: String,
        thread_id: Option<String>,
        status: &'static str,
    ) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let inserted = connection
                .execute(
                    "INSERT OR IGNORE INTO requests(
                         discord_message_id, channel_id, author_id, prompt, thread_id, status, is_guild
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        message_id.to_string(),
                        origin.channel_id.to_string(),
                        origin.author_id.to_string(),
                        prompt,
                        thread_id,
                        status,
                        origin.is_guild,
                    ],
                )
                .context("could not record the incoming Discord request")?;
            Ok(inserted == 1)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_request_status(
        &self,
        message_id: u64,
        status: &'static str,
        thread_id: Option<String>,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requests SET status = ?2,
                         thread_id = COALESCE(?3, thread_id),
                         updated_at = CURRENT_TIMESTAMP
                     WHERE discord_message_id = ?1",
                    params![message_id.to_string(), status, thread_id],
                )
                .context("could not update the Discord request state")?;
            if changed != 1 {
                bail!("Discord request is missing while updating its state");
            }
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_observation_state(
        &self,
        message_id: u64,
        thread_id: String,
        prompt: String,
        baseline: i64,
        status: &'static str,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requests SET thread_id = ?2, observation_prompt = ?3,
                         baseline_ordinal = ?4, status = ?5, updated_at = CURRENT_TIMESTAMP
                     WHERE discord_message_id = ?1",
                    params![message_id.to_string(), thread_id, prompt, baseline, status],
                )
                .context("could not persist the App Tools observation cursor")?;
            if changed != 1 {
                bail!("Discord request is missing while saving its App Tools observation cursor");
            }
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_app_tools_call_trace(
        &self,
        message_id: u64,
        call_id: String,
        caller_turn_id: String,
        expected_status: &'static str,
        sent_status: &'static str,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requests SET app_tools_call_id = ?2,
                         app_tools_caller_turn_id = ?3, status = ?4,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE discord_message_id = ?1 AND app_tools_call_id IS NULL
                       AND status = ?5",
                    params![
                        message_id.to_string(),
                        call_id,
                        caller_turn_id,
                        sent_status,
                        expected_status
                    ],
                )
                .context("could not persist the App Tools call trace")?;
            if changed != 1 {
                bail!("request is missing, in the wrong pre-send state, or already has an App Tools call trace");
            }
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_observed_turn(&self, message_id: u64, turn_id: String) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requests SET observed_turn_id = ?2,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE discord_message_id = ?1 AND observed_turn_id IS NULL",
                    params![message_id.to_string(), turn_id],
                )
                .context("could not persist the observed Codex turn ID")?;
            if changed == 1 {
                return Ok(());
            }
            let persisted: Option<String> = connection
                .query_row(
                    "SELECT observed_turn_id FROM requests WHERE discord_message_id = ?1",
                    [message_id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .context("could not confirm the observed Codex turn ID")?;
            if persisted.as_deref() == Some(turn_id.as_str()) {
                Ok(())
            } else {
                bail!("request is missing or has a conflicting observed Codex turn ID")
            }
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn set_observed_input(&self, message_id: u64, item_id: String) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requests SET observed_input_item_id = ?2,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE discord_message_id = ?1 AND observed_input_item_id IS NULL",
                    params![message_id.to_string(), item_id],
                )
                .context("could not persist the observed App Tools input item")?;
            if changed == 1 {
                return Ok(());
            }
            let persisted: Option<String> = connection
                .query_row(
                    "SELECT observed_input_item_id FROM requests WHERE discord_message_id = ?1",
                    [message_id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .context("could not confirm the observed App Tools input item")?;
            if persisted.as_deref() == Some(item_id.as_str()) {
                Ok(())
            } else {
                bail!("request is missing or has a conflicting observed App Tools input item")
            }
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn recoverable_requests(&self) -> Result<Vec<RecoverableRequest>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let mut statement = connection
                .prepare(
                    "SELECT discord_message_id, channel_id, author_id, is_guild, thread_id,
                            observation_prompt, baseline_ordinal, observed_turn_id,
                            observed_input_item_id
                     FROM requests
                     WHERE status IN ('sending', 'observing', 'observing_timeout', 'correlation_ambiguous', 'uncertain')
                       AND thread_id IS NOT NULL
                       AND observation_prompt IS NOT NULL
                       AND baseline_ordinal IS NOT NULL
                     ORDER BY received_at, discord_message_id",
                )
                .context("could not prepare request recovery lookup")?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, bool>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                    ))
                })
                .context("could not read recoverable requests")?;
            rows.map(|row| {
                let (
                    request_id,
                    channel_id,
                    author_id,
                    is_guild,
                    thread_id,
                    prompt,
                    baseline,
                    observed_turn_id,
                    observed_input_item_id,
                ) = row.context("invalid recoverable request row")?;
                Ok(RecoverableRequest {
                    request_id: request_id
                        .parse()
                        .context("invalid Discord request ID in recovery state")?,
                    channel_id: channel_id
                        .parse()
                        .context("invalid Discord channel ID in recovery state")?,
                    author_id: author_id
                        .parse()
                        .context("invalid Discord author ID in recovery state")?,
                    is_guild,
                    thread_id,
                    prompt,
                    baseline,
                    observed_turn_id,
                    observed_input_item_id,
                })
            })
            .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn recover_interrupted_request_staging(&self) -> Result<InterruptedRequestRecovery> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin interrupted request recovery")?;
            let uncertain_session_creations = transaction
                .execute(
                    "UPDATE requests SET status = 'uncertain', updated_at = CURRENT_TIMESTAMP
                     WHERE status = 'creating'",
                    [],
                )
                .context("could not mark interrupted session creation as uncertain")?;
            let failed_before_app_send = transaction
                .execute(
                    "UPDATE requests SET status = 'failed', updated_at = CURRENT_TIMESTAMP
                     WHERE status IN (
                         'receiving_attachments', 'received',
                         'preparing_send', 'preparing_create'
                     )",
                    [],
                )
                .context("could not mark interrupted pre-send requests as failed")?;
            transaction
                .commit()
                .context("could not commit interrupted request recovery")?;
            Ok(InterruptedRequestRecovery {
                failed_before_app_send,
                uncertain_session_creations,
            })
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn reconcile_session_owners(&self) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin session ownership recovery")?;
            transaction
                .execute("DELETE FROM session_owners", [])
                .context("could not clear stale session ownership rows")?;
            transaction
                .execute(
                    "INSERT INTO session_owners(thread_id, channel_id, active_requests)
                     SELECT thread_id, channel_id, COUNT(*)
                     FROM requests
                     WHERE thread_id IS NOT NULL
                       AND observation_prompt IS NOT NULL
                       AND baseline_ordinal IS NOT NULL
                       AND status IN ('sending', 'observing', 'observing_timeout', 'correlation_ambiguous', 'uncertain')
                     GROUP BY thread_id, channel_id",
                    [],
                )
                .context("could not rebuild active session ownership rows")?;
            transaction
                .commit()
                .context("could not commit session ownership recovery")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn ensure_recovery_session_owner(
        &self,
        request_id: u64,
        thread_id: String,
        channel_id: u64,
    ) -> Result<RecoverySessionOwnership> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin request recovery ownership transaction")?;
            let request_is_recoverable: bool = transaction
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM requests
                         WHERE discord_message_id = ?1
                           AND thread_id = ?2
                           AND channel_id = ?3
                           AND observation_prompt IS NOT NULL
                           AND baseline_ordinal IS NOT NULL
                           AND status IN (
                               'sending', 'observing', 'observing_timeout',
                               'correlation_ambiguous', 'uncertain'
                           )
                     )",
                    params![request_id.to_string(), thread_id, channel_id.to_string()],
                    |row| row.get(0),
                )
                .context("could not verify request recovery state")?;
            if !request_is_recoverable {
                transaction
                    .commit()
                    .context("could not close stale request recovery transaction")?;
                return Ok(RecoverySessionOwnership::RequestNoLongerRecoverable);
            }

            let owner = transaction
                .query_row(
                    "SELECT channel_id FROM session_owners WHERE thread_id = ?1",
                    [&thread_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .context("could not check session ownership before request recovery")?;
            if let Some(owner_channel_id) = owner {
                transaction
                    .commit()
                    .context("could not close existing request recovery ownership transaction")?;
                return Ok(if owner_channel_id == channel_id.to_string() {
                    RecoverySessionOwnership::Ready
                } else {
                    RecoverySessionOwnership::HeldByAnotherChannel
                });
            }

            let active_requests: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM requests
                     WHERE thread_id = ?1
                       AND channel_id = ?2
                       AND observation_prompt IS NOT NULL
                       AND baseline_ordinal IS NOT NULL
                       AND status IN (
                           'sending', 'observing', 'observing_timeout',
                           'correlation_ambiguous', 'uncertain'
                       )",
                    params![thread_id, channel_id.to_string()],
                    |row| row.get(0),
                )
                .context("could not count recoverable session requests")?;
            if active_requests == 0 {
                transaction
                    .commit()
                    .context("could not close inactive request recovery transaction")?;
                return Ok(RecoverySessionOwnership::RequestNoLongerRecoverable);
            }
            transaction
                .execute(
                    "INSERT INTO session_owners(thread_id, channel_id, active_requests)
                     VALUES (?1, ?2, ?3)",
                    params![thread_id, channel_id.to_string(), active_requests],
                )
                .context("could not restore session ownership for request recovery")?;
            transaction
                .commit()
                .context("could not commit restored request recovery ownership")?;
            Ok(RecoverySessionOwnership::Ready)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn record_attachments(
        &self,
        message_id: u64,
        attachments: Vec<crate::files::CachedAttachment>,
    ) -> Result<()> {
        if attachments.is_empty() {
            return Ok(());
        }
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin attachment metadata transaction")?;
            for attachment in attachments {
                let byte_size = i64::try_from(attachment.size)
                    .context("attachment size exceeds the state database range")?;
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO request_attachments(
                             discord_message_id, filename, local_path, content_type, byte_size
                         ) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            message_id.to_string(),
                            attachment.filename,
                            attachment.path.to_string_lossy(),
                            attachment.content_type,
                            byte_size,
                        ],
                    )
                    .context("could not record a request attachment")?;
            }
            transaction
                .commit()
                .context("could not commit attachment metadata")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn expired_attachment_paths(&self, retention_days: u32) -> Result<Vec<String>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let mut statement = connection
                .prepare(
                    "SELECT attachment.local_path
                     FROM request_attachments AS attachment
                     JOIN requests AS request
                       ON request.discord_message_id = attachment.discord_message_id
                     WHERE request.status IN ('completed', 'failed', 'no_session', 'blocked_busy', 'session_missing', 'access_revoked')
                       AND request.received_at <= datetime('now', ?1)
                       AND NOT EXISTS (
                           SELECT 1 FROM delivery_outbox AS delivery
                           WHERE delivery.kind = 'file'
                             AND delivery.payload = attachment.local_path
                             AND delivery.status IN ('pending', 'sending', 'uncertain')
                       )",
                )
                .context("could not prepare expired attachment lookup")?;
            let modifier = format!("-{retention_days} days");
            let rows = statement
                .query_map([modifier], |row| row.get::<_, String>(0))
                .context("could not read expired attachment references")?;
            rows.map(|row| row.context("invalid expired attachment reference"))
                .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn cached_attachment_paths(&self) -> Result<Vec<String>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let mut statement = connection
                .prepare("SELECT DISTINCT local_path FROM request_attachments")
                .context("could not prepare cached attachment reference lookup")?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .context("could not read cached attachment references")?;
            rows.map(|row| row.context("invalid cached attachment reference"))
                .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn forget_attachment_metadata(&self, paths: Vec<String>) -> Result<usize> {
        if paths.is_empty() {
            return Ok(0);
        }
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin expired attachment metadata cleanup")?;
            let mut removed = 0usize;
            for path in paths {
                removed += transaction
                    .execute(
                        "DELETE FROM request_attachments WHERE local_path = ?1",
                        [&path],
                    )
                    .context("could not remove expired attachment metadata")?;
            }
            transaction
                .commit()
                .context("could not commit expired attachment metadata cleanup")?;
            Ok(removed)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn latest_request(&self, channel_id: u64) -> Result<Option<LatestRequestStatus>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            connection
                .query_row(
                    "SELECT status, thread_id FROM requests WHERE channel_id = ?1
                     ORDER BY received_at DESC, rowid DESC LIMIT 1",
                    [channel_id.to_string()],
                    |row| {
                        Ok(LatestRequestStatus {
                            status: row.get(0)?,
                            thread_id: row.get(1)?,
                        })
                    },
                )
                .optional()
                .context("could not read the latest request state")
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn latest_delivery_items(&self, channel_id: u64) -> Result<Vec<DeliveryStatusItem>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let group = connection
                .query_row(
                    "SELECT thread_id, turn_id FROM delivery_outbox WHERE channel_id = ?1
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [channel_id.to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .context("could not read the latest Discord delivery group")?;
            let Some((thread_id, turn_id)) = group else {
                return Ok(Vec::new());
            };
            let mut statement = connection
                .prepare(
                    "SELECT source_item_id, sequence, kind, payload, status FROM delivery_outbox
                     WHERE thread_id = ?1 AND turn_id = ?2 ORDER BY sequence",
                )
                .context("could not prepare the latest Discord delivery summary")?;
            let rows = statement
                .query_map(params![thread_id, turn_id], |row| {
                    let source_item_id = row.get::<_, Option<String>>(0)?;
                    let sequence = row.get::<_, i64>(1)?;
                    let kind = row.get::<_, String>(2)?;
                    let payload = row.get::<_, String>(3)?;
                    let status = row.get::<_, String>(4)?;
                    let label = if source_item_id.is_some() {
                        "진행 알림".to_owned()
                    } else if kind == "file" {
                        Path::new(&payload)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| "결과 파일".to_owned())
                    } else {
                        format!("텍스트 {}", sequence + 1)
                    };
                    Ok(DeliveryStatusItem { label, status })
                })
                .context("could not read the latest Discord delivery items")?;
            rows.map(|row| row.context("invalid Discord delivery status row"))
                .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn latest_requested_file_delivery(
        &self,
        channel_id: u64,
    ) -> Result<Option<DeliveryStatusItem>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            connection
                .query_row(
                    "SELECT filename, status FROM requested_file_deliveries
                     WHERE channel_id = ?1
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [channel_id.to_string()],
                    |row| {
                        Ok(DeliveryStatusItem {
                            label: row.get(0)?,
                            status: row.get(1)?,
                        })
                    },
                )
                .optional()
                .context("could not read the latest requested-file delivery")
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn record_requested_file(
        &self,
        interaction_id: u64,
        channel_id: u64,
        author_id: u64,
        file_path: String,
        filename: String,
    ) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let inserted = connection
                .execute(
                    "INSERT OR IGNORE INTO requested_file_deliveries(
                         interaction_id, channel_id, author_id, file_path, filename, status
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
                    params![
                        interaction_id.to_string(),
                        channel_id.to_string(),
                        author_id.to_string(),
                        file_path,
                        filename,
                    ],
                )
                .context("could not record requested-file delivery")?;
            Ok(inserted == 1)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn claim_requested_file(&self, interaction_id: u64) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE requested_file_deliveries SET status = 'sending',
                         updated_at = CURRENT_TIMESTAMP
                     WHERE interaction_id = ?1 AND status = 'pending'",
                    [interaction_id.to_string()],
                )
                .context("could not claim requested-file delivery")?;
            Ok(changed == 1)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn mark_requested_file_delivered(
        &self,
        interaction_id: u64,
        discord_message_id: String,
    ) -> Result<()> {
        self.update_requested_file_delivery(
            interaction_id,
            "delivered",
            Some(discord_message_id),
            None,
        )
        .await
    }

    pub async fn mark_requested_file_failed(
        &self,
        interaction_id: u64,
        reason: String,
    ) -> Result<()> {
        self.update_requested_file_delivery(interaction_id, "failed", None, Some(reason))
            .await
    }

    pub async fn mark_requested_file_uncertain(
        &self,
        interaction_id: u64,
        reason: String,
    ) -> Result<()> {
        self.update_requested_file_delivery(interaction_id, "uncertain", None, Some(reason))
            .await
    }

    async fn update_requested_file_delivery(
        &self,
        interaction_id: u64,
        status: &'static str,
        discord_message_id: Option<String>,
        last_error: Option<String>,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let query = if status == "failed" {
                "UPDATE requested_file_deliveries SET status = ?2,
                     discord_message_id = COALESCE(?3, discord_message_id),
                     last_error = ?4, updated_at = CURRENT_TIMESTAMP
                 WHERE interaction_id = ?1 AND status IN ('pending', 'sending')"
            } else {
                "UPDATE requested_file_deliveries SET status = ?2,
                     discord_message_id = COALESCE(?3, discord_message_id),
                     last_error = ?4, updated_at = CURRENT_TIMESTAMP
                 WHERE interaction_id = ?1 AND status = 'sending'"
            };
            let changed = connection
                .execute(
                    query,
                    params![
                        interaction_id.to_string(),
                        status,
                        discord_message_id,
                        last_error,
                    ],
                )
                .context("could not update requested-file delivery state")?;
            if changed == 1 {
                return Ok(());
            }
            let persisted: Option<(String, Option<String>, Option<String>)> = connection
                .query_row(
                    "SELECT status, discord_message_id, last_error
                     FROM requested_file_deliveries WHERE interaction_id = ?1",
                    [interaction_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .context("could not confirm requested-file delivery state")?;
            match persisted {
                Some((stored_status, stored_message_id, stored_error))
                    if stored_status == status
                        && discord_message_id
                            .as_deref()
                            .is_none_or(|message_id| stored_message_id.as_deref() == Some(message_id))
                        && stored_error.as_deref() == last_error.as_deref() =>
                {
                    Ok(())
                }
                _ => bail!("requested-file delivery state is missing or conflicts with the update"),
            }
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn recover_requested_file_deliveries(&self) -> Result<(usize, usize)> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin requested-file recovery transaction")?;
            let pending = transaction
                .execute(
                    "UPDATE requested_file_deliveries SET status = 'failed',
                         last_error = 'process stopped before Discord upload started',
                         updated_at = CURRENT_TIMESTAMP
                     WHERE status = 'pending'",
                    [],
                )
                .context("could not fail interrupted requested-file preparation")?;
            let sending = transaction
                .execute(
                    "UPDATE requested_file_deliveries SET status = 'uncertain',
                         last_error = 'process stopped during Discord upload',
                         updated_at = CURRENT_TIMESTAMP
                     WHERE status = 'sending'",
                    [],
                )
                .context("could not mark interrupted requested-file upload uncertain")?;
            transaction
                .commit()
                .context("could not commit requested-file recovery")?;
            Ok((pending, sending))
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn stage_turn_delivery(
        &self,
        thread_id: String,
        turn_id: String,
        channel_id: u64,
        drafts: Vec<OutboxDraft>,
    ) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin result outbox transaction")?;
            let inserted = transaction
                .execute(
                    "INSERT OR IGNORE INTO delivered_turns(thread_id, turn_id, channel_id)
                     VALUES (?1, ?2, ?3)",
                    params![thread_id, turn_id, channel_id.to_string()],
                )
                .context("could not reserve result outbox turn")?;
            if inserted == 0 {
                transaction
                    .commit()
                    .context("could not close duplicate result outbox transaction")?;
                return Ok(false);
            }
            for (sequence, draft) in drafts.into_iter().enumerate() {
                if !matches!(draft.kind.as_str(), "text" | "file") {
                    bail!("unsupported result outbox item kind");
                }
                transaction
                    .execute(
                        "INSERT INTO delivery_outbox(
                             delivery_id, thread_id, turn_id, channel_id, sequence,
                             kind, payload, status
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending')",
                        params![
                            Uuid::new_v4().to_string(),
                            thread_id,
                            turn_id,
                            channel_id.to_string(),
                            i64::try_from(sequence).context("too many result outbox items")?,
                            draft.kind,
                            draft.payload,
                        ],
                    )
                    .context("could not stage a result outbox item")?;
            }
            transaction
                .commit()
                .context("could not commit result outbox transaction")?;
            Ok(true)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn stage_turn_notice(
        &self,
        thread_id: String,
        turn_id: String,
        channel_id: u64,
        source_item_id: String,
        text: String,
    ) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            source_item_id.hash(&mut hasher);
            let sequence = -((hasher.finish() & i64::MAX as u64).max(1) as i64);
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin progress outbox transaction")?;
            let has_final_delivery = transaction
                .query_row(
                    "SELECT 1 FROM delivered_turns WHERE thread_id = ?1 AND turn_id = ?2",
                    params![thread_id, turn_id],
                    |_| Ok(()),
                )
                .optional()
                .context("could not inspect final delivery state before progress staging")?
                .is_some();
            if has_final_delivery {
                transaction
                    .commit()
                    .context("could not close completed progress outbox transaction")?;
                return Ok(false);
            }
            let inserted = transaction
                .execute(
                    "INSERT OR IGNORE INTO delivery_outbox(
                         delivery_id, thread_id, turn_id, channel_id, sequence,
                         source_item_id, kind, payload, status
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'text', ?7, 'pending')",
                    params![
                        Uuid::new_v4().to_string(),
                        thread_id,
                        turn_id,
                        channel_id.to_string(),
                        sequence,
                        source_item_id,
                        text,
                    ],
                )
                .context("could not stage a progress outbox item")?;
            transaction
                .commit()
                .context("could not commit progress outbox transaction")?;
            Ok(inserted == 1)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn pending_outbox(&self) -> Result<Vec<OutboxEntry>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let mut statement = connection
                .prepare(
                    "SELECT delivery_id, thread_id, turn_id, channel_id, kind, payload
                     FROM delivery_outbox WHERE status = 'pending'
                     ORDER BY created_at, rowid, turn_id, sequence",
                )
                .context("could not prepare pending outbox read")?;
            let rows = statement
                .query_map([], read_outbox_entry)
                .context("could not read pending outbox items")?;
            rows.map(|row| row.context("invalid pending outbox row"))
                .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn turn_outbox(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<Vec<OutboxEntry>> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let mut statement = connection
                .prepare(
                    "SELECT delivery_id, thread_id, turn_id, channel_id, kind, payload
                     FROM delivery_outbox
                     WHERE thread_id = ?1 AND turn_id = ?2 AND status = 'pending'
                     ORDER BY created_at, rowid, sequence",
                )
                .context("could not prepare result outbox read")?;
            let rows = statement
                .query_map(params![thread_id, turn_id], read_outbox_entry)
                .context("could not read result outbox items")?;
            rows.map(|row| row.context("invalid result outbox row"))
                .collect()
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn claim_outbox_entry(&self, delivery_id: String) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE delivery_outbox SET status = 'sending', updated_at = CURRENT_TIMESTAMP
                     WHERE delivery_id = ?1 AND status = 'pending'",
                    [&delivery_id],
                )
                .context("could not claim a result outbox item")?;
            Ok(changed == 1)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn mark_outbox_delivered(
        &self,
        delivery_id: String,
        discord_message_id: String,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let changed = connection
                .execute(
                    "UPDATE delivery_outbox SET status = 'delivered', discord_message_id = ?2,
                         updated_at = CURRENT_TIMESTAMP WHERE delivery_id = ?1 AND status = 'sending'",
                    params![delivery_id, discord_message_id],
                )
                .context("could not confirm a Discord outbox send")?;
            if changed == 1 {
                return Ok(());
            }
            let persisted: Option<(String, Option<String>)> = connection
                .query_row(
                    "SELECT status, discord_message_id FROM delivery_outbox WHERE delivery_id = ?1",
                    [&delivery_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .context("could not confirm a Discord outbox send")?;
            match persisted {
                Some((status, stored_message_id))
                    if status == "delivered"
                        && stored_message_id.as_deref() == Some(discord_message_id.as_str()) =>
                {
                    Ok(())
                }
                _ => bail!(
                    "Discord outbox delivery state is missing or conflicts with the acknowledgment"
                ),
            }
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn mark_outbox_item_uncertain(
        &self,
        delivery_id: String,
        reason: String,
    ) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin uncertain outbox update")?;
            let changed = transaction
                .execute(
                    "UPDATE delivery_outbox SET status = 'uncertain', last_error = ?2,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE delivery_id = ?1 AND status = 'sending'",
                    params![delivery_id, reason],
                )
                .context("could not mark a Discord delivery item uncertain")?;
            if changed != 1 {
                let persisted: Option<(String, Option<String>)> = transaction
                    .query_row(
                        "SELECT status, last_error FROM delivery_outbox WHERE delivery_id = ?1",
                        [&delivery_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .context("could not confirm an uncertain Discord delivery state")?;
                if !matches!(
                    persisted,
                    Some((status, Some(last_error)))
                        if status == "uncertain" && last_error == reason
                ) {
                    bail!(
                        "Discord delivery state is missing or conflicts with the uncertain update"
                    );
                }
            }
            suppress_pending_terminal_successors(&transaction)
                .context("could not suppress later result chunks after an uncertain send")?;
            transaction
                .commit()
                .context("could not commit uncertain outbox update")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn mark_outbox_item_failed(&self, delivery_id: String, reason: String) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin failed outbox update")?;
            let changed = transaction
                .execute(
                    "UPDATE delivery_outbox SET status = 'failed', last_error = ?2,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE delivery_id = ?1 AND status IN ('pending', 'sending')",
                    params![delivery_id, reason],
                )
                .context("could not mark a Discord delivery item failed")?;
            if changed != 1 {
                let persisted: Option<(String, Option<String>)> = transaction
                    .query_row(
                        "SELECT status, last_error FROM delivery_outbox WHERE delivery_id = ?1",
                        [&delivery_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .context("could not confirm a failed Discord delivery state")?;
                if !matches!(
                    persisted,
                    Some((status, Some(last_error))) if status == "failed" && last_error == reason
                ) {
                    bail!(
                        "Discord delivery state is missing or conflicts with the failed update"
                    );
                }
            }
            suppress_pending_terminal_successors(&transaction)
                .context("could not suppress later result chunks after a failed send")?;
            transaction
                .commit()
                .context("could not commit failed outbox update")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn suppress_unreachable_terminal_outbox_chunks(&self) -> Result<usize> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            suppress_pending_terminal_successors(&connection)
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn recover_outbox(&self) -> Result<usize> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin outbox recovery transaction")?;
            let keys = {
                let mut statement = transaction
                    .prepare(
                        "SELECT DISTINCT thread_id, turn_id FROM delivery_outbox WHERE status = 'sending'",
                    )
                    .context("could not prepare in-flight outbox lookup")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                    .context("could not read in-flight outbox groups")?;
                rows.map(|row| row.context("invalid in-flight outbox group"))
                    .collect::<Result<Vec<_>>>()?
            };
            for (thread_id, turn_id) in &keys {
                transaction
                    .execute(
                        "UPDATE delivery_outbox SET status = 'uncertain',
                             last_error = 'process stopped during Discord send',
                             updated_at = CURRENT_TIMESTAMP
                         WHERE thread_id = ?1 AND turn_id = ?2
                           AND status = 'sending'",
                        params![thread_id, turn_id],
                    )
                    .context("could not mark interrupted outbox group uncertain")?;
            }
            suppress_pending_terminal_successors(&transaction)
                .context("could not suppress result chunks after interrupted sends")?;
            transaction
                .commit()
                .context("could not commit outbox recovery")?;
            Ok(keys.len())
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn acquire_session(&self, thread_id: String, channel_id: u64) -> Result<bool> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin session ownership transaction")?;
            let owner = transaction
                .query_row(
                    "SELECT channel_id, active_requests FROM session_owners WHERE thread_id = ?1",
                    [&thread_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
                .context("could not read session ownership")?;
            let channel = channel_id.to_string();
            match owner {
                Some((current_owner, _)) if current_owner != channel => {
                    transaction
                        .commit()
                        .context("could not close session ownership transaction")?;
                    Ok(false)
                }
                Some(_) => {
                    transaction
                        .execute(
                            "UPDATE session_owners SET active_requests = active_requests + 1,
                                 updated_at = CURRENT_TIMESTAMP WHERE thread_id = ?1",
                            [&thread_id],
                        )
                        .context("could not extend session ownership")?;
                    transaction
                        .commit()
                        .context("could not commit session ownership")?;
                    Ok(true)
                }
                None => {
                    transaction
                        .execute(
                            "INSERT INTO session_owners(thread_id, channel_id, active_requests)
                             VALUES (?1, ?2, 1)",
                            params![thread_id, channel],
                        )
                        .context("could not claim session ownership")?;
                    transaction
                        .commit()
                        .context("could not commit session ownership")?;
                    Ok(true)
                }
            }
        })
        .await
        .context("bridge database worker stopped")?
    }

    pub async fn release_session(&self, thread_id: String, channel_id: u64) -> Result<()> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| anyhow!("bridge database lock was poisoned"))?;
            let transaction = connection
                .transaction()
                .context("could not begin session release transaction")?;
            let active = transaction
                .query_row(
                    "SELECT active_requests FROM session_owners
                     WHERE thread_id = ?1 AND channel_id = ?2",
                    params![thread_id, channel_id.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .context("could not read session ownership before release")?;
            match active {
                Some(count) if count > 1 => {
                    transaction
                        .execute(
                            "UPDATE session_owners SET active_requests = active_requests - 1,
                                 updated_at = CURRENT_TIMESTAMP
                             WHERE thread_id = ?1 AND channel_id = ?2",
                            params![thread_id, channel_id.to_string()],
                        )
                        .context("could not reduce session ownership count")?;
                }
                Some(_) => {
                    transaction
                        .execute(
                            "DELETE FROM session_owners WHERE thread_id = ?1 AND channel_id = ?2",
                            params![thread_id, channel_id.to_string()],
                        )
                        .context("could not release session ownership")?;
                }
                None => {}
            }
            transaction
                .commit()
                .context("could not commit session release")?;
            Ok(())
        })
        .await
        .context("bridge database worker stopped")?
    }
}

fn ensure_request_column(connection: &Connection, definition: &str) -> Result<()> {
    let column = definition
        .split_whitespace()
        .next()
        .context("request schema migration has an invalid column definition")?;
    if !matches!(
        column,
        "observation_prompt"
            | "baseline_ordinal"
            | "observed_turn_id"
            | "observed_input_item_id"
            | "app_tools_call_id"
            | "app_tools_caller_turn_id"
            | "is_guild"
    ) {
        bail!("request schema migration contains an unsupported column");
    }
    let mut statement = connection
        .prepare("PRAGMA table_info(requests)")
        .context("could not inspect request table columns")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .context("could not read request table columns")?;
    for existing in columns {
        if existing.context("invalid request table column row")? == column {
            return Ok(());
        }
    }
    drop(statement);
    connection
        .execute(&format!("ALTER TABLE requests ADD COLUMN {definition}"), [])
        .with_context(|| format!("could not add request table column {column}"))?;
    Ok(())
}

fn ensure_outbox_failed_status(connection: &mut Connection) -> Result<()> {
    let schema = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'delivery_outbox'",
            [],
            |row| row.get::<_, String>(0),
        )
        .context("could not inspect the Discord outbox schema")?;
    if schema.contains("'failed'") {
        return Ok(());
    }

    let transaction = connection
        .transaction()
        .context("could not begin Discord outbox schema migration")?;
    transaction
        .execute_batch(
            "DROP INDEX IF EXISTS delivery_outbox_pending;
             DROP INDEX IF EXISTS delivery_outbox_channel;
             DROP INDEX IF EXISTS delivery_outbox_source;
             ALTER TABLE delivery_outbox RENAME TO delivery_outbox_legacy;
             CREATE TABLE delivery_outbox (
                 delivery_id TEXT PRIMARY KEY,
                 thread_id TEXT NOT NULL,
                 turn_id TEXT NOT NULL,
                 channel_id TEXT NOT NULL,
                 sequence INTEGER NOT NULL,
                 source_item_id TEXT,
                 kind TEXT NOT NULL CHECK(kind IN ('text', 'file')),
                 payload TEXT NOT NULL,
                 status TEXT NOT NULL CHECK(status IN ('pending', 'sending', 'delivered', 'failed', 'uncertain')),
                 discord_message_id TEXT,
                 last_error TEXT,
                 created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 UNIQUE(thread_id, turn_id, sequence)
             );
             INSERT INTO delivery_outbox(
                 delivery_id, thread_id, turn_id, channel_id, sequence, source_item_id,
                 kind, payload, status, discord_message_id, last_error, created_at, updated_at
             )
             SELECT delivery_id, thread_id, turn_id, channel_id, sequence, source_item_id,
                    kind, payload, status, discord_message_id, last_error, created_at, updated_at
             FROM delivery_outbox_legacy;
             DROP TABLE delivery_outbox_legacy;
             CREATE INDEX delivery_outbox_pending
                 ON delivery_outbox(status, created_at);
             CREATE INDEX delivery_outbox_channel
                 ON delivery_outbox(channel_id, created_at DESC);
             CREATE UNIQUE INDEX delivery_outbox_source
                 ON delivery_outbox(thread_id, turn_id, source_item_id);",
        )
        .context("could not rebuild the Discord outbox schema")?;
    transaction
        .commit()
        .context("could not commit Discord outbox schema migration")?;
    Ok(())
}

fn read_outbox_entry(row: &Row<'_>) -> rusqlite::Result<OutboxEntry> {
    Ok(OutboxEntry {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        turn_id: row.get(2)?,
        channel_id: row.get(3)?,
        kind: row.get(4)?,
        payload: row.get(5)?,
    })
}

fn suppress_pending_terminal_successors(connection: &Connection) -> Result<usize> {
    connection
        .execute(
            "UPDATE delivery_outbox AS pending
             SET status = 'failed',
                 last_error = 'an earlier result chunk was not confirmed; later chunks were withheld',
                 updated_at = CURRENT_TIMESTAMP
             WHERE pending.status = 'pending'
               AND pending.source_item_id IS NULL
               AND pending.kind = 'text'
               AND EXISTS (
                   SELECT 1
                   FROM delivery_outbox AS earlier
                   WHERE earlier.thread_id = pending.thread_id
                     AND earlier.turn_id = pending.turn_id
                     AND earlier.source_item_id IS NULL
                     AND earlier.kind = 'text'
                     AND earlier.sequence < pending.sequence
                     AND earlier.status IN ('sending', 'failed', 'uncertain')
               )",
            [],
        )
        .context("could not suppress unreachable terminal outbox chunks")
}

#[cfg(test)]
mod tests {
    use super::{
        BridgeStore, InterruptedRequestRecovery, LatestRequestStatus, OutboxDraft, RequestOrigin,
    };
    use rusqlite::Connection;
    use std::fs;
    use uuid::Uuid;

    fn temporary_database(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!("discodex-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).expect("create test directory");
        (directory.clone(), directory.join("state.sqlite"))
    }

    #[tokio::test]
    async fn cached_attachment_path_lookup_keeps_recorded_request_files_referenced() {
        let (directory, database) = temporary_database("store-cached-attachment-paths");
        let store = BridgeStore::open(&database).expect("open bridge state");
        assert!(
            store
                .record_received(
                    9001,
                    RequestOrigin {
                        channel_id: 201,
                        author_id: 99,
                        is_guild: true,
                    },
                    "file input".to_owned(),
                    None,
                    "receiving_attachments",
                )
                .await
                .expect("record incoming request")
        );
        let cached_path = directory.join("attachments").join("9001").join("input.bin");
        store
            .record_attachments(
                9001,
                vec![crate::files::CachedAttachment {
                    filename: "input.bin".to_owned(),
                    path: cached_path.clone(),
                    content_type: Some("application/octet-stream".to_owned()),
                    size: 4,
                }],
            )
            .await
            .expect("record cached attachment metadata");

        assert_eq!(
            store
                .cached_attachment_paths()
                .await
                .expect("read cached attachment references"),
            vec![cached_path.to_string_lossy().into_owned()]
        );

        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn recovers_interrupted_intake_without_replaying_session_creation_or_app_sends() {
        let (directory, database) = temporary_database("store-interrupted-intake");
        let store = BridgeStore::open(&database).expect("open bridge state");
        for (request_id, channel_id, status) in [
            (1001, 201, "receiving_attachments"),
            (1002, 202, "received"),
            (1003, 203, "creating"),
            (1004, 204, "sending"),
        ] {
            assert!(
                store
                    .record_received(
                        request_id,
                        RequestOrigin {
                            channel_id,
                            author_id: 99,
                            is_guild: true,
                        },
                        format!("prompt {request_id}"),
                        None,
                        status,
                    )
                    .await
                    .expect("record request")
            );
        }
        store
            .set_observation_state(
                1004,
                "thread-a".to_owned(),
                "app prompt".to_owned(),
                17,
                "sending",
            )
            .await
            .expect("persist a possibly accepted App Tools send");

        assert_eq!(
            store
                .recover_interrupted_request_staging()
                .await
                .expect("reconcile interrupted pre-send requests"),
            InterruptedRequestRecovery {
                failed_before_app_send: 2,
                uncertain_session_creations: 1,
            }
        );
        assert_eq!(
            store
                .latest_request(201)
                .await
                .expect("read status")
                .map(|request| request.status),
            Some("failed".to_owned())
        );
        assert_eq!(
            store
                .latest_request(202)
                .await
                .expect("read status")
                .map(|request| request.status),
            Some("failed".to_owned())
        );
        assert_eq!(
            store
                .latest_request(203)
                .await
                .expect("read status")
                .map(|request| request.status),
            Some("uncertain".to_owned())
        );
        assert_eq!(
            store
                .latest_request(204)
                .await
                .expect("read status"),
            Some(LatestRequestStatus {
                status: "sending".to_owned(),
                thread_id: Some("thread-a".to_owned()),
            })
        );
        let resumable = store
            .recoverable_requests()
            .await
            .expect("read requests safe to resume observing");
        assert_eq!(resumable.len(), 1);
        assert_eq!(resumable[0].request_id, 1004);
        assert_eq!(
            store
                .recover_interrupted_request_staging()
                .await
                .expect("repeat interrupted staging recovery"),
            InterruptedRequestRecovery::default()
        );

        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn migrates_legacy_outbox_status_constraint_and_preserves_rows() {
        let (directory, database) = temporary_database("store-outbox-migration");
        {
            let legacy = Connection::open(&database).expect("legacy database");
            legacy
                .execute_batch(
                    "CREATE TABLE delivery_outbox (
                         delivery_id TEXT PRIMARY KEY,
                         thread_id TEXT NOT NULL,
                         turn_id TEXT NOT NULL,
                         channel_id TEXT NOT NULL,
                         sequence INTEGER NOT NULL,
                         source_item_id TEXT,
                         kind TEXT NOT NULL CHECK(kind IN ('text', 'file')),
                         payload TEXT NOT NULL,
                         status TEXT NOT NULL CHECK(status IN ('pending', 'sending', 'delivered', 'uncertain')),
                         discord_message_id TEXT,
                         last_error TEXT,
                         created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                         updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                         UNIQUE(thread_id, turn_id, sequence)
                     );
                     CREATE INDEX delivery_outbox_pending
                         ON delivery_outbox(status, created_at);
                     CREATE INDEX delivery_outbox_channel
                         ON delivery_outbox(channel_id, created_at DESC);
                     CREATE UNIQUE INDEX delivery_outbox_source
                         ON delivery_outbox(thread_id, turn_id, source_item_id);
                     INSERT INTO delivery_outbox(
                         delivery_id, thread_id, turn_id, channel_id, sequence,
                         kind, payload, status, last_error
                     ) VALUES (
                         'delivery-a', 'thread-a', 'turn-a', '77', 0,
                         'file', 'C:\\project\\report.png', 'uncertain', 'ambiguous send'
                     );",
                )
                .expect("create a database with the prior outbox schema");
        }

        let store = BridgeStore::open(&database).expect("migrate bridge state");
        let items = store
            .latest_delivery_items(77)
            .await
            .expect("read the preserved outbox item");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "report.png");
        assert_eq!(items[0].status, "uncertain");

        let migrated = Connection::open(&database).expect("open migrated state");
        migrated
            .execute(
                "UPDATE delivery_outbox SET status = 'failed' WHERE delivery_id = 'delivery-a'",
                [],
            )
            .expect("new failure state is allowed");
        drop(migrated);
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn migrates_legacy_requests_and_rebuilds_authorized_observation_ownership() {
        let (directory, database) = temporary_database("store-recovery");
        {
            let legacy = Connection::open(&database).expect("legacy database");
            legacy
                .execute_batch(
                    "CREATE TABLE requests (
                         discord_message_id TEXT PRIMARY KEY,
                         channel_id TEXT NOT NULL,
                         author_id TEXT NOT NULL,
                         prompt TEXT NOT NULL,
                         thread_id TEXT,
                         status TEXT NOT NULL,
                         received_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                         updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                     );",
                )
                .expect("legacy requests table");
        }

        let store = BridgeStore::open(&database).expect("migrate legacy database");
        let origin = RequestOrigin {
            channel_id: 42,
            author_id: 77,
            is_guild: false,
        };
        assert!(
            store
                .record_received(9001, origin, "incoming prompt".to_owned(), None, "received",)
                .await
                .expect("record request")
        );
        assert!(
            !store
                .record_received(9001, origin, "incoming prompt".to_owned(), None, "received",)
                .await
                .expect("deduplicate request")
        );
        store
            .set_observation_state(
                9001,
                "thread-a".to_owned(),
                "app prompt".to_owned(),
                17,
                "observing",
            )
            .await
            .expect("persist observation cursor");
        store
            .set_observed_turn(9001, "turn-a".to_owned())
            .await
            .expect("persist observed turn");

        let recovered = store
            .recoverable_requests()
            .await
            .expect("read recoverable requests");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].channel_id, 42);
        assert_eq!(recovered[0].author_id, 77);
        assert!(!recovered[0].is_guild);
        assert_eq!(recovered[0].thread_id, "thread-a");
        assert_eq!(recovered[0].prompt, "app prompt");
        assert_eq!(recovered[0].baseline, 17);
        assert_eq!(recovered[0].observed_turn_id.as_deref(), Some("turn-a"));

        store
            .reconcile_session_owners()
            .await
            .expect("rebuild session ownership");
        assert!(
            !store
                .acquire_session("thread-a".to_owned(), 43)
                .await
                .expect("deny a different channel")
        );
        store
            .set_request_status(9001, "completed", Some("thread-a".to_owned()))
            .await
            .expect("mark request completed");
        store
            .reconcile_session_owners()
            .await
            .expect("clear completed ownership");
        assert!(
            store
                .acquire_session("thread-a".to_owned(), 43)
                .await
                .expect("allow another channel after completion")
        );
        store
            .release_session("thread-a".to_owned(), 43)
            .await
            .expect("release test owner");
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn same_channel_can_steer_one_session_while_other_channels_wait() {
        let (directory, database) = temporary_database("store-session-owner");
        let store = BridgeStore::open(&database).expect("open bridge database");
        assert!(
            store
                .acquire_session("thread-a".to_owned(), 42)
                .await
                .expect("first request claims the session")
        );
        assert!(
            store
                .acquire_session("thread-a".to_owned(), 42)
                .await
                .expect("same conversation can add an in-turn message")
        );
        assert!(
            !store
                .acquire_session("thread-a".to_owned(), 99)
                .await
                .expect("different conversation is excluded")
        );

        store
            .release_session("thread-a".to_owned(), 42)
            .await
            .expect("release one completed request");
        assert!(
            !store
                .acquire_session("thread-a".to_owned(), 99)
                .await
                .expect("remaining request still owns the session")
        );
        store
            .release_session("thread-a".to_owned(), 42)
            .await
            .expect("release the remaining request");
        assert!(
            store
                .acquire_session("thread-a".to_owned(), 99)
                .await
                .expect("another conversation may claim the released session")
        );
        store
            .release_session("thread-a".to_owned(), 99)
            .await
            .expect("release final test owner");
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn requested_file_delivery_is_deduplicated_and_recovered_without_resending() {
        let (directory, database) = temporary_database("store-requested-file");
        let store = BridgeStore::open(&database).expect("open bridge database");
        assert!(
            store
                .record_requested_file(
                    701,
                    42,
                    77,
                    r"C:\project\report.txt".to_owned(),
                    "report.txt".to_owned(),
                )
                .await
                .expect("record explicit file request")
        );
        assert!(
            !store
                .record_requested_file(
                    701,
                    42,
                    77,
                    r"C:\project\report.txt".to_owned(),
                    "report.txt".to_owned(),
                )
                .await
                .expect("deduplicate repeated interaction")
        );
        assert!(
            store
                .claim_requested_file(701)
                .await
                .expect("claim file upload")
        );
        assert!(
            !store
                .claim_requested_file(701)
                .await
                .expect("do not claim the same upload twice")
        );
        store
            .mark_requested_file_delivered(701, "discord-message-701".to_owned())
            .await
            .expect("record Discord file message ID");
        let persisted_message_id = Connection::open(&database)
            .expect("open bridge database for acknowledgement check")
            .query_row(
                "SELECT discord_message_id FROM requested_file_deliveries
                 WHERE interaction_id = '701'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("read persisted Discord file message ID");
        assert_eq!(persisted_message_id.as_deref(), Some("discord-message-701"));

        assert!(
            store
                .record_requested_file(
                    702,
                    43,
                    77,
                    r"C:\project\before-upload.txt".to_owned(),
                    "before-upload.txt".to_owned(),
                )
                .await
                .expect("record request interrupted before upload")
        );
        assert!(
            store
                .record_requested_file(
                    703,
                    44,
                    77,
                    r"C:\project\during-upload.txt".to_owned(),
                    "during-upload.txt".to_owned(),
                )
                .await
                .expect("record request interrupted during upload")
        );
        assert!(
            store
                .claim_requested_file(703)
                .await
                .expect("mark upload in progress")
        );
        drop(store);

        let store = BridgeStore::open(&database).expect("reopen bridge database");
        assert_eq!(
            store
                .recover_requested_file_deliveries()
                .await
                .expect("recover interrupted requested-file requests"),
            (1, 1)
        );
        assert_eq!(
            store
                .recover_requested_file_deliveries()
                .await
                .expect("recovery is idempotent"),
            (0, 0)
        );
        assert_eq!(
            store
                .latest_requested_file_delivery(42)
                .await
                .expect("read delivered status"),
            Some(super::DeliveryStatusItem {
                label: "report.txt".to_owned(),
                status: "delivered".to_owned(),
            })
        );
        assert_eq!(
            store
                .latest_requested_file_delivery(43)
                .await
                .expect("read pre-upload recovery"),
            Some(super::DeliveryStatusItem {
                label: "before-upload.txt".to_owned(),
                status: "failed".to_owned(),
            })
        );
        assert_eq!(
            store
                .latest_requested_file_delivery(44)
                .await
                .expect("read interrupted upload recovery"),
            Some(super::DeliveryStatusItem {
                label: "during-upload.txt".to_owned(),
                status: "uncertain".to_owned(),
            })
        );
        assert!(
            !store
                .record_requested_file(
                    703,
                    44,
                    77,
                    r"C:\project\during-upload.txt".to_owned(),
                    "during-upload.txt".to_owned(),
                )
                .await
                .expect("do not re-stage an uncertain upload")
        );

        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn requested_file_sending_state_survives_ungraceful_process_exit() {
        let (directory, database) = temporary_database("store-requested-file-process-exit");
        let child_status = std::process::Command::new(
            std::env::current_exe().expect("find current test executable"),
        )
        .arg("--exact")
        .arg("store::tests::requested_file_crash_helper_process")
        .arg("--nocapture")
        .env("DISCODEX_TEST_FILE_CRASH_DATABASE", &database)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run test-only child process");
        assert_eq!(child_status.code(), Some(73));

        let store = BridgeStore::open(&database).expect("reopen database after child exit");
        assert_eq!(
            store
                .recover_requested_file_deliveries()
                .await
                .expect("recover interrupted Discord upload"),
            (0, 1)
        );
        assert_eq!(
            store
                .latest_requested_file_delivery(45)
                .await
                .expect("read status after process exit"),
            Some(super::DeliveryStatusItem {
                label: "crash-test.txt".to_owned(),
                status: "uncertain".to_owned(),
            })
        );
        assert!(
            !store
                .record_requested_file(
                    704,
                    45,
                    77,
                    r"C:\project\crash-test.txt".to_owned(),
                    "crash-test.txt".to_owned(),
                )
                .await
                .expect("do not replay the interrupted upload")
        );

        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn requested_file_crash_helper_process() {
        let Some(database) = std::env::var_os("DISCODEX_TEST_FILE_CRASH_DATABASE") else {
            return;
        };
        let store = BridgeStore::open(&std::path::PathBuf::from(database))
            .expect("open child process bridge database");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("create child process runtime");
        runtime.block_on(async {
            assert!(
                store
                    .record_requested_file(
                        704,
                        45,
                        77,
                        r"C:\project\crash-test.txt".to_owned(),
                        "crash-test.txt".to_owned(),
                    )
                    .await
                    .expect("record request before child exit")
            );
            assert!(
                store
                    .claim_requested_file(704)
                    .await
                    .expect("record upload in progress before child exit")
            );
        });
        drop(runtime);
        std::mem::forget(store);
        std::process::exit(73);
    }

    #[tokio::test]
    async fn outbox_reserves_turns_deduplicates_and_recovers_interrupted_items_individually() {
        let (directory, database) = temporary_database("store-outbox");
        let store = BridgeStore::open(&database).expect("open bridge database");
        assert!(
            store
                .stage_turn_notice(
                    "thread-b".to_owned(),
                    "turn-b".to_owned(),
                    42,
                    "commentary-1".to_owned(),
                    "진행 중".to_owned(),
                )
                .await
                .expect("stage progress notice")
        );
        assert!(
            !store
                .stage_turn_notice(
                    "thread-b".to_owned(),
                    "turn-b".to_owned(),
                    42,
                    "commentary-1".to_owned(),
                    "진행 중".to_owned(),
                )
                .await
                .expect("deduplicate progress notice")
        );
        assert!(
            store
                .stage_turn_delivery(
                    "thread-b".to_owned(),
                    "turn-b".to_owned(),
                    42,
                    vec![OutboxDraft {
                        kind: "text".to_owned(),
                        payload: "final".to_owned(),
                    }],
                )
                .await
                .expect("stage final result")
        );
        assert!(
            !store
                .stage_turn_notice(
                    "thread-b".to_owned(),
                    "turn-b".to_owned(),
                    42,
                    "commentary-2".to_owned(),
                    "late progress".to_owned(),
                )
                .await
                .expect("do not stage progress after final reservation")
        );

        let entries = store.pending_outbox().await.expect("read pending outbox");
        assert_eq!(entries.len(), 2);
        assert!(
            store
                .claim_outbox_entry(entries[0].id.clone())
                .await
                .expect("claim first message")
        );
        assert!(
            !store
                .claim_outbox_entry(entries[0].id.clone())
                .await
                .expect("do not claim the same message twice")
        );
        assert_eq!(
            store
                .recover_outbox()
                .await
                .expect("recover interrupted group"),
            1
        );
        let pending = store
            .pending_outbox()
            .await
            .expect("read pending outbox after recovery");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].payload, "final");
        let delivery_items = store
            .latest_delivery_items(42)
            .await
            .expect("read per-item delivery statuses");
        assert_eq!(delivery_items.len(), 2);
        assert_eq!(delivery_items[0].status, "uncertain");
        assert_eq!(delivery_items[1].status, "pending");
        assert!(
            !store
                .stage_turn_delivery(
                    "thread-b".to_owned(),
                    "turn-b".to_owned(),
                    42,
                    vec![OutboxDraft {
                        kind: "text".to_owned(),
                        payload: "duplicate final".to_owned(),
                    }],
                )
                .await
                .expect("prevent duplicate final reservation")
        );
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn outbox_withholds_unresolved_terminal_text_chunks() {
        let (directory, database) = temporary_database("store-terminal-chunk-recovery");
        let store = BridgeStore::open(&database).expect("open bridge database");
        for (thread_id, turn_id, channel_id, expected_first_status, interrupted) in [
            ("thread-live", "turn-live", 81, "uncertain", false),
            ("thread-rejected", "turn-rejected", 82, "failed", false),
            ("thread-restart", "turn-restart", 83, "uncertain", true),
        ] {
            store
                .stage_turn_delivery(
                    thread_id.to_owned(),
                    turn_id.to_owned(),
                    channel_id,
                    ["chunk 1", "chunk 2", "chunk 3"]
                        .into_iter()
                        .map(|payload| OutboxDraft {
                            kind: "text".to_owned(),
                            payload: payload.to_owned(),
                        })
                        .collect(),
                )
                .await
                .expect("stage split final answer");
            let entries = store
                .turn_outbox(thread_id.to_owned(), turn_id.to_owned())
                .await
                .expect("read split final answer");
            assert_eq!(entries.len(), 3);
            assert!(
                store
                    .claim_outbox_entry(entries[0].id.clone())
                    .await
                    .expect("claim first result chunk")
            );
            if interrupted {
                assert_eq!(
                    store
                        .recover_outbox()
                        .await
                        .expect("recover interrupted result chunk"),
                    1
                );
            } else if expected_first_status == "failed" {
                store
                    .mark_outbox_item_failed(
                        entries[0].id.clone(),
                        "simulated rejected first chunk".to_owned(),
                    )
                    .await
                    .expect("mark first result chunk failed");
            } else {
                store
                    .mark_outbox_item_uncertain(
                        entries[0].id.clone(),
                        "simulated uncertain first chunk".to_owned(),
                    )
                    .await
                    .expect("mark first result chunk uncertain");
            }
            assert!(
                store
                    .turn_outbox(thread_id.to_owned(), turn_id.to_owned())
                    .await
                    .expect("read remaining result chunks")
                    .is_empty()
            );
            let statuses = store
                .latest_delivery_items(channel_id)
                .await
                .expect("read split result statuses");
            assert_eq!(statuses.len(), 3);
            assert_eq!(statuses[0].status, expected_first_status);
            assert_eq!(statuses[1].status, "failed");
            assert_eq!(statuses[2].status, "failed");
        }
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn outbox_tracks_mixed_file_delivery_results_per_item() {
        let (directory, database) = temporary_database("store-outbox-items");
        let store = BridgeStore::open(&database).expect("open bridge database");
        store
            .stage_turn_delivery(
                "thread-c".to_owned(),
                "turn-c".to_owned(),
                77,
                vec![
                    OutboxDraft {
                        kind: "text".to_owned(),
                        payload: "answer".to_owned(),
                    },
                    OutboxDraft {
                        kind: "file".to_owned(),
                        payload: r"C:\project\chart.png".to_owned(),
                    },
                    OutboxDraft {
                        kind: "file".to_owned(),
                        payload: r"C:\project\summary.pdf".to_owned(),
                    },
                ],
            )
            .await
            .expect("stage a mixed text and file result");
        let entries = store.pending_outbox().await.expect("read pending results");
        assert_eq!(entries.len(), 3);
        for entry in &entries[1..] {
            assert!(
                store
                    .claim_outbox_entry(entry.id.clone())
                    .await
                    .expect("claim a file result")
            );
        }
        store
            .mark_outbox_item_failed(entries[1].id.clone(), "local file missing".to_owned())
            .await
            .expect("mark one file failure");
        store
            .mark_outbox_delivered(entries[2].id.clone(), "discord-message-3".to_owned())
            .await
            .expect("mark the other file delivered");

        let items = store
            .latest_delivery_items(77)
            .await
            .expect("read item-level results");
        assert_eq!(
            items,
            vec![
                super::DeliveryStatusItem {
                    label: "텍스트 1".to_owned(),
                    status: "pending".to_owned(),
                },
                super::DeliveryStatusItem {
                    label: "chart.png".to_owned(),
                    status: "failed".to_owned(),
                },
                super::DeliveryStatusItem {
                    label: "summary.pdf".to_owned(),
                    status: "delivered".to_owned(),
                },
            ]
        );
        drop(store);
        fs::remove_dir_all(directory).expect("remove test directory");
    }
}
