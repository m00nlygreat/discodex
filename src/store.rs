use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const DB_SCHEMA_VERSION: &str = "6";

#[derive(Clone)]
pub struct BridgeStore {
    path: PathBuf,
    #[cfg(test)]
    default_project_root: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationProject {
    pub project_root: String,
    pub project_version: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadPreference {
    #[default]
    Inherit,
    ProjectDefault,
    Value(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadPreferences {
    pub model: ThreadPreference,
    pub reasoning_effort: ThreadPreference,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThreadPreferencePatch {
    pub model: Option<ThreadPreference>,
    pub reasoning_effort: Option<ThreadPreference>,
}

impl ThreadPreferencePatch {
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.reasoning_effort.is_none()
    }
}

#[derive(Clone, Debug)]
pub struct RequestRecord {
    pub request_uuid: String,
    pub discord_event_key: String,
    pub conversation_key: String,
    pub project_root: String,
    pub project_version: i64,
    pub channel_id: String,
    pub input_channel_id: String,
    pub author_id: String,
    pub input_kind: String,
    pub input_body: String,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub item_id: Option<String>,
    pub client_user_message_id: String,
    pub status: String,
    pub error: Option<String>,
    pub preference_patch: String,
}

#[derive(Clone, Debug)]
pub struct ActiveTurn {
    pub thread_id: String,
    pub turn_id: String,
    pub conversation_key: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug)]
pub struct DiscordThreadBinding {
    pub app_thread_id: String,
    pub turn_id: String,
    pub conversation_key: String,
    pub parent_channel_id: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct TurnProgressMessage {
    pub thread_id: String,
    pub turn_id: String,
    pub channel_id: Option<String>,
    pub destination_kind: Option<String>,
    pub recipient_user_id: Option<String>,
    pub message_id: Option<String>,
    pub discord_thread_id: Option<String>,
    pub thread_state: String,
    pub stage: i64,
    pub plan_seen: bool,
    pub outcome: String,
    pub create_state: String,
    pub rendered_stage: Option<i64>,
    pub rendered_plan_seen: Option<bool>,
    pub rendered_outcome: Option<String>,
    pub summary_text: String,
    pub rendered_summary_text: Option<String>,
    pub finalized: bool,
}

#[derive(Clone, Debug)]
pub struct ProgressUpdateDraft {
    pub thread_id: String,
    pub turn_id: String,
    pub source_item_id: String,
    pub source_part: i64,
    pub conversation_key: String,
    pub destination_channel: String,
    pub destination_kind: String,
    pub recipient_user_id: Option<String>,
    pub body: String,
    pub dedupe_key: String,
}

#[derive(Clone, Debug)]
pub struct ProgressUpdateRecord {
    pub id: i64,
    pub thread_id: String,
    pub turn_id: String,
    pub source_item_id: String,
    pub source_part: i64,
    pub conversation_key: String,
    pub destination_channel: String,
    pub destination_kind: String,
    pub recipient_user_id: Option<String>,
    pub body: String,
    pub status: String,
}

#[derive(Clone, Debug)]
pub struct LatestStatus {
    pub selected_thread_id: Option<String>,
    pub latest_request: Option<RequestRecord>,
    pub latest_file_delivery: Option<FileDeliveryRecord>,
    pub recovery_count: usize,
    pub uncertain_count: usize,
}

#[derive(Clone, Debug)]
pub struct FileDeliveryRecord {
    #[cfg(test)]
    pub conversation_key: String,
    #[cfg(test)]
    pub project_root: String,
    #[cfg(test)]
    pub project_version: i64,
    pub original_path: String,
    #[cfg(test)]
    pub destination_channel: String,
    pub status: String,
}

#[derive(Clone, Debug)]
pub struct OutboxDraft {
    pub group_id: String,
    pub part_order: usize,
    pub source_item_id: String,
    pub destination_channel: String,
    pub destination_kind: String,
    pub recipient_user_id: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct OutboxEntry {
    pub id: i64,
    pub group_id: String,
    pub part_order: usize,
    pub destination_channel: String,
    pub delivery_channel: Option<String>,
    pub destination_kind: String,
    pub recipient_user_id: Option<String>,
    pub body: String,
    pub attachment_paths: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RequestInput {
    pub event_key: String,
    pub request_uuid: String,
    pub conversation_key: String,
    pub channel_id: u64,
    pub author_id: u64,
    pub input_kind: String,
    pub body: String,
    pub thread_id: Option<String>,
}

impl BridgeStore {
    pub async fn open(path: &Path, _project_root: &Path, backend_id: &str) -> Result<Self> {
        let store = Self {
            path: path.to_path_buf(),
            #[cfg(test)]
            default_project_root: _project_root.to_string_lossy().into_owned(),
        };
        let path = store.path.clone();
        let backend = backend_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut connection = open_connection(&path)?;
            // Changing journal mode needs a database-wide lock. Set it once
            // during initialization instead of racing every concurrent
            // operation that opens its own short-lived connection.
            connection.pragma_update(None, "journal_mode", "WAL")?;
            initialize_schema(&mut connection, &backend)
        })
        .await
        .context("SQLite initialization task failed")??;
        Ok(store)
    }

    async fn with_connection<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = open_connection(&path)?;
            operation(&mut connection)
        })
        .await
        .context("SQLite operation task failed")?
    }

    #[cfg(test)]
    pub async fn record_request(&self, input: RequestInput) -> Result<(RequestRecord, bool)> {
        self.record_request_in_project(input, self.default_project_root.clone(), 0)
            .await
    }

    pub async fn record_request_in_project(
        &self,
        input: RequestInput,
        project_root: String,
        project_version: i64,
    ) -> Result<(RequestRecord, bool)> {
        self.with_connection(move |connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = unix_time();
            let current = transaction
                .query_row(
                    "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                    params![input.conversation_key],
                    |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
                )
                .optional()?;
            if let Some(current) = current {
                if input.input_kind != "thread_message"
                    && (current.project_version != project_version || !same_stored_path(&current.project_root, &project_root))
                {
                    bail!("대화의 프로젝트가 바뀌었습니다. 명령을 다시 실행하세요.");
                }
            } else {
                transaction.execute(
                    "INSERT INTO conversation_projects(conversation_key,channel_id,channel_kind,project_root,project_version,updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![input.conversation_key, input.channel_id.to_string(), if input.conversation_key.starts_with("dm/") { "dm" } else { "guild" }, project_root, project_version, now],
                )?;
            }
            let selected_thread = if input.thread_id.is_none() && input.input_kind == "message" {
                transaction.query_row(
                    "SELECT thread_id FROM conversation_sessions WHERE conversation_key=?1",
                    params![input.conversation_key],
                    |row| row.get::<_, String>(0),
                ).optional()?
            } else {
                None
            };
            let thread_id = input.thread_id.or(selected_thread);
            let client_id = input.request_uuid.clone();
            let queue_sequence: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(queue_sequence),0)+1 FROM requests",
                [],
                |row| row.get(0),
            )?;
            let inserted = transaction.execute(
                "INSERT INTO requests(request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,client_user_message_id,status,queue_sequence,preference_patch,created_at,updated_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'received',?13,'{}',?14,?14) ON CONFLICT(discord_event_key) DO NOTHING",
                params![input.request_uuid, input.event_key, input.conversation_key, project_root, project_version, input.channel_id.to_string(), input.channel_id.to_string(), input.author_id.to_string(), input.input_kind, input.body, thread_id, client_id, queue_sequence, now],
            )? == 1;
            let row = transaction.query_row(
                "SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch \
                 FROM requests WHERE discord_event_key=?1",
                params![input.event_key],
                read_request,
            )?;
            transaction.commit()?;
            Ok((row, inserted))
        })
        .await
    }

    pub async fn conversation_project(
        &self,
        conversation_key: String,
        channel_id: String,
        channel_kind: String,
        default_project_root: String,
    ) -> Result<ConversationProject> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            tx.execute(
                "INSERT INTO conversation_projects(conversation_key,channel_id,channel_kind,project_root,project_version,updated_at) VALUES(?1,?2,?3,?4,0,?5) ON CONFLICT(conversation_key) DO NOTHING",
                params![conversation_key, channel_id, channel_kind, default_project_root, unix_time()],
            )?;
            let project = tx.query_row(
                "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                params![conversation_key],
                |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
            )?;
            tx.commit()?;
            Ok(project)
        }).await
    }

    pub async fn set_conversation_project(
        &self,
        conversation_key: String,
        channel_id: String,
        channel_kind: String,
        project_root: String,
        expected_version: i64,
        default_project_root: String,
    ) -> Result<Option<ConversationProject>> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            tx.execute(
                "INSERT INTO conversation_projects(conversation_key,channel_id,channel_kind,project_root,project_version,updated_at) VALUES(?1,?2,?3,?4,0,?5) ON CONFLICT(conversation_key) DO NOTHING",
                params![conversation_key, channel_id, channel_kind, default_project_root, unix_time()],
            )?;
            let current = tx.query_row(
                "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                params![conversation_key],
                |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
            )?;
            if current.project_version != expected_version {
                tx.commit()?;
                return Ok(None);
            }
            let next_version = if same_stored_path(&current.project_root, &project_root) {
                current.project_version
            } else {
                tx.execute(
                    "UPDATE conversation_projects SET project_root=?2,project_version=?3,updated_at=?4 WHERE conversation_key=?1 AND project_version=?5",
                    params![conversation_key, project_root, current.project_version + 1, unix_time(), expected_version],
                )?;
                tx.execute("DELETE FROM conversation_sessions WHERE conversation_key=?1", params![conversation_key])?;
                current.project_version + 1
            };
            let project = tx.query_row(
                "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                params![conversation_key],
                |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
            )?;
            debug_assert_eq!(project.project_version, next_version);
            tx.commit()?;
            Ok(Some(project))
        }).await
    }

    pub async fn record_file_delivery_in_project(
        &self,
        event_key: String,
        original_path: String,
        destination_channel: String,
        conversation_key: String,
        project_root: String,
        project_version: i64,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            let current = tx.query_row(
                "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                params![conversation_key],
                |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
            ).optional()?;
            if !current.is_some_and(|current| current.project_version == project_version && same_stored_path(&current.project_root, &project_root)) {
                bail!("대화의 프로젝트가 바뀌었습니다. 파일 모달을 다시 여세요.");
            }
            let inserted = tx.execute(
                "INSERT INTO file_deliveries(event_key,conversation_key,project_root,project_version,original_path,destination_channel,status,created_at) VALUES(?1,?2,?3,?4,?5,?6,'preparing',?7) ON CONFLICT(event_key) DO NOTHING",
                params![event_key, conversation_key, project_root, project_version, original_path, destination_channel, unix_time()],
            )?;
            tx.commit()?;
            Ok(inserted == 1)
        }).await
    }

    #[cfg(test)]
    pub async fn file_delivery_by_event_key(
        &self,
        event_key: String,
    ) -> Result<Option<FileDeliveryRecord>> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT conversation_key,project_root,project_version,original_path,destination_channel,status FROM file_deliveries WHERE event_key=?1",
                params![event_key],
                read_file_delivery,
            ).optional()?)
        }).await
    }

    pub async fn record_rpc_before_send(
        &self,
        request_uuid: Option<String>,
        generation: String,
        rpc_id: String,
        method: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "INSERT INTO rpc_commands(command_id,request_uuid,generation,rpc_id,method,transport_state,created_at) VALUES(?1,?2,?3,?4,?5,'sending',?6)",
                params![Uuid::new_v4().to_string(), request_uuid, generation, rpc_id, method, unix_time()],
            )?;
            Ok(())
        }).await
    }

    pub async fn bind_backend(&self, backend_id: String) -> Result<()> {
        self.with_connection(move |connection| {
            let current: String=connection.query_row("SELECT value FROM meta WHERE key='backend_id'",[],|row|row.get(0))?;
            if current.is_empty() {
                connection.execute("UPDATE meta SET value=?1 WHERE key='backend_id'",params![backend_id])?;
            } else if current!=backend_id {
                bail!("the configured App Server daemon does not match the daemon recorded in this project state");
            }
            Ok(())
        }).await
    }

    pub async fn record_attachments(
        &self,
        request_uuid: String,
        attachments: Vec<crate::files::CachedAttachment>,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            for attachment in attachments {
                tx.execute("INSERT INTO request_attachments(attachment_id,request_uuid,original_name,cache_path,mime_type,size_bytes,retention_state) VALUES(?1,?2,?3,?4,?5,?6,'active') ON CONFLICT(attachment_id) DO NOTHING",params![attachment.attachment_id,request_uuid,attachment.filename,attachment.path.to_string_lossy(),attachment.content_type,attachment.size as i64])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn expired_attachment_paths(&self, older_than_days: u64) -> Result<Vec<String>> {
        self.with_connection(move |connection| {
            let cutoff=unix_time().saturating_sub((older_than_days.saturating_mul(24*60*60)) as i64);
            let mut statement=connection.prepare("SELECT a.cache_path FROM request_attachments a JOIN requests r ON r.request_uuid=a.request_uuid WHERE a.retention_state='active' AND r.created_at<?1 AND r.status IN ('completed','failed','interrupted','cancelled')")?;
            let rows=statement.query_map(params![cutoff],|row|row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }).await
    }

    pub async fn forget_attachment_paths(&self, paths: Vec<String>) -> Result<usize> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            let mut count = 0;
            for path in paths {
                count += tx.execute(
                    "UPDATE request_attachments SET retention_state='expired' WHERE cache_path=?1",
                    params![path],
                )?;
            }
            tx.commit()?;
            Ok(count)
        })
        .await
    }

    pub async fn cached_attachment_paths(&self) -> Result<Vec<String>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT cache_path FROM request_attachments WHERE retention_state='active'",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
        .await
    }

    pub async fn finish_rpc(
        &self,
        generation: String,
        rpc_id: String,
        state: String,
        response_id: Option<String>,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE rpc_commands SET transport_state=?3,response_id=?4,finished_at=?5 WHERE generation=?1 AND rpc_id=?2",
                params![generation, rpc_id, state, response_id, unix_time()],
            )?;
            Ok(())
        }).await
    }

    pub async fn mark_request(
        &self,
        request_uuid: String,
        status: String,
        error: Option<String>,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE requests SET status=?2,error=?3,updated_at=?4 WHERE request_uuid=?1",
                params![request_uuid, status, error, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn settle_submission_failure(
        &self,
        request_uuid: String,
        reason: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            tx.execute(
                "UPDATE requests SET status='failed',error=?2,updated_at=?3 WHERE request_uuid=?1 AND status IN ('received','preparing','prepared')",
                params![request_uuid, reason, unix_time()],
            )?;
            tx.execute(
                "UPDATE requests SET status='uncertain',error=?2,updated_at=?3 WHERE request_uuid=?1 AND status IN ('creating','sending')",
                params![request_uuid, reason, unix_time()],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn bind_thread(&self, request_uuid: String, thread_id: String) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE requests SET thread_id=?2,updated_at=?3 WHERE request_uuid=?1",
                params![request_uuid, thread_id, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_request_preference_patch(
        &self,
        request_uuid: String,
        preference_patch: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE requests SET preference_patch=?2,updated_at=?3 WHERE request_uuid=?1",
                params![request_uuid, preference_patch, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_request_input_channel(
        &self,
        request_uuid: String,
        input_channel_id: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE requests SET input_channel_id=?2,updated_at=?3 WHERE request_uuid=?1",
                params![request_uuid, input_channel_id, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn bind_expected_turn(
        &self,
        request_uuid: String,
        thread_id: String,
        turn_id: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE requests SET thread_id=?2,turn_id=?3,updated_at=?4 WHERE request_uuid=?1",
                params![request_uuid, thread_id, turn_id, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn next_queued_request(
        &self,
        thread_id: String,
        conversation_key: String,
    ) -> Result<Option<RequestRecord>> {
        self.with_connection(move |connection| {
            Ok(connection
                .query_row(
                    "SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch FROM requests WHERE thread_id=?1 AND conversation_key=?2 AND status='queued' ORDER BY queue_sequence LIMIT 1",
                    params![thread_id, conversation_key],
                    read_request,
                )
                .optional()?)
        })
        .await
    }

    pub async fn claim_queued_request(&self, request_uuid: String) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE requests SET status='queue_preparing',updated_at=?2 WHERE request_uuid=?1 AND status='queued'",
                params![request_uuid, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn request_attachments(
        &self,
        request_uuid: String,
    ) -> Result<Vec<crate::files::CachedAttachment>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT attachment_id,original_name,cache_path,mime_type,size_bytes FROM request_attachments WHERE request_uuid=?1 ORDER BY rowid",
            )?;
            let rows = statement.query_map(params![request_uuid], |row| {
                Ok(crate::files::CachedAttachment {
                    attachment_id: row.get(0)?,
                    filename: row.get(1)?,
                    path: PathBuf::from(row.get::<_, String>(2)?),
                    content_type: row.get(3)?,
                    size: row.get::<_, i64>(4)?.max(0) as u64,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn discord_thread_binding(
        &self,
        discord_thread_id: String,
    ) -> Result<Option<DiscordThreadBinding>> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT progress.thread_id,progress.turn_id,turn.conversation_key,progress.channel_id FROM turn_progress_messages progress JOIN turns turn ON turn.thread_id=progress.thread_id AND turn.turn_id=progress.turn_id WHERE progress.discord_thread_id=?1",
                params![discord_thread_id],
                |row| Ok(DiscordThreadBinding {
                    app_thread_id: row.get(0)?,
                    turn_id: row.get(1)?,
                    conversation_key: row.get(2)?,
                    parent_channel_id: row.get(3)?,
                }),
            ).optional()?)
        }).await
    }

    pub async fn session_delivery_pending(
        &self,
        thread_id: String,
        conversation_key: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id=?1 AND conversation_key=?2 AND (status IN ('running','inProgress','active') OR delivery_status IN ('pending','delivering'))) ",
                params![thread_id, conversation_key],
                |row| row.get(0),
            )?)
        }).await
    }

    pub async fn turn_uses_legacy_display(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id=?1 AND turn_id=?2 AND delivery_status='legacy')",
                params![thread_id, turn_id],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn finalize_turn_delivery(
        &self,
        thread_id: String,
        turn_id: String,
        status: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            tx.execute(
                "UPDATE turns SET delivery_status=?3,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2",
                params![thread_id, turn_id, status, unix_time()],
            )?;
            tx.execute(
                "UPDATE turn_progress_messages SET finalized=1,updated_at=?3 WHERE thread_id=?1 AND turn_id=?2",
                params![thread_id, turn_id, unix_time()],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn queued_session_pairs(&self) -> Result<Vec<(String, String)>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT thread_id,conversation_key FROM requests WHERE status='queued' AND thread_id IS NOT NULL GROUP BY thread_id,conversation_key ORDER BY MIN(queue_sequence)",
            )?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn bind_turn(
        &self,
        request_uuid: String,
        thread_id: String,
        turn_id: String,
        conversation_key: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            tx.execute("UPDATE requests SET thread_id=?2,turn_id=?3,status=CASE WHEN status IN ('completed','failed','interrupted','needs_attention','cancelled') THEN status ELSE 'running' END,updated_at=?4 WHERE request_uuid=?1",params![request_uuid,thread_id,turn_id,unix_time()])?;
            tx.execute("INSERT INTO turns(thread_id,turn_id,conversation_key,status,created_at,updated_at) VALUES(?1,?2,?3,'running',?4,?4) ON CONFLICT(thread_id,turn_id) DO UPDATE SET conversation_key=COALESCE(turns.conversation_key,excluded.conversation_key),status=CASE WHEN turns.status IN ('completed','complete','failed','interrupted','cancelled','needs_attention') THEN turns.status ELSE 'running' END,updated_at=excluded.updated_at",params![thread_id,turn_id,conversation_key,unix_time()])?;
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn record_turn_event(
        &self,
        thread_id: String,
        turn_id: String,
        status: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            tx.execute("INSERT INTO turns(thread_id,turn_id,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?4) ON CONFLICT(thread_id,turn_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at",params![thread_id,turn_id,status,unix_time()])?;
            if is_terminal_status(&status) {
                tx.execute("UPDATE requests SET status=?3,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND status IN ('running','sending','accepted')",params![thread_id,turn_id,status,unix_time()])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    #[cfg(test)]
    pub async fn record_turn_progress_stage(
        &self,
        thread_id: String,
        turn_id: String,
        stage: i64,
        plan_seen: bool,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "INSERT INTO turn_progress_messages(thread_id,turn_id,stage,plan_seen,outcome,create_state,updated_at) VALUES(?1,?2,?3,?4,'running','pending',?5) ON CONFLICT(thread_id,turn_id) DO UPDATE SET stage=MAX(turn_progress_messages.stage,excluded.stage),plan_seen=MAX(turn_progress_messages.plan_seen,excluded.plan_seen),updated_at=excluded.updated_at WHERE turn_progress_messages.outcome='running' AND (turn_progress_messages.stage<excluded.stage OR turn_progress_messages.plan_seen<excluded.plan_seen)",
                params![thread_id, turn_id, stage, plan_seen as i64, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn record_turn_progress_summary(
        &self,
        thread_id: String,
        turn_id: String,
        summary: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE turn_progress_messages SET summary_text=?3,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND outcome='running' AND finalized=0 AND summary_text!=?3",
                params![thread_id, turn_id, summary, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    #[cfg(test)]
    pub async fn set_turn_progress_outcome(
        &self,
        thread_id: String,
        turn_id: String,
        outcome: String,
    ) -> Result<bool> {
        debug_assert!(matches!(
            outcome.as_str(),
            "completed" | "failed" | "needs_attention"
        ));
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "INSERT INTO turn_progress_messages(thread_id,turn_id,outcome,create_state,updated_at) VALUES(?1,?2,?3,'pending',?4) ON CONFLICT(thread_id,turn_id) DO UPDATE SET outcome=excluded.outcome,updated_at=excluded.updated_at WHERE turn_progress_messages.outcome!='completed' AND turn_progress_messages.outcome!=excluded.outcome",
                params![thread_id, turn_id, outcome, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn ensure_turn_progress_message(
        &self,
        thread_id: String,
        turn_id: String,
        channel_id: String,
        destination_kind: String,
        recipient_user_id: Option<String>,
    ) -> Result<TurnProgressMessage> {
        self.with_connection(move |connection| {
            connection.execute(
                "INSERT INTO turn_progress_messages(thread_id,turn_id,channel_id,destination_kind,recipient_user_id,stage,plan_seen,outcome,create_state,updated_at) VALUES(?1,?2,?3,?4,?5,0,0,'running','pending',?6) ON CONFLICT(thread_id,turn_id) DO UPDATE SET channel_id=COALESCE(turn_progress_messages.channel_id,excluded.channel_id),destination_kind=COALESCE(turn_progress_messages.destination_kind,excluded.destination_kind),recipient_user_id=COALESCE(turn_progress_messages.recipient_user_id,excluded.recipient_user_id),updated_at=excluded.updated_at",
                params![thread_id, turn_id, channel_id, destination_kind, recipient_user_id, unix_time()],
            )?;
            Ok(connection.query_row(
                "SELECT thread_id,turn_id,channel_id,destination_kind,recipient_user_id,message_id,discord_thread_id,thread_state,stage,plan_seen,outcome,create_state,rendered_stage,rendered_plan_seen,rendered_outcome,summary_text,rendered_summary_text,finalized FROM turn_progress_messages WHERE thread_id=?1 AND turn_id=?2",
                params![thread_id, turn_id],
                read_turn_progress_message,
            )?)
        })
        .await
    }

    pub async fn turn_progress_message(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<Option<TurnProgressMessage>> {
        self.with_connection(move |connection| {
            Ok(connection
                .query_row(
                    "SELECT thread_id,turn_id,channel_id,destination_kind,recipient_user_id,message_id,discord_thread_id,thread_state,stage,plan_seen,outcome,create_state,rendered_stage,rendered_plan_seen,rendered_outcome,summary_text,rendered_summary_text,finalized FROM turn_progress_messages WHERE thread_id=?1 AND turn_id=?2",
                    params![thread_id, turn_id],
                    read_turn_progress_message,
                )
                .optional()?)
        })
        .await
    }

    pub async fn turn_commentary_is_uncertain(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM progress_updates WHERE thread_id=?1 AND turn_id=?2 AND status IN ('sending','uncertain'))",
                params![thread_id, turn_id],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn turn_has_discord_thread(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM turn_progress_messages WHERE thread_id=?1 AND turn_id=?2 AND discord_thread_id IS NOT NULL)",
                params![thread_id, turn_id],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn uncertain_discord_threads(&self) -> Result<Vec<TurnProgressMessage>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT thread_id,turn_id,channel_id,destination_kind,recipient_user_id,message_id,discord_thread_id,thread_state,stage,plan_seen,outcome,create_state,rendered_stage,rendered_plan_seen,rendered_outcome,summary_text,rendered_summary_text,finalized FROM turn_progress_messages WHERE message_id IS NOT NULL AND discord_thread_id IS NULL AND thread_state='uncertain' AND finalized=0 ORDER BY updated_at",
            )?;
            let rows = statement.query_map([], read_turn_progress_message)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn claim_turn_progress_message_creation(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE turn_progress_messages SET create_state='creating',updated_at=?3 WHERE thread_id=?1 AND turn_id=?2 AND channel_id IS NOT NULL AND message_id IS NULL AND create_state='pending'",
                params![thread_id, turn_id, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn settle_turn_progress_message_creation(
        &self,
        thread_id: String,
        turn_id: String,
        state: String,
    ) -> Result<()> {
        debug_assert!(matches!(state.as_str(), "failed" | "uncertain"));
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE turn_progress_messages SET create_state=?3,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND create_state='creating'",
                params![thread_id, turn_id, state, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn claim_discord_thread_creation(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE turn_progress_messages SET thread_state='creating',updated_at=?3 WHERE thread_id=?1 AND turn_id=?2 AND message_id IS NOT NULL AND discord_thread_id IS NULL AND thread_state='pending'",
                params![thread_id, turn_id, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn mark_discord_thread_created(
        &self,
        thread_id: String,
        turn_id: String,
        discord_thread_id: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE turn_progress_messages SET discord_thread_id=?3,thread_state='created',updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND message_id IS NOT NULL AND discord_thread_id IS NULL",
                params![thread_id, turn_id, discord_thread_id, unix_time()],
            )?;
            if changed == 1 {
                return Ok(());
            }
            let existing: Option<String> = connection
                .query_row(
                    "SELECT discord_thread_id FROM turn_progress_messages WHERE thread_id=?1 AND turn_id=?2 AND message_id IS NOT NULL",
                    params![thread_id, turn_id],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.as_deref() == Some(discord_thread_id.as_str()) {
                Ok(())
            } else {
                bail!("Discord work thread binding was not persisted")
            }
        })
        .await
    }

    pub async fn set_discord_thread_state(
        &self,
        thread_id: String,
        turn_id: String,
        state: String,
    ) -> Result<()> {
        debug_assert!(matches!(state.as_str(), "pending" | "failed" | "uncertain"));
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE turn_progress_messages SET thread_state=?3,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND discord_thread_id IS NULL",
                params![thread_id, turn_id, state, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_turn_progress_message_created(
        &self,
        thread_id: String,
        turn_id: String,
        message_id: String,
        rendered_stage: i64,
        rendered_plan_seen: bool,
        rendered_outcome: String,
        rendered_summary_text: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE turn_progress_messages SET message_id=?3,create_state='created',rendered_stage=?4,rendered_plan_seen=?5,rendered_outcome=?6,rendered_summary_text=?7,updated_at=?8 WHERE thread_id=?1 AND turn_id=?2 AND create_state='creating'",
                params![thread_id, turn_id, message_id, rendered_stage, rendered_plan_seen as i64, rendered_outcome, rendered_summary_text, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_turn_progress_message_edited(
        &self,
        thread_id: String,
        turn_id: String,
        message_id: String,
        rendered_stage: i64,
        rendered_plan_seen: bool,
        rendered_outcome: String,
        rendered_summary_text: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE turn_progress_messages SET rendered_stage=?4,rendered_plan_seen=?5,rendered_outcome=?6,rendered_summary_text=?7,updated_at=?8 WHERE thread_id=?1 AND turn_id=?2 AND message_id=?3 AND finalized=0",
                params![thread_id, turn_id, message_id, rendered_stage, rendered_plan_seen as i64, rendered_outcome, rendered_summary_text, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn mark_outbox_delivered_by_edit(
        &self,
        outbox_id: i64,
        thread_id: String,
        turn_id: String,
        message_id: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            tx.execute(
                "UPDATE delivery_outbox SET status='delivered',discord_message_id=?2,updated_at=?3 WHERE id=?1",
                params![outbox_id, message_id, unix_time()],
            )?;
            tx.execute(
                "UPDATE turn_progress_messages SET finalized=1,updated_at=?4 WHERE thread_id=?1 AND turn_id=?2 AND message_id=?3",
                params![thread_id, turn_id, message_id, unix_time()],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn recover_turn_progress_message_creations(&self) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute(
                "UPDATE turn_progress_messages SET create_state='uncertain',updated_at=?1 WHERE create_state='creating'",
                params![unix_time()],
            )?)
        })
        .await
    }

    pub async fn recover_discord_thread_creations(&self) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute(
                "UPDATE turn_progress_messages SET thread_state='uncertain',updated_at=?1 WHERE thread_state='creating' AND discord_thread_id IS NULL",
                params![unix_time()],
            )?)
        })
        .await
    }

    #[cfg(test)]
    pub async fn pending_turn_progress_messages(&self) -> Result<Vec<TurnProgressMessage>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT thread_id,turn_id,channel_id,destination_kind,recipient_user_id,message_id,discord_thread_id,thread_state,stage,plan_seen,outcome,create_state,rendered_stage,rendered_plan_seen,rendered_outcome,summary_text,rendered_summary_text,finalized FROM turn_progress_messages WHERE message_id IS NOT NULL AND finalized=0 AND (rendered_stage IS NULL OR rendered_stage!=stage OR rendered_plan_seen IS NULL OR rendered_plan_seen!=plan_seen OR rendered_outcome IS NULL OR rendered_outcome!=outcome OR rendered_summary_text IS NULL OR rendered_summary_text!=summary_text) ORDER BY updated_at",
            )?;
            let rows = statement.query_map([], read_turn_progress_message)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn record_progress_update(&self, draft: ProgressUpdateDraft) -> Result<bool> {
        self.with_connection(move |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut statement = tx.prepare(
                "SELECT conversation_key,channel_id,project_root,project_version FROM requests WHERE thread_id=?1 AND turn_id=?2 ORDER BY created_at",
            )?;
            let request_rows = statement
                .query_map(params![draft.thread_id, draft.turn_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let Some((conversation_key, channel_id, project_root, project_version)) =
                request_rows.first()
            else {
                return Ok(false);
            };
            if conversation_key != &draft.conversation_key
                || channel_id != &draft.destination_channel
                || request_rows.iter().any(|row| {
                    row.0 != *conversation_key
                        || row.1 != *channel_id
                        || row.2 != *project_root
                        || row.3 != *project_version
                })
            {
                return Ok(false);
            }
            let turn_conversation: Option<String> = tx
                .query_row(
                    "SELECT conversation_key FROM turns WHERE thread_id=?1 AND turn_id=?2",
                    params![draft.thread_id, draft.turn_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if turn_conversation.as_deref() != Some(draft.conversation_key.as_str()) {
                return Ok(false);
            }
            let sent_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM progress_updates WHERE thread_id=?1 AND turn_id=?2",
                params![draft.thread_id, draft.turn_id],
                |row| row.get(0),
            )?;
            if sent_count >= 12 {
                return Ok(false);
            }
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO progress_updates(thread_id,turn_id,source_item_id,source_part,conversation_key,destination_channel,destination_kind,recipient_user_id,body,dedupe_key,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',?11,?11)",
                params![
                    draft.thread_id,
                    draft.turn_id,
                    draft.source_item_id,
                    draft.source_part,
                    draft.conversation_key,
                    draft.destination_channel,
                    draft.destination_kind,
                    draft.recipient_user_id,
                    draft.body,
                    draft.dedupe_key,
                    unix_time(),
                ],
            )?;
            tx.commit()?;
            Ok(inserted == 1)
        })
        .await
    }

    pub async fn pending_progress_updates(&self) -> Result<Vec<ProgressUpdateRecord>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT id,thread_id,turn_id,source_item_id,source_part,conversation_key,destination_channel,destination_kind,recipient_user_id,body,status FROM progress_updates WHERE status='pending' ORDER BY id",
            )?;
            let rows = statement.query_map([], read_progress_update)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn claim_progress_update(&self, id: i64) -> Result<bool> {
        self.with_connection(move |connection| {
            let changed = connection.execute(
                "UPDATE progress_updates SET status='sending',updated_at=?2 WHERE id=?1 AND status='pending'",
                params![id, unix_time()],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn finish_progress_update(
        &self,
        id: i64,
        status: String,
        discord_message_id: Option<String>,
    ) -> Result<()> {
        debug_assert!(matches!(
            status.as_str(),
            "delivered" | "failed" | "uncertain"
        ));
        self.with_connection(move |connection| {
            connection.execute(
                "UPDATE progress_updates SET status=?2,discord_message_id=?3,updated_at=?4 WHERE id=?1 AND status='sending'",
                params![id, status, discord_message_id, unix_time()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn recover_progress_updates(&self) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute(
                "UPDATE progress_updates SET status='uncertain',updated_at=?1 WHERE status='sending'",
                params![unix_time()],
            )?)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_item(
        &self,
        thread_id: String,
        turn_id: String,
        item_id: String,
        item_type: String,
        phase: Option<String>,
        client_id: Option<String>,
        body: String,
        completed: bool,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            tx.execute("INSERT INTO items(thread_id,turn_id,item_id,item_type,phase,client_user_message_id,body,completed,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(thread_id,turn_id,item_id) DO UPDATE SET phase=COALESCE(excluded.phase,items.phase),client_user_message_id=COALESCE(excluded.client_user_message_id,items.client_user_message_id),body=CASE WHEN excluded.completed=1 OR items.body='' THEN excluded.body ELSE items.body END,completed=MAX(items.completed,excluded.completed),updated_at=excluded.updated_at",params![thread_id,turn_id,item_id,item_type,phase,client_id,body,completed as i64,unix_time()])?;
            if let Some(client_id) = client_id {
                tx.execute("UPDATE requests SET item_id=?2,thread_id=?3,turn_id=?4,status=CASE WHEN status IN ('completed','failed','interrupted','needs_attention','cancelled') THEN status ELSE 'running' END,updated_at=?5 WHERE client_user_message_id=?1",params![client_id,item_id,thread_id,turn_id,unix_time()])?;
            }
            if completed {
                tx.execute("UPDATE turns SET answer_available=1,updated_at=?3 WHERE thread_id=?1 AND turn_id=?2 AND ?4 IN ('agentMessage','agent_message')",params![thread_id,turn_id,unix_time(),item_type])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn selected_thread(&self, conversation_key: String) -> Result<Option<String>> {
        self.with_connection(move |connection| {
            Ok(connection
                .query_row(
                    "SELECT thread_id FROM conversation_sessions WHERE conversation_key=?1",
                    params![conversation_key],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await
    }

    #[cfg(test)]
    pub async fn select_thread(
        &self,
        conversation_key: String,
        thread_id: String,
        channel_id: String,
        kind: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute("INSERT INTO conversation_sessions(conversation_key,channel_id,channel_kind,thread_id,updated_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(conversation_key) DO UPDATE SET channel_id=excluded.channel_id,channel_kind=excluded.channel_kind,thread_id=excluded.thread_id,updated_at=excluded.updated_at",params![conversation_key,channel_id,kind,thread_id,unix_time()])?;
            Ok(())
        }).await
    }

    pub async fn select_thread_in_project(
        &self,
        conversation_key: String,
        thread_id: String,
        channel_id: String,
        kind: String,
        project_root: String,
        project_version: i64,
    ) -> Result<bool> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            let current = tx.query_row(
                "SELECT project_root,project_version FROM conversation_projects WHERE conversation_key=?1",
                params![conversation_key],
                |row| Ok(ConversationProject { project_root: row.get(0)?, project_version: row.get(1)? }),
            ).optional()?;
            if !current.is_some_and(|current| current.project_version == project_version && same_stored_path(&current.project_root, &project_root)) {
                tx.commit()?;
                return Ok(false);
            }
            tx.execute("INSERT INTO conversation_sessions(conversation_key,channel_id,channel_kind,thread_id,updated_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(conversation_key) DO UPDATE SET channel_id=excluded.channel_id,channel_kind=excluded.channel_kind,thread_id=excluded.thread_id,updated_at=excluded.updated_at",params![conversation_key,channel_id,kind,thread_id,unix_time()])?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    pub async fn thread_preferences(&self, thread_id: String) -> Result<ThreadPreferences> {
        self.with_connection(move |connection| {
            let row = connection
                .query_row(
                    "SELECT model,model_is_default,reasoning_effort,reasoning_effort_is_default FROM thread_preferences WHERE thread_id=?1",
                    params![thread_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            Ok(row.map_or_else(ThreadPreferences::default, |(model, model_default, effort, effort_default)| {
                ThreadPreferences {
                    model: thread_preference_from_db(model, model_default),
                    reasoning_effort: thread_preference_from_db(effort, effort_default),
                }
            }))
        })
        .await
    }

    pub async fn update_thread_preferences(
        &self,
        thread_id: String,
        patch: ThreadPreferencePatch,
    ) -> Result<ThreadPreferences> {
        self.with_connection(move |connection| {
            let tx = connection.transaction()?;
            let row = tx
                .query_row(
                    "SELECT model,model_is_default,reasoning_effort,reasoning_effort_is_default FROM thread_preferences WHERE thread_id=?1",
                    params![thread_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            let current = row.map_or_else(ThreadPreferences::default, |(model, model_default, effort, effort_default)| {
                ThreadPreferences {
                    model: thread_preference_from_db(model, model_default),
                    reasoning_effort: thread_preference_from_db(effort, effort_default),
                }
            });
            let preferences = ThreadPreferences {
                model: patch.model.unwrap_or(current.model),
                reasoning_effort: patch.reasoning_effort.unwrap_or(current.reasoning_effort),
            };
            let (model, model_is_default) = thread_preference_to_db(&preferences.model);
            let (effort, effort_is_default) = thread_preference_to_db(&preferences.reasoning_effort);
            tx.execute(
                "INSERT INTO thread_preferences(thread_id,model,model_is_default,reasoning_effort,reasoning_effort_is_default,updated_at) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(thread_id) DO UPDATE SET model=excluded.model,model_is_default=excluded.model_is_default,reasoning_effort=excluded.reasoning_effort,reasoning_effort_is_default=excluded.reasoning_effort_is_default,updated_at=excluded.updated_at",
                params![thread_id, model, model_is_default as i64, effort, effort_is_default as i64, unix_time()],
            )?;
            tx.commit()?;
            Ok(preferences)
        })
        .await
    }

    pub async fn active_turn(&self, thread_id: String) -> Result<Option<ActiveTurn>> {
        self.with_connection(move |connection| {
            Ok(connection.query_row("SELECT thread_id,turn_id,conversation_key,status FROM turns WHERE thread_id=?1 AND status IN ('running','inProgress','active') ORDER BY updated_at DESC LIMIT 1",params![thread_id],|row|Ok(ActiveTurn{thread_id:row.get(0)?,turn_id:row.get(1)?,conversation_key:row.get(2)?,status:row.get(3)?})).optional()?)
        }).await
    }

    pub async fn pending_terminal_deliveries(&self) -> Result<Vec<ActiveTurn>> {
        self.with_connection(move |connection| {
            let mut statement = connection.prepare(
                "SELECT thread_id,turn_id,conversation_key,status FROM turns WHERE conversation_key IS NOT NULL AND delivery_status IN ('pending','delivering','legacy') AND status IN ('completed','complete','failed','interrupted','cancelled','needs_attention') ORDER BY updated_at",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(ActiveTurn {
                    thread_id: row.get(0)?,
                    turn_id: row.get(1)?,
                    conversation_key: row.get(2)?,
                    status: row.get(3)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    pub async fn request_by_event_key(&self, event_key: String) -> Result<Option<RequestRecord>> {
        self.with_connection(move |connection| {
            Ok(connection
                .query_row(
                    "SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch FROM requests WHERE discord_event_key=?1",
                    params![event_key],
                    read_request,
                )
                .optional()?)
        })
        .await
    }

    pub async fn requests_for_turn(
        &self,
        thread_id: String,
        turn_id: String,
    ) -> Result<Vec<RequestRecord>> {
        self.with_connection(move |connection| {
            let mut statement=connection.prepare("SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch FROM requests WHERE thread_id=?1 AND turn_id=?2 ORDER BY queue_sequence")?;
            let rows=statement.query_map(params![thread_id,turn_id],read_request)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }).await
    }

    pub async fn recoverable_requests(&self) -> Result<Vec<RequestRecord>> {
        self.with_connection(move |connection| {
            let mut statement=connection.prepare("SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch FROM requests WHERE status IN ('uncertain','running','recovering','reconnecting','accepted','sending') ORDER BY queue_sequence")?;
            let rows=statement.query_map([],read_request)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }).await
    }

    pub async fn mark_thread_requests(
        &self,
        thread_id: String,
        status: String,
        error: Option<String>,
    ) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute("UPDATE requests SET status=?2,error=?3,updated_at=?4 WHERE thread_id=?1 AND status IN ('running','recovering','reconnecting','accepted')",params![thread_id,status,error,unix_time()])?)
        }).await
    }

    pub async fn mark_turn_requests(
        &self,
        thread_id: String,
        turn_id: String,
        status: String,
        error: Option<String>,
    ) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute("UPDATE requests SET status=?3,error=?4,updated_at=?5 WHERE thread_id=?1 AND turn_id=?2 AND status NOT IN ('completed','failed','interrupted','cancelled')",params![thread_id,turn_id,status,error,unix_time()])?)
        }).await
    }

    pub async fn latest_status(
        &self,
        conversation_key: String,
        channel_id: String,
    ) -> Result<LatestStatus> {
        self.with_connection(move |connection| {
            let selected=connection.query_row("SELECT thread_id FROM conversation_sessions WHERE conversation_key=?1",params![conversation_key],|row|row.get(0)).optional()?;
            let latest=connection.query_row("SELECT request_uuid,discord_event_key,conversation_key,project_root,project_version,channel_id,input_channel_id,author_id,input_kind,input_body,thread_id,turn_id,item_id,client_user_message_id,status,error,queue_sequence,preference_patch FROM requests WHERE conversation_key=?1 ORDER BY queue_sequence DESC LIMIT 1",params![conversation_key],read_request).optional()?;
            let file=connection.query_row("SELECT conversation_key,project_root,project_version,original_path,destination_channel,status FROM file_deliveries WHERE conversation_key=?1 AND destination_channel=?2 ORDER BY created_at DESC LIMIT 1",params![conversation_key,channel_id],read_file_delivery).optional()?;
            let recovery: i64=connection.query_row("SELECT COUNT(*) FROM requests WHERE status IN ('recovering','reconnecting')",[],|row|row.get(0))?;
            let uncertain: i64=connection.query_row("SELECT COUNT(*) FROM requests WHERE status='uncertain' OR status='needs_attention'",[],|row|row.get(0))?;
            Ok(LatestStatus{selected_thread_id:selected,latest_request:latest,latest_file_delivery:file,recovery_count:recovery as usize,uncertain_count:uncertain as usize})
        }).await
    }

    pub async fn enqueue_outbox(&self, drafts: Vec<OutboxDraft>) -> Result<()> {
        self.enqueue_outbox_targets(drafts, false, Vec::new()).await
    }

    pub async fn enqueue_outbox_with_parent_copy(&self, drafts: Vec<OutboxDraft>) -> Result<()> {
        self.enqueue_outbox_targets(drafts, true, Vec::new()).await
    }

    pub async fn enqueue_outbox_with_parent_copy_and_thread_attachments(
        &self,
        drafts: Vec<OutboxDraft>,
        attachment_paths: Vec<String>,
    ) -> Result<()> {
        self.enqueue_outbox_targets(drafts, true, attachment_paths)
            .await
    }

    async fn enqueue_outbox_targets(
        &self,
        drafts: Vec<OutboxDraft>,
        include_parent_copy: bool,
        thread_attachment_paths: Vec<String>,
    ) -> Result<()> {
        let serialized_attachments = serde_json::to_string(&thread_attachment_paths)?;
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            let part_count = drafts.len();
            let targets = if include_parent_copy {
                let mut targets = Vec::with_capacity(part_count * 2);
                // Parent parts precede thread parts so each destination stays ordered and retryable.
                targets.extend(drafts.iter().cloned().map(|draft| (draft, true)));
                targets.extend(drafts.into_iter().map(|mut draft| {
                    draft.part_order += part_count;
                    (draft, false)
                }));
                targets
            } else {
                drafts
                    .into_iter()
                    .map(|draft| (draft, false))
                    .collect::<Vec<_>>()
            };
            for (draft, force_parent_channel) in targets {
                let attachment_paths = if include_parent_copy
                    && !force_parent_channel
                    && draft.part_order == part_count
                {
                    serialized_attachments.as_str()
                } else {
                    "[]"
                };
                tx.execute("INSERT INTO delivery_outbox(group_id,part_order,source_item_id,destination_channel,delivery_channel,destination_kind,recipient_user_id,body,attachment_paths,status,created_at) VALUES(?1,?2,?3,?4,CASE WHEN ?5 THEN NULL ELSE (SELECT discord_thread_id FROM turn_progress_messages WHERE thread_id||':'||turn_id=?1) END,?6,?7,?8,?9,'pending',?10) ON CONFLICT(group_id,part_order) DO NOTHING",params![draft.group_id,draft.part_order as i64,draft.source_item_id,draft.destination_channel,force_parent_channel,draft.destination_kind,draft.recipient_user_id,draft.body,attachment_paths,unix_time()])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn recover_outbox(&self) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute("UPDATE delivery_outbox SET status='uncertain',updated_at=?1 WHERE status='sending'",params![unix_time()])?)
        }).await
    }

    pub async fn pending_outbox(&self) -> Result<Vec<OutboxEntry>> {
        self.with_connection(move |connection| {
            let mut statement=connection.prepare("SELECT current.id,current.group_id,current.part_order,current.destination_channel,current.delivery_channel,current.destination_kind,current.recipient_user_id,current.body,current.attachment_paths FROM delivery_outbox current WHERE current.status='pending' AND NOT EXISTS(SELECT 1 FROM delivery_outbox previous WHERE previous.group_id=current.group_id AND previous.part_order<current.part_order AND previous.status!='delivered') ORDER BY current.created_at,current.group_id,current.part_order")?;
            let rows=statement.query_map([],read_outbox_entry)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }).await
    }

    pub async fn outbox_group_state(&self, group_id: String) -> Result<String> {
        self.with_connection(move |connection| {
            let state: String=connection.query_row("SELECT CASE WHEN COUNT(*)=0 THEN 'missing' WHEN SUM(status='uncertain')>0 THEN 'uncertain' WHEN SUM(status='failed')>0 THEN 'failed' WHEN SUM(status='delivered')=COUNT(*) THEN 'delivered' ELSE 'pending' END FROM delivery_outbox WHERE group_id=?1",params![group_id],|row|row.get(0))?;
            Ok(state)
        }).await
    }

    pub async fn set_outbox_state(
        &self,
        id: i64,
        state: String,
        discord_message_id: Option<String>,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute("UPDATE delivery_outbox SET status=?2,discord_message_id=?3,updated_at=?4 WHERE id=?1",params![id,state,discord_message_id,unix_time()])?;
            Ok(())
        }).await
    }

    pub async fn mark_outbox_group_uncertain(&self, group_id: String) -> Result<usize> {
        self.with_connection(move |connection| {
            Ok(connection.execute(
                "UPDATE delivery_outbox SET status='uncertain',updated_at=?2 WHERE group_id=?1 AND status='pending'",
                params![group_id, unix_time()],
            )?)
        })
        .await
    }

    #[cfg(test)]
    pub async fn record_file_delivery(
        &self,
        event_key: String,
        original_path: String,
        conversation_key: String,
        destination_channel: String,
    ) -> Result<bool> {
        let project_root = self.default_project_root.clone();
        self.with_connection(move |connection| {
            let inserted=connection.execute("INSERT INTO file_deliveries(event_key,conversation_key,project_root,project_version,original_path,destination_channel,status,created_at) VALUES(?1,?2,?3,0,?4,?5,'preparing',?6) ON CONFLICT(event_key) DO NOTHING",params![event_key,conversation_key,project_root,original_path,destination_channel,unix_time()])?;
            Ok(inserted==1)
        }).await
    }

    pub async fn mark_file_delivery(
        &self,
        event_key: String,
        status: String,
        discord_message_id: Option<String>,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute("UPDATE file_deliveries SET status=?2,discord_message_id=?3,updated_at=?4 WHERE event_key=?1",params![event_key,status,discord_message_id,unix_time()])?;
            Ok(())
        }).await
    }

    pub async fn recover_file_deliveries(&self) -> Result<usize> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            tx.execute("UPDATE file_deliveries SET status='failed',updated_at=?1 WHERE status='preparing'",params![unix_time()])?;
            let uncertain=tx.execute("UPDATE file_deliveries SET status='uncertain',updated_at=?1 WHERE status='sending'",params![unix_time()])?;
            tx.commit()?;
            Ok(uncertain)
        }).await
    }

    pub async fn record_runtime_event(
        &self,
        generation: String,
        server_version: String,
        kind: String,
        metadata: String,
    ) -> Result<()> {
        self.with_connection(move |connection| {
            connection.execute("INSERT INTO runtime_events(event_id,generation,server_version,kind,metadata,created_at) VALUES(?1,?2,?3,?4,?5,?6)",params![Uuid::new_v4().to_string(),generation,server_version,kind,metadata,unix_time()])?;
            Ok(())
        }).await
    }

    pub async fn recover_after_restart(&self) -> Result<(usize, usize)> {
        self.with_connection(move |connection| {
            let tx=connection.transaction()?;
            tx.execute("UPDATE requests SET status='queued',error=NULL,updated_at=?1 WHERE status='queue_preparing'",params![unix_time()])?;
            let failed=tx.execute("UPDATE requests SET status='failed',error='bridge restarted before App Server write',updated_at=?1 WHERE status IN ('received','preparing','prepared')",params![unix_time()])?;
            let uncertain=tx.execute("UPDATE requests SET status='uncertain',error='bridge restarted after a write may have started',updated_at=?1 WHERE status IN ('sending','creating')",params![unix_time()])?;
            tx.execute("UPDATE rpc_commands SET transport_state='uncertain',finished_at=?1 WHERE transport_state='sending'",params![unix_time()])?;
            tx.execute("UPDATE turns SET status='recovering',updated_at=?1 WHERE status IN ('running','active','inProgress')",params![unix_time()])?;
            tx.commit()?;
            Ok((failed,uncertain))
        }).await
    }
}

fn open_connection(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create database directory {}", parent.display()))?;
    }
    let connection = Connection::open(path)
        .with_context(|| format!("could not open state database {}", path.display()))?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    Ok(connection)
}

fn thread_preference_from_db(value: Option<String>, is_project_default: i64) -> ThreadPreference {
    if is_project_default != 0 {
        ThreadPreference::ProjectDefault
    } else if let Some(value) = value {
        ThreadPreference::Value(value)
    } else {
        ThreadPreference::Inherit
    }
}

fn thread_preference_to_db(preference: &ThreadPreference) -> (Option<String>, bool) {
    match preference {
        ThreadPreference::Inherit => (None, false),
        ThreadPreference::ProjectDefault => (None, true),
        ThreadPreference::Value(value) => (Some(value.clone()), false),
    }
}

fn initialize_schema(connection: &mut Connection, backend_id: &str) -> Result<()> {
    let has_meta: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        let table_count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if table_count > 0 {
            bail!(
                "existing state database is not a discodex App Server database; it will not be migrated"
            );
        }
    }
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);\
         CREATE TABLE IF NOT EXISTS conversation_projects(conversation_key TEXT PRIMARY KEY,channel_id TEXT NOT NULL,channel_kind TEXT NOT NULL,project_root TEXT NOT NULL,project_version INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL);\
         CREATE TABLE IF NOT EXISTS conversation_sessions(conversation_key TEXT PRIMARY KEY,channel_id TEXT NOT NULL,channel_kind TEXT NOT NULL,thread_id TEXT NOT NULL,updated_at INTEGER NOT NULL);\
         CREATE TABLE IF NOT EXISTS thread_preferences(thread_id TEXT PRIMARY KEY,model TEXT,model_is_default INTEGER NOT NULL DEFAULT 0,reasoning_effort TEXT,reasoning_effort_is_default INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL);\
         CREATE TABLE IF NOT EXISTS requests(request_uuid TEXT PRIMARY KEY,discord_event_key TEXT NOT NULL UNIQUE,conversation_key TEXT NOT NULL,project_root TEXT NOT NULL,project_version INTEGER NOT NULL,channel_id TEXT NOT NULL,input_channel_id TEXT NOT NULL DEFAULT '',author_id TEXT NOT NULL,input_kind TEXT NOT NULL,input_body TEXT NOT NULL,thread_id TEXT,turn_id TEXT,item_id TEXT,client_user_message_id TEXT NOT NULL UNIQUE,status TEXT NOT NULL,error TEXT,queue_sequence INTEGER NOT NULL DEFAULT 0,preference_patch TEXT NOT NULL DEFAULT '{}',created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL);\
         CREATE INDEX IF NOT EXISTS requests_by_turn ON requests(thread_id,turn_id,status);\
         CREATE TABLE IF NOT EXISTS rpc_commands(command_id TEXT PRIMARY KEY,request_uuid TEXT,generation TEXT NOT NULL,rpc_id TEXT NOT NULL,method TEXT NOT NULL,transport_state TEXT NOT NULL,response_id TEXT,created_at INTEGER NOT NULL,finished_at INTEGER,FOREIGN KEY(request_uuid) REFERENCES requests(request_uuid));\
         CREATE UNIQUE INDEX IF NOT EXISTS rpc_by_generation_id ON rpc_commands(generation,rpc_id);\
         CREATE TABLE IF NOT EXISTS turns(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,conversation_key TEXT,status TEXT NOT NULL,answer_available INTEGER NOT NULL DEFAULT 0,delivery_status TEXT NOT NULL DEFAULT 'pending',created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,PRIMARY KEY(thread_id,turn_id));\
         CREATE TABLE IF NOT EXISTS turn_progress_messages(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,channel_id TEXT,destination_kind TEXT,recipient_user_id TEXT,message_id TEXT,discord_thread_id TEXT,thread_state TEXT NOT NULL DEFAULT 'pending',stage INTEGER NOT NULL DEFAULT 0,plan_seen INTEGER NOT NULL DEFAULT 0,outcome TEXT NOT NULL DEFAULT 'running',create_state TEXT NOT NULL DEFAULT 'pending',rendered_stage INTEGER,rendered_plan_seen INTEGER,rendered_outcome TEXT,created_at INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL,summary_text TEXT NOT NULL DEFAULT '',rendered_summary_text TEXT,finalized INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(thread_id,turn_id));\
         CREATE TABLE IF NOT EXISTS progress_updates(id INTEGER PRIMARY KEY AUTOINCREMENT,thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,source_item_id TEXT NOT NULL,source_part INTEGER NOT NULL DEFAULT 0,conversation_key TEXT NOT NULL,destination_channel TEXT NOT NULL,destination_kind TEXT NOT NULL,recipient_user_id TEXT,body TEXT NOT NULL,dedupe_key TEXT NOT NULL,status TEXT NOT NULL,discord_message_id TEXT,created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,UNIQUE(thread_id,turn_id,source_item_id,source_part),UNIQUE(thread_id,turn_id,dedupe_key));\
         CREATE TABLE IF NOT EXISTS items(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,item_id TEXT NOT NULL,item_type TEXT NOT NULL,phase TEXT,client_user_message_id TEXT,body TEXT NOT NULL DEFAULT '',completed INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL,PRIMARY KEY(thread_id,turn_id,item_id));\
         CREATE INDEX IF NOT EXISTS items_by_client_id ON items(client_user_message_id);\
         CREATE TABLE IF NOT EXISTS request_attachments(attachment_id TEXT PRIMARY KEY,request_uuid TEXT NOT NULL,original_name TEXT NOT NULL,cache_path TEXT NOT NULL,mime_type TEXT,size_bytes INTEGER NOT NULL,retention_state TEXT NOT NULL DEFAULT 'active',FOREIGN KEY(request_uuid) REFERENCES requests(request_uuid));\
         CREATE TABLE IF NOT EXISTS delivery_outbox(id INTEGER PRIMARY KEY AUTOINCREMENT,group_id TEXT NOT NULL,part_order INTEGER NOT NULL,source_item_id TEXT NOT NULL,destination_channel TEXT NOT NULL,delivery_channel TEXT,destination_kind TEXT NOT NULL DEFAULT 'guild',recipient_user_id TEXT,body TEXT NOT NULL,attachment_paths TEXT NOT NULL DEFAULT '[]',status TEXT NOT NULL,discord_message_id TEXT,created_at INTEGER NOT NULL,updated_at INTEGER,UNIQUE(group_id,part_order));\
         CREATE TABLE IF NOT EXISTS file_deliveries(event_key TEXT PRIMARY KEY,conversation_key TEXT NOT NULL,project_root TEXT NOT NULL,project_version INTEGER NOT NULL,original_path TEXT NOT NULL,destination_channel TEXT NOT NULL,status TEXT NOT NULL,discord_message_id TEXT,created_at INTEGER NOT NULL,updated_at INTEGER);\
         CREATE TABLE IF NOT EXISTS runtime_events(event_id TEXT PRIMARY KEY,generation TEXT NOT NULL,server_version TEXT NOT NULL,kind TEXT NOT NULL,metadata TEXT NOT NULL,created_at INTEGER NOT NULL);"
    )?;
    ensure_column(
        connection,
        "turn_progress_messages",
        "summary_text",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        connection,
        "turn_progress_messages",
        "rendered_summary_text",
        "TEXT",
    )?;
    ensure_column(
        connection,
        "turn_progress_messages",
        "finalized",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        connection,
        "turn_progress_messages",
        "discord_thread_id",
        "TEXT",
    )?;
    ensure_column(
        connection,
        "turn_progress_messages",
        "thread_state",
        "TEXT NOT NULL DEFAULT 'pending'",
    )?;
    ensure_column(
        connection,
        "requests",
        "input_channel_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        connection,
        "requests",
        "queue_sequence",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        connection,
        "requests",
        "preference_patch",
        "TEXT NOT NULL DEFAULT '{}'",
    )?;
    ensure_column(connection, "delivery_outbox", "delivery_channel", "TEXT")?;
    ensure_column(
        connection,
        "delivery_outbox",
        "attachment_paths",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    connection.execute_batch(
        "UPDATE requests SET input_channel_id=channel_id WHERE input_channel_id='';\
         CREATE INDEX IF NOT EXISTS requests_queue_order ON requests(thread_id,conversation_key,status,queue_sequence);",
    )?;
    let tx = connection.transaction()?;
    for (key, value) in [
        ("schema_version", DB_SCHEMA_VERSION),
        ("backend_id", backend_id),
    ] {
        let existing: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key=?1", params![key], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(existing) = existing {
            if key == "schema_version"
                && matches!(existing.as_str(), "2" | "3" | "4" | "5")
                && value == "6"
            {
                if existing != "5" {
                    tx.execute("UPDATE turns SET delivery_status='legacy'", [])?;
                }
                tx.execute("UPDATE meta SET value=?2 WHERE key=?1", params![key, value])?;
                continue;
            }
            if !(key == "backend_id" && value.is_empty()) && existing != value {
                bail!(
                    "state database {key} does not match the current App Server daemon or schema; refusing to reuse it"
                );
            }
        } else {
            tx.execute(
                "INSERT INTO meta(key,value) VALUES(?1,?2)",
                params![key, value],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !names.iter().any(|name| name == column) {
        connection.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

fn read_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<RequestRecord> {
    Ok(RequestRecord {
        request_uuid: row.get(0)?,
        discord_event_key: row.get(1)?,
        conversation_key: row.get(2)?,
        project_root: row.get(3)?,
        project_version: row.get(4)?,
        channel_id: row.get(5)?,
        input_channel_id: row.get(6)?,
        author_id: row.get(7)?,
        input_kind: row.get(8)?,
        input_body: row.get(9)?,
        thread_id: row.get(10)?,
        turn_id: row.get(11)?,
        item_id: row.get(12)?,
        client_user_message_id: row.get(13)?,
        status: row.get(14)?,
        error: row.get(15)?,
        preference_patch: row.get(17)?,
    })
}

fn read_file_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileDeliveryRecord> {
    Ok(FileDeliveryRecord {
        #[cfg(test)]
        conversation_key: row.get(0)?,
        #[cfg(test)]
        project_root: row.get(1)?,
        #[cfg(test)]
        project_version: row.get(2)?,
        original_path: row.get(3)?,
        #[cfg(test)]
        destination_channel: row.get(4)?,
        status: row.get(5)?,
    })
}

fn same_stored_path(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn read_turn_progress_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnProgressMessage> {
    Ok(TurnProgressMessage {
        thread_id: row.get(0)?,
        turn_id: row.get(1)?,
        channel_id: row.get(2)?,
        destination_kind: row.get(3)?,
        recipient_user_id: row.get(4)?,
        message_id: row.get(5)?,
        discord_thread_id: row.get(6)?,
        thread_state: row.get(7)?,
        stage: row.get(8)?,
        plan_seen: row.get::<_, i64>(9)? != 0,
        outcome: row.get(10)?,
        create_state: row.get(11)?,
        rendered_stage: row.get(12)?,
        rendered_plan_seen: row.get::<_, Option<i64>>(13)?.map(|value| value != 0),
        rendered_outcome: row.get(14)?,
        summary_text: row.get(15)?,
        rendered_summary_text: row.get(16)?,
        finalized: row.get::<_, i64>(17)? != 0,
    })
}

fn read_outbox_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxEntry> {
    let serialized_attachments: String = row.get(8)?;
    let attachment_paths = serde_json::from_str(&serialized_attachments).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(OutboxEntry {
        id: row.get(0)?,
        group_id: row.get(1)?,
        part_order: row.get::<_, i64>(2)? as usize,
        destination_channel: row.get(3)?,
        delivery_channel: row.get(4)?,
        destination_kind: row.get(5)?,
        recipient_user_id: row.get(6)?,
        body: row.get(7)?,
        attachment_paths,
    })
}

fn read_progress_update(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProgressUpdateRecord> {
    Ok(ProgressUpdateRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        turn_id: row.get(2)?,
        source_item_id: row.get(3)?,
        source_part: row.get(4)?,
        conversation_key: row.get(5)?,
        destination_channel: row.get(6)?,
        destination_kind: row.get(7)?,
        recipient_user_id: row.get(8)?,
        body: row.get(9)?,
        status: row.get(10)?,
    })
}

fn is_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "interrupted" | "needs_attention" | "cancelled"
    )
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{BridgeStore, OutboxDraft, ProgressUpdateDraft, RequestInput, open_connection};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temp_db() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("discodex-store-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("temp directory");
        (root.clone(), root.join("state.sqlite"))
    }

    #[tokio::test]
    async fn schema_two_database_migrates_to_append_only_progress_updates() {
        let (root, path) = temp_db();
        let connection = rusqlite::Connection::open(&path).expect("create old database");
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 INSERT INTO meta(key,value) VALUES('schema_version','2'),('backend_id','test-backend');
                 CREATE TABLE turns(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,conversation_key TEXT,status TEXT NOT NULL,answer_available INTEGER NOT NULL DEFAULT 0,delivery_status TEXT NOT NULL DEFAULT 'pending',created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,PRIMARY KEY(thread_id,turn_id));
                 INSERT INTO turns(thread_id,turn_id,conversation_key,status,delivery_status,created_at,updated_at) VALUES('legacy-thread','legacy-turn','guild/123','completed','delivered',1,1);
                 CREATE TABLE turn_progress_messages(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,channel_id TEXT,destination_kind TEXT,recipient_user_id TEXT,message_id TEXT,stage INTEGER NOT NULL DEFAULT 0,plan_seen INTEGER NOT NULL DEFAULT 0,outcome TEXT NOT NULL DEFAULT 'running',create_state TEXT NOT NULL DEFAULT 'pending',rendered_stage INTEGER,rendered_plan_seen INTEGER,rendered_outcome TEXT,created_at INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL,PRIMARY KEY(thread_id,turn_id));",
            )
            .expect("create schema v2 fixture");
        drop(connection);

        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("migrate schema v2 database");
        let connection = open_connection(&path).expect("read migrated database");
        let version: String = connection
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("read schema version");
        assert_eq!(version, "6");
        let legacy_display: String = connection
            .query_row(
                "SELECT delivery_status FROM turns WHERE thread_id='legacy-thread' AND turn_id='legacy-turn'",
                [],
                |row| row.get(0),
            )
            .expect("migrated turn retains the legacy display mode");
        assert_eq!(legacy_display, "legacy");
        let columns = connection
            .prepare("PRAGMA table_info(turn_progress_messages)")
            .expect("read progress schema")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("list columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect columns");
        for column in [
            "discord_thread_id",
            "thread_state",
            "summary_text",
            "rendered_summary_text",
            "finalized",
        ] {
            assert!(columns.iter().any(|name| name == column));
        }
        let request_columns = connection
            .prepare("PRAGMA table_info(requests)")
            .expect("read request schema")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("list request columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect request columns");
        for column in ["input_channel_id", "queue_sequence", "preference_patch"] {
            assert!(request_columns.iter().any(|name| name == column));
        }
        let outbox_columns = connection
            .prepare("PRAGMA table_info(delivery_outbox)")
            .expect("read outbox schema")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("list outbox columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect outbox columns");
        assert!(outbox_columns.iter().any(|name| name == "delivery_channel"));
        assert!(outbox_columns.iter().any(|name| name == "attachment_paths"));
        let progress_table: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='progress_updates')",
                [],
                |row| row.get(0),
            )
            .expect("progress updates table exists");
        assert!(progress_table);
        drop(connection);
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn schema_five_upgrade_adds_attachment_paths_without_changing_turn_display() {
        let (root, path) = temp_db();
        let connection = rusqlite::Connection::open(&path).expect("create schema v5 database");
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 INSERT INTO meta(key,value) VALUES('schema_version','5'),('backend_id','test-backend');
                 CREATE TABLE turns(thread_id TEXT NOT NULL,turn_id TEXT NOT NULL,conversation_key TEXT,status TEXT NOT NULL,answer_available INTEGER NOT NULL DEFAULT 0,delivery_status TEXT NOT NULL DEFAULT 'pending',created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,PRIMARY KEY(thread_id,turn_id));
                 INSERT INTO turns(thread_id,turn_id,conversation_key,status,delivery_status,created_at,updated_at) VALUES('thread','turn','guild/123','completed','delivered',1,1);",
            )
            .expect("create schema v5 fixture");
        drop(connection);

        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("upgrade schema v5 database");
        let connection = open_connection(&path).expect("read upgraded database");
        let version: String = connection
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("read schema version");
        assert_eq!(version, "6");
        let delivery_status: String = connection
            .query_row(
                "SELECT delivery_status FROM turns WHERE thread_id='thread' AND turn_id='turn'",
                [],
                |row| row.get(0),
            )
            .expect("read existing turn display state");
        assert_eq!(delivery_status, "delivered");
        let outbox_columns = connection
            .prepare("PRAGMA table_info(delivery_outbox)")
            .expect("read outbox schema")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("list outbox columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect outbox columns");
        assert!(
            outbox_columns
                .iter()
                .any(|column| column == "attachment_paths")
        );
        drop(connection);
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn commentary_progress_is_idempotent_and_limited_per_turn() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let request_uuid = Uuid::new_v4().to_string();
        store
            .record_request(RequestInput {
                event_key: "progress:input".into(),
                request_uuid: request_uuid.clone(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-1".into()),
            })
            .await
            .expect("request");
        store
            .bind_turn(
                request_uuid,
                "thread-1".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await
            .expect("turn binding");
        let draft = ProgressUpdateDraft {
            thread_id: "thread-1".into(),
            turn_id: "turn-1".into(),
            source_item_id: "commentary-1".into(),
            source_part: 0,
            conversation_key: "guild/123".into(),
            destination_channel: "123".into(),
            destination_kind: "guild".into(),
            recipient_user_id: None,
            body: "확인한 결과는 정상입니다.".into(),
            dedupe_key: "확인한 결과는 정상입니다.".into(),
        };
        assert!(
            store
                .record_progress_update(draft.clone())
                .await
                .expect("first progress update")
        );
        assert!(
            !store
                .record_progress_update(draft.clone())
                .await
                .expect("same source must be idempotent")
        );
        let mut second_part = draft.clone();
        second_part.source_part = 1;
        second_part.body = "다음 단계도 확인합니다.".into();
        second_part.dedupe_key = second_part.body.clone();
        assert!(
            store
                .record_progress_update(second_part.clone())
                .await
                .expect("a later sentence from the same commentary item is a separate outbox part")
        );
        assert!(
            !store
                .record_progress_update(second_part)
                .await
                .expect("the same sentence part must be idempotent")
        );
        let mut duplicate = draft.clone();
        duplicate.source_item_id = "commentary-duplicate".into();
        assert!(
            !store
                .record_progress_update(duplicate)
                .await
                .expect("duplicate body must be suppressed")
        );

        for index in 3..13 {
            let mut next = draft.clone();
            next.source_item_id = format!("commentary-{index}");
            next.body = format!("서로 다른 확인 결과 {index}입니다.");
            next.dedupe_key = next.body.clone();
            assert!(
                store
                    .record_progress_update(next)
                    .await
                    .expect("progress update within cap")
            );
        }
        let mut capped = draft;
        capped.source_item_id = "commentary-over-cap".into();
        capped.body = "13번째 업데이트입니다.".into();
        capped.dedupe_key = capped.body.clone();
        assert!(
            !store
                .record_progress_update(capped)
                .await
                .expect("per-turn cap")
        );
        let pending = store
            .pending_progress_updates()
            .await
            .expect("pending rows");
        assert_eq!(pending.len(), 12);
        assert_eq!(pending[0].source_item_id, "commentary-1");
        assert_eq!(pending[0].source_part, 0);
        assert_eq!(pending[1].source_item_id, "commentary-1");
        assert_eq!(pending[1].source_part, 1);
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn commentary_progress_rejects_mismatched_conversation_and_destination() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let request_uuid = Uuid::new_v4().to_string();
        store
            .record_request(RequestInput {
                event_key: "progress:input".into(),
                request_uuid: request_uuid.clone(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 7,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-1".into()),
            })
            .await
            .expect("request");
        store
            .bind_turn(
                request_uuid,
                "thread-1".into(),
                "turn-1".into(),
                "guild/123".into(),
            )
            .await
            .expect("turn binding");
        for (conversation_key, destination_channel) in
            [("guild/other", "123"), ("guild/123", "999")]
        {
            assert!(
                !store
                    .record_progress_update(ProgressUpdateDraft {
                        thread_id: "thread-1".into(),
                        turn_id: "turn-1".into(),
                        source_item_id: format!("item-{destination_channel}"),
                        source_part: 0,
                        conversation_key: conversation_key.into(),
                        destination_channel: destination_channel.into(),
                        destination_kind: "guild".into(),
                        recipient_user_id: None,
                        body: format!("확인 결과 {destination_channel}"),
                        dedupe_key: format!("확인 결과 {destination_channel}"),
                    })
                    .await
                    .expect("mismatched destination rejected")
            );
        }
        assert!(
            store
                .pending_progress_updates()
                .await
                .expect("no rows")
                .is_empty()
        );
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn duplicate_discord_event_returns_the_original_request() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let input = RequestInput {
            event_key: "message:42".into(),
            request_uuid: "uuid-1".into(),
            conversation_key: "channel:9".into(),
            channel_id: 9,
            author_id: 7,
            input_kind: "text".into(),
            body: "hello".into(),
            thread_id: None,
        };
        let (first, inserted) = store
            .record_request(input.clone())
            .await
            .expect("first request");
        assert!(inserted);
        assert_eq!(first.status, "received");
        let (second, inserted) = store
            .record_request(input)
            .await
            .expect("duplicate request");
        assert!(!inserted);
        assert_eq!(first.request_uuid, second.request_uuid);
        assert_eq!(first.client_user_message_id, second.client_user_message_id);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn identical_input_bodies_are_correlated_by_client_message_id() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let mut requests = Vec::new();
        for (event, uuid) in [("message:1", "request-1"), ("message:2", "request-2")] {
            let (request, inserted) = store
                .record_request(RequestInput {
                    event_key: event.into(),
                    request_uuid: uuid.into(),
                    conversation_key: "channel:9".into(),
                    channel_id: 9,
                    author_id: 7,
                    input_kind: "text".into(),
                    body: "same synthetic body".into(),
                    thread_id: Some("thread-1".into()),
                })
                .await
                .expect("record request");
            assert!(inserted);
            requests.push(request);
        }

        for (index, request) in requests.iter().enumerate() {
            store
                .record_item(
                    "thread-1".into(),
                    "turn-1".into(),
                    format!("item-{}", index + 1),
                    "userMessage".into(),
                    None,
                    Some(request.client_user_message_id.clone()),
                    "same synthetic body".into(),
                    true,
                )
                .await
                .expect("correlate user item");
        }

        let correlated = store
            .requests_for_turn("thread-1".into(), "turn-1".into())
            .await
            .expect("requests for turn");
        assert_eq!(correlated.len(), 2);
        assert_ne!(
            correlated[0].client_user_message_id,
            correlated[1].client_user_message_id
        );
        assert_ne!(correlated[0].item_id, correlated[1].item_id);
        assert!(
            correlated
                .iter()
                .all(|request| request.input_body == "same synthetic body")
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn late_turn_binding_preserves_a_terminal_event() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "interaction:early-completion".into(),
                request_uuid: "request-early-completion".into(),
                conversation_key: "channel:9".into(),
                channel_id: 9,
                author_id: 7,
                input_kind: "new".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-1".into()),
            })
            .await
            .expect("record request");
        assert!(inserted);

        store
            .record_turn_event("thread-1".into(), "turn-1".into(), "completed".into())
            .await
            .expect("record completion before RPC response");
        store
            .bind_turn(
                request.request_uuid,
                "thread-1".into(),
                "turn-1".into(),
                "channel:9".into(),
            )
            .await
            .expect("bind late RPC response");

        let turn_state = {
            let connection = open_connection(&path).expect("reopen database");
            connection
                .query_row(
                    "SELECT status FROM turns WHERE thread_id='thread-1' AND turn_id='turn-1'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .expect("read turn state")
        };
        assert_eq!(turn_state, "completed");
        assert!(
            store
                .active_turn("thread-1".into())
                .await
                .expect("read active turn")
                .is_none()
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn changing_default_session_preserves_inflight_request_destination() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let (request, inserted) = store
            .record_request(RequestInput {
                event_key: "message:destination-stability".into(),
                request_uuid: "request-destination-stability".into(),
                conversation_key: "guild/123".into(),
                channel_id: 123,
                author_id: 456,
                input_kind: "message".into(),
                body: "synthetic input".into(),
                thread_id: Some("thread-original".into()),
            })
            .await
            .expect("record request");
        assert!(inserted);
        store
            .bind_turn(
                request.request_uuid,
                "thread-original".into(),
                "turn-original".into(),
                "guild/123".into(),
            )
            .await
            .expect("bind original turn");
        store
            .select_thread(
                "guild/123".into(),
                "thread-new-default".into(),
                "123".into(),
                "guild".into(),
            )
            .await
            .expect("change default selection");

        assert_eq!(
            store
                .selected_thread("guild/123".into())
                .await
                .expect("read changed default selection"),
            Some("thread-new-default".into())
        );
        let active = store
            .active_turn("thread-original".into())
            .await
            .expect("read original active turn")
            .expect("original turn remains active");
        assert_eq!(active.conversation_key.as_deref(), Some("guild/123"));
        let requests = store
            .requests_for_turn("thread-original".into(), "turn-original".into())
            .await
            .expect("read original turn requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].channel_id, "123");
        assert_eq!(requests[0].author_id, "456");
        assert_eq!(requests[0].conversation_key, "guild/123");
        assert_eq!(requests[0].thread_id.as_deref(), Some("thread-original"));

        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn outbox_is_idempotent_keeps_its_destination_and_preserves_part_order() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        let drafts = vec![
            OutboxDraft {
                group_id: "thread:turn".into(),
                part_order: 0,
                source_item_id: "answer".into(),
                destination_channel: "10".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "first".into(),
            },
            OutboxDraft {
                group_id: "thread:turn".into(),
                part_order: 1,
                source_item_id: "answer".into(),
                destination_channel: "10".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "second".into(),
            },
        ];
        store
            .enqueue_outbox(drafts.clone())
            .await
            .expect("first enqueue");
        let mut replay = drafts;
        replay[0].destination_channel = "99".into();
        replay[0].body = "changed".into();
        store
            .enqueue_outbox(replay)
            .await
            .expect("duplicate enqueue");

        let pending = store.pending_outbox().await.expect("pending outbox");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].part_order, 0);
        assert_eq!(pending[0].destination_channel, "10");
        assert_eq!(pending[0].body, "first");

        store
            .set_outbox_state(pending[0].id, "delivered".into(), Some("message-1".into()))
            .await
            .expect("deliver first part");
        let next = store.pending_outbox().await.expect("next outbox part");
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].part_order, 1);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn markdown_attachments_are_persisted_only_on_thread_outbox_parts() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        store
            .ensure_turn_progress_message(
                "app-thread".into(),
                "turn-1".into(),
                "10".into(),
                "guild".into(),
                None,
            )
            .await
            .expect("progress message");
        assert!(
            store
                .claim_turn_progress_message_creation("app-thread".into(), "turn-1".into())
                .await
                .expect("claim progress message")
        );
        store
            .mark_turn_progress_message_created(
                "app-thread".into(),
                "turn-1".into(),
                "parent-answer".into(),
                0,
                false,
                "running".into(),
                "summary".into(),
            )
            .await
            .expect("mark parent answer created");
        store
            .mark_discord_thread_created("app-thread".into(), "turn-1".into(), "20".into())
            .await
            .expect("bind work thread");

        let drafts = vec![
            OutboxDraft {
                group_id: "app-thread:turn-1".into(),
                part_order: 0,
                source_item_id: "final-answer".into(),
                destination_channel: "10".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "first answer part".into(),
            },
            OutboxDraft {
                group_id: "app-thread:turn-1".into(),
                part_order: 1,
                source_item_id: "final-answer".into(),
                destination_channel: "10".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "second answer part".into(),
            },
        ];
        store
            .enqueue_outbox_with_parent_copy_and_thread_attachments(
                drafts,
                vec!["C:\\project\\README.md".into()],
            )
            .await
            .expect("enqueue parent, thread, and Markdown attachment");

        let parent_first = store.pending_outbox().await.expect("parent first part");
        assert_eq!(parent_first[0].delivery_channel, None);
        assert!(parent_first[0].attachment_paths.is_empty());
        store
            .set_outbox_state(
                parent_first[0].id,
                "delivered".into(),
                Some("parent-1".into()),
            )
            .await
            .expect("deliver parent first part");

        let parent_second = store.pending_outbox().await.expect("parent second part");
        assert_eq!(parent_second[0].delivery_channel, None);
        assert!(parent_second[0].attachment_paths.is_empty());
        store
            .set_outbox_state(
                parent_second[0].id,
                "delivered".into(),
                Some("parent-2".into()),
            )
            .await
            .expect("deliver parent second part");

        let thread_first = store.pending_outbox().await.expect("thread first part");
        assert_eq!(thread_first[0].delivery_channel.as_deref(), Some("20"));
        assert_eq!(
            thread_first[0].attachment_paths,
            vec!["C:\\project\\README.md"]
        );
        store
            .set_outbox_state(
                thread_first[0].id,
                "delivered".into(),
                Some("thread-1".into()),
            )
            .await
            .expect("deliver thread first part");

        let thread_second = store.pending_outbox().await.expect("thread second part");
        assert_eq!(thread_second[0].delivery_channel.as_deref(), Some("20"));
        assert!(thread_second[0].attachment_paths.is_empty());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn restart_recovery_separates_unsent_from_uncertain_writes() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        for (event, uuid, status) in [
            ("message:1", "unsent", "preparing"),
            ("message:2", "inflight", "sending"),
            ("message:3", "queued", "queued"),
        ] {
            store
                .record_request(RequestInput {
                    event_key: event.into(),
                    request_uuid: uuid.into(),
                    conversation_key: "channel:9".into(),
                    channel_id: 9,
                    author_id: 7,
                    input_kind: "text".into(),
                    body: "synthetic".into(),
                    thread_id: Some("thread-1".into()),
                })
                .await
                .expect("record request");
            store
                .mark_request(uuid.into(), status.into(), None)
                .await
                .expect("set request state");
        }
        assert!(
            store
                .claim_queued_request("queued".into())
                .await
                .expect("claim queued request")
        );

        let (failed, uncertain) = store.recover_after_restart().await.expect("recover state");
        assert_eq!((failed, uncertain), (1, 1));
        let recoverable = store
            .recoverable_requests()
            .await
            .expect("recoverable requests");
        assert_eq!(recoverable.len(), 1);
        assert_eq!(recoverable[0].request_uuid, "inflight");
        assert_eq!(recoverable[0].status, "uncertain");
        let queued = store
            .next_queued_request("thread-1".into(), "channel:9".into())
            .await
            .expect("queued request is restored")
            .expect("queued input remains ready");
        assert_eq!(queued.request_uuid, "queued");
        assert_eq!(queued.status, "queued");
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn restart_recovery_does_not_requeue_ambiguous_outbox_or_file_sends() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        store
            .enqueue_outbox(vec![
                OutboxDraft {
                    group_id: "thread:turn".into(),
                    part_order: 0,
                    source_item_id: "answer".into(),
                    destination_channel: "10".into(),
                    destination_kind: "guild".into(),
                    recipient_user_id: None,
                    body: "first".into(),
                },
                OutboxDraft {
                    group_id: "thread:turn".into(),
                    part_order: 1,
                    source_item_id: "answer".into(),
                    destination_channel: "10".into(),
                    destination_kind: "guild".into(),
                    recipient_user_id: None,
                    body: "second".into(),
                },
            ])
            .await
            .expect("enqueue outbox");
        let first = store.pending_outbox().await.expect("pending outbox");
        assert_eq!(first.len(), 1);
        store
            .set_outbox_state(first[0].id, "sending".into(), None)
            .await
            .expect("mark outbox send started");

        assert!(
            store
                .record_file_delivery(
                    "file:prepare".into(),
                    "prepare.txt".into(),
                    "guild/10".into(),
                    "11".into(),
                )
                .await
                .expect("record preparing file")
        );
        assert!(
            store
                .record_file_delivery(
                    "file:send".into(),
                    "sending.txt".into(),
                    "guild/10".into(),
                    "12".into(),
                )
                .await
                .expect("record sending file")
        );
        store
            .mark_file_delivery("file:send".into(), "sending".into(), None)
            .await
            .expect("mark file send started");

        assert_eq!(store.recover_outbox().await.expect("recover outbox"), 1);
        assert_eq!(
            store
                .pending_outbox()
                .await
                .expect("pending after restart")
                .len(),
            0
        );
        assert_eq!(
            store
                .outbox_group_state("thread:turn".into())
                .await
                .expect("outbox group state"),
            "uncertain"
        );
        assert_eq!(
            store
                .recover_file_deliveries()
                .await
                .expect("recover files"),
            1
        );
        let preparing = store
            .latest_status("guild/10".into(), "11".into())
            .await
            .expect("preparing file status")
            .latest_file_delivery
            .expect("preparing file row");
        let sending = store
            .latest_status("guild/10".into(), "12".into())
            .await
            .expect("sending file status")
            .latest_file_delivery
            .expect("sending file row");
        assert_eq!(preparing.status, "failed");
        assert_eq!(sending.status, "uncertain");
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn local_submission_failures_separate_prewrite_from_uncertain_states() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        for (event, uuid, status) in [
            ("preparing", "prewrite", "preparing"),
            ("creating", "creating", "creating"),
            ("sending", "sending", "sending"),
        ] {
            store
                .record_request(RequestInput {
                    event_key: event.into(),
                    request_uuid: uuid.into(),
                    conversation_key: format!("guild/{uuid}"),
                    channel_id: 42,
                    author_id: 7,
                    input_kind: "synthetic".into(),
                    body: "synthetic".into(),
                    thread_id: None,
                })
                .await
                .expect("record request");
            store
                .mark_request(uuid.into(), status.into(), None)
                .await
                .expect("set request status");
            store
                .settle_submission_failure(uuid.into(), "synthetic failure".into())
                .await
                .expect("settle request failure");
        }
        for (uuid, expected) in [
            ("prewrite", "failed"),
            ("creating", "uncertain"),
            ("sending", "uncertain"),
        ] {
            let status = store
                .latest_status(format!("guild/{uuid}"), "42".into())
                .await
                .expect("request status")
                .latest_request
                .expect("request row")
                .status;
            assert_eq!(status, expected);
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn turn_progress_is_unique_by_turn_and_keeps_its_original_destination() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        assert!(
            store
                .record_turn_progress_stage("thread-1".into(), "turn-1".into(), 2, true)
                .await
                .expect("record tool stage")
        );
        let progress = store
            .ensure_turn_progress_message(
                "thread-1".into(),
                "turn-1".into(),
                "42".into(),
                "guild".into(),
                None,
            )
            .await
            .expect("create progress row");
        assert_eq!(progress.stage, 2);
        assert!(progress.plan_seen);
        let reused = store
            .ensure_turn_progress_message(
                "thread-1".into(),
                "turn-1".into(),
                "99".into(),
                "guild".into(),
                None,
            )
            .await
            .expect("reuse same turn row");
        assert_eq!(reused.channel_id.as_deref(), Some("42"));
        assert!(
            store
                .claim_turn_progress_message_creation("thread-1".into(), "turn-1".into())
                .await
                .expect("claim message creation")
        );
        assert!(
            !store
                .claim_turn_progress_message_creation("thread-1".into(), "turn-1".into())
                .await
                .expect("claim is idempotent")
        );
        store
            .mark_turn_progress_message_created(
                "thread-1".into(),
                "turn-1".into(),
                "message-5".into(),
                2,
                true,
                "running".into(),
                "".into(),
            )
            .await
            .expect("store Discord message ID");
        store
            .ensure_turn_progress_message(
                "thread-1".into(),
                "turn-1".into(),
                "99".into(),
                "guild".into(),
                None,
            )
            .await
            .expect("steer reuses turn progress row");
        let progress = store
            .turn_progress_message("thread-1".into(), "turn-1".into())
            .await
            .expect("read progress")
            .expect("progress exists");
        assert_eq!(progress.channel_id.as_deref(), Some("42"));
        assert_eq!(progress.message_id.as_deref(), Some("message-5"));
        assert_eq!(progress.create_state, "created");
        assert_eq!(progress.rendered_stage, Some(2));
        assert_eq!(progress.rendered_plan_seen, Some(true));
        assert_eq!(progress.rendered_outcome.as_deref(), Some("running"));
        assert_eq!(progress.rendered_summary_text.as_deref(), Some(""));
        assert!(
            store
                .pending_turn_progress_messages()
                .await
                .expect("no unapplied progress state")
                .is_empty()
        );
        assert!(
            store
                .record_turn_progress_summary(
                    "thread-1".into(),
                    "turn-1".into(),
                    "관련 설정 파일을 찾고 변경 위치를 확인합니다.".into(),
                )
                .await
                .expect("record safe reasoning summary")
        );
        store
            .mark_turn_progress_message_edited(
                "thread-1".into(),
                "turn-1".into(),
                "message-5".into(),
                2,
                true,
                "running".into(),
                "관련 설정 파일을 찾고 변경 위치를 확인합니다.".into(),
            )
            .await
            .expect("acknowledge summary edit");
        assert!(
            store
                .pending_turn_progress_messages()
                .await
                .expect("summary edit is synchronized")
                .is_empty()
        );
        assert!(
            store
                .set_turn_progress_outcome("thread-1".into(), "turn-1".into(), "failed".into(),)
                .await
                .expect("record failure outcome")
        );
        assert_eq!(
            store
                .pending_turn_progress_messages()
                .await
                .expect("find terminal progress state awaiting edit")
                .len(),
            1
        );
        store
            .mark_turn_progress_message_edited(
                "thread-1".into(),
                "turn-1".into(),
                "message-5".into(),
                2,
                true,
                "failed".into(),
                "관련 설정 파일을 찾고 변경 위치를 확인합니다.".into(),
            )
            .await
            .expect("record failure edit acknowledgement");
        assert!(
            store
                .pending_turn_progress_messages()
                .await
                .expect("terminal edit is synchronized")
                .is_empty()
        );
        store
            .enqueue_outbox(vec![OutboxDraft {
                group_id: "thread-1:turn-1".into(),
                part_order: 0,
                source_item_id: "answer-item".into(),
                destination_channel: "42".into(),
                destination_kind: "guild".into(),
                recipient_user_id: None,
                body: "final answer".into(),
            }])
            .await
            .expect("stage final answer");
        let entry = store
            .pending_outbox()
            .await
            .expect("read final answer")
            .into_iter()
            .next()
            .expect("outbox entry exists");
        store
            .mark_outbox_delivered_by_edit(
                entry.id,
                "thread-1".into(),
                "turn-1".into(),
                "message-5".into(),
            )
            .await
            .expect("atomically finalize edited answer and outbox");
        assert_eq!(
            store
                .outbox_group_state("thread-1:turn-1".into())
                .await
                .expect("read delivery state"),
            "delivered"
        );
        assert!(
            store
                .turn_progress_message("thread-1".into(), "turn-1".into())
                .await
                .expect("read progress after final answer")
                .expect("progress exists")
                .finalized
        );
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn interrupted_progress_creation_becomes_uncertain_and_is_not_retried() {
        let (root, path) = temp_db();
        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("store");
        store
            .ensure_turn_progress_message(
                "thread-2".into(),
                "turn-2".into(),
                "52".into(),
                "dm".into(),
                Some("7".into()),
            )
            .await
            .expect("create progress row");
        assert!(
            store
                .claim_turn_progress_message_creation("thread-2".into(), "turn-2".into())
                .await
                .expect("claim message creation")
        );
        drop(store);

        let store = BridgeStore::open(&path, &root, "test-backend")
            .await
            .expect("reopen store");
        assert_eq!(
            store
                .recover_turn_progress_message_creations()
                .await
                .expect("recover creating row"),
            1
        );
        assert!(
            !store
                .claim_turn_progress_message_creation("thread-2".into(), "turn-2".into())
                .await
                .expect("do not retry uncertain creation")
        );
        let progress = store
            .turn_progress_message("thread-2".into(), "turn-2".into())
            .await
            .expect("read recovered progress")
            .expect("progress exists");
        assert_eq!(progress.create_state, "uncertain");
        assert_eq!(progress.message_id, None);
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn project_and_selected_session_are_isolated_per_conversation() {
        let (root, path) = temp_db();
        let default = root.join("default-project");
        let first_project = root.join("first-project");
        let second_project = root.join("second-project");
        std::fs::create_dir_all(&default).expect("create default project");
        std::fs::create_dir_all(&first_project).expect("create first project");
        std::fs::create_dir_all(&second_project).expect("create second project");
        let store = BridgeStore::open(&path, &default, "test-backend")
            .await
            .expect("open central store");
        let initial_a = store
            .conversation_project(
                "guild/101".into(),
                "101".into(),
                "guild".into(),
                default.to_string_lossy().into_owned(),
            )
            .await
            .expect("initialize first conversation");
        let initial_b = store
            .conversation_project(
                "guild/202".into(),
                "202".into(),
                "guild".into(),
                default.to_string_lossy().into_owned(),
            )
            .await
            .expect("initialize second conversation");
        assert_eq!(initial_a.project_version, 0);
        assert_eq!(initial_b, initial_a);
        assert!(
            store
                .select_thread_in_project(
                    "guild/101".into(),
                    "session-a".into(),
                    "101".into(),
                    "guild".into(),
                    default.to_string_lossy().into_owned(),
                    0,
                )
                .await
                .expect("select first session")
        );

        let selected = store
            .set_conversation_project(
                "guild/101".into(),
                "101".into(),
                "guild".into(),
                first_project.to_string_lossy().into_owned(),
                0,
                default.to_string_lossy().into_owned(),
            )
            .await
            .expect("switch first project")
            .expect("version matches");
        assert_eq!(selected.project_version, 1);
        assert_eq!(
            store
                .selected_thread("guild/101".into())
                .await
                .expect("read first session"),
            None
        );
        assert_eq!(
            store
                .conversation_project(
                    "guild/202".into(),
                    "202".into(),
                    "guild".into(),
                    default.to_string_lossy().into_owned(),
                )
                .await
                .expect("read second project"),
            initial_b
        );
        assert!(
            store
                .set_conversation_project(
                    "guild/101".into(),
                    "101".into(),
                    "guild".into(),
                    second_project.to_string_lossy().into_owned(),
                    0,
                    default.to_string_lossy().into_owned(),
                )
                .await
                .expect("check stale project version")
                .is_none()
        );
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn request_and_file_records_keep_their_receipt_project_after_restart() {
        let (root, path) = temp_db();
        let first_project = root.join("project-one");
        let second_project = root.join("project-two");
        std::fs::create_dir_all(&first_project).expect("create first project");
        std::fs::create_dir_all(&second_project).expect("create second project");
        let store = BridgeStore::open(&path, &first_project, "test-backend")
            .await
            .expect("open central store");
        let first_path = first_project.to_string_lossy().into_owned();
        let second_path = second_project.to_string_lossy().into_owned();
        let (request, inserted) = store
            .record_request_in_project(
                RequestInput {
                    event_key: "message:project-snapshot".into(),
                    request_uuid: "request-project-snapshot".into(),
                    conversation_key: "guild/303".into(),
                    channel_id: 303,
                    author_id: 404,
                    input_kind: "new".into(),
                    body: "synthetic request".into(),
                    thread_id: None,
                },
                first_path.clone(),
                0,
            )
            .await
            .expect("record request at receipt project");
        assert!(inserted);
        assert_eq!(request.project_root, first_path);
        store
            .mark_request(request.request_uuid.clone(), "sending".into(), None)
            .await
            .expect("mark input write in flight");
        assert!(
            store
                .record_file_delivery_in_project(
                    "file:project-snapshot".into(),
                    first_project
                        .join("report.txt")
                        .to_string_lossy()
                        .into_owned(),
                    "303".into(),
                    "guild/303".into(),
                    first_project.to_string_lossy().into_owned(),
                    0,
                )
                .await
                .expect("record file delivery at receipt project")
        );
        assert!(
            store
                .set_conversation_project(
                    "guild/303".into(),
                    "303".into(),
                    "guild".into(),
                    second_path,
                    0,
                    first_project.to_string_lossy().into_owned(),
                )
                .await
                .expect("switch project after receipt")
                .is_some()
        );

        let file = store
            .file_delivery_by_event_key("file:project-snapshot".into())
            .await
            .expect("read file delivery")
            .expect("file record exists");
        assert_eq!(file.conversation_key, "guild/303");
        assert_eq!(file.project_root, first_project.to_string_lossy());
        assert_eq!(file.project_version, 0);
        assert_eq!(file.destination_channel, "303");

        drop(store);
        let store = BridgeStore::open(&path, &first_project, "test-backend")
            .await
            .expect("reopen central store after restart");
        let (failed, uncertain) = store
            .recover_after_restart()
            .await
            .expect("recover the in-flight input");
        assert_eq!((failed, uncertain), (0, 1));
        let recovered = store
            .recoverable_requests()
            .await
            .expect("read recoverable request");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].project_root, first_project.to_string_lossy());
        assert_eq!(recovered[0].project_version, 0);
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
