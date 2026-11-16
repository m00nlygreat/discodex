use anyhow::{Context, Result, anyhow};
use rusqlite::params;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize)]
pub struct SchemaReport {
    pub state_database_readable: bool,
    pub history_database_readable: bool,
    pub turn_table_present: bool,
    pub item_table_present: bool,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct ObservedTurn {
    pub turn_id: String,
    pub input_item_id: String,
    pub input_kind: String,
    pub status: String,
    pub final_item_id: Option<String>,
    pub final_text: Option<String>,
    pub commentary_item_id: Option<String>,
    pub commentary_text: Option<String>,
}

pub enum PromptObservation {
    Pending,
    Ambiguous,
    Matched(ObservedTurn),
}

pub fn inspect_schema(codex_home: &Path) -> SchemaReport {
    let state_database_readable = open_read_only(&codex_home.join("state_5.sqlite")).is_ok();
    let history_path = codex_home.join("thread_history_1.sqlite");
    let history_database_readable = open_read_only(&history_path).is_ok();
    let (turn_table_present, item_table_present) = if history_database_readable {
        match open_read_only(&history_path) {
            Ok(connection) => (
                table_exists(&connection, "thread_turns").unwrap_or(false),
                table_exists(&connection, "thread_items").unwrap_or(false),
            ),
            Err(_) => (false, false),
        }
    } else {
        (false, false)
    };
    SchemaReport {
        state_database_readable,
        history_database_readable,
        turn_table_present,
        item_table_present,
    }
}

pub fn max_rollout_ordinal(database: &Path, thread_id: &str) -> Result<i64> {
    let connection = open_read_only(database)?;
    connection
        .query_row(
            "SELECT COALESCE(MAX(rollout_ordinal), -1) FROM thread_items WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .context("could not read the test session history cursor")
}

pub fn latest_turn_status(database: &Path, thread_id: &str) -> Result<Option<String>> {
    let connection = open_read_only(database)?;
    connection
        .query_row(
            "SELECT status FROM thread_turns WHERE thread_id = ?1 ORDER BY rollout_ordinal DESC LIMIT 1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .context("could not read the caller's latest turn status")
}

#[cfg(feature = "probe")]
pub fn has_commentary_marker(
    database: &Path,
    thread_id: &str,
    turn_id: &str,
    marker: &str,
) -> Result<bool> {
    let connection = open_read_only(database)?;
    let mut statement = connection
        .prepare(
            "SELECT item_json FROM thread_items \
             WHERE thread_id = ?1 AND turn_id = ?2 AND item_type = 'agentMessage' \
             ORDER BY rollout_ordinal",
        )
        .context("could not prepare the read-only commentary query")?;
    let rows = statement
        .query_map(params![thread_id, turn_id], |row| row.get::<_, String>(0))
        .context("could not read commentary items")?;
    for row in rows {
        let raw = row.context("invalid commentary history row")?;
        let item: Value =
            serde_json::from_str(&raw).context("commentary item was not valid JSON")?;
        if item.get("phase").and_then(Value::as_str) == Some("commentary")
            && item
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(marker))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(any(test, feature = "probe"))]
pub fn observe_prompt(
    database: &Path,
    thread_id: &str,
    prompt: &str,
    baseline: i64,
    expected_turn_id: Option<&str>,
    expected_input_item_id: Option<&str>,
) -> Result<Option<ObservedTurn>> {
    match observe_prompt_detailed(
        database,
        thread_id,
        prompt,
        baseline,
        expected_turn_id,
        expected_input_item_id,
    )? {
        PromptObservation::Matched(turn) => Ok(Some(turn)),
        PromptObservation::Pending | PromptObservation::Ambiguous => Ok(None),
    }
}

pub fn observe_prompt_detailed(
    database: &Path,
    thread_id: &str,
    prompt: &str,
    baseline: i64,
    expected_turn_id: Option<&str>,
    expected_input_item_id: Option<&str>,
) -> Result<PromptObservation> {
    let connection = open_read_only(database)?;
    let matched = {
        let mut statement = connection
            .prepare(
                "SELECT turn_id, item_id, item_type, item_json \
                 FROM thread_items \
                 WHERE thread_id = ?1 AND rollout_ordinal > ?2 \
                   AND item_type IN ('userMessage', 'functionCallOutput') \
                   AND (?3 IS NULL OR turn_id = ?3) \
                   AND (?4 IS NULL OR item_id = ?4) \
                 ORDER BY rollout_ordinal",
            )
            .context("could not prepare the read-only history query")?;
        let rows = statement
            .query_map(
                params![
                    thread_id,
                    baseline,
                    expected_turn_id,
                    expected_input_item_id
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .context("could not read the read-only history query")?;
        let mut matched = None;
        let mut ambiguous = false;
        for row in rows {
            let (turn_id, item_id, kind, raw_item) = row.context("invalid history row")?;
            let item: Value =
                serde_json::from_str(&raw_item).context("history item was not valid JSON")?;
            if extracted_user_text(&item).as_deref() == Some(prompt) {
                if matched.is_some() {
                    ambiguous = true;
                    break;
                }
                matched = Some((turn_id, item_id, kind));
            }
        }
        (matched, ambiguous)
    };
    let (matched, ambiguous) = matched;
    if ambiguous {
        return Ok(PromptObservation::Ambiguous);
    }
    let Some((turn_id, input_item_id, input_kind)) = matched else {
        return Ok(PromptObservation::Pending);
    };

    let (status, final_item_id) = connection
        .query_row(
            "SELECT status, final_agent_item_id FROM thread_turns WHERE thread_id = ?1 AND turn_id = ?2",
            params![thread_id, turn_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .context("could not read the observed turn status")?
        .ok_or_else(|| anyhow!("matching input has no corresponding turn"))?;
    let final_text = match final_item_id.as_deref() {
        Some(final_id) => connection
            .query_row(
                "SELECT item_json FROM thread_items WHERE thread_id = ?1 AND turn_id = ?2 AND item_id = ?3",
                params![thread_id, turn_id, final_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("could not read the referenced final item")?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|item| item.get("text").and_then(Value::as_str).map(ToOwned::to_owned)),
        None => None,
    };
    let (commentary_item_id, commentary_text) = {
        let mut statement = connection
            .prepare(
                "SELECT item_id, item_json FROM thread_items WHERE thread_id = ?1 AND turn_id = ?2 AND item_type = 'agentMessage' ORDER BY rollout_ordinal DESC",
            )
            .context("could not prepare the read-only commentary history query")?;
        let rows = statement
            .query_map(params![thread_id, turn_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .context("could not read commentary history items")?;
        let mut latest = None;
        for row in rows {
            let (item_id, raw_item) = row.context("invalid commentary history row")?;
            let item: Value =
                serde_json::from_str(&raw_item).context("commentary history item was not JSON")?;
            if item.get("phase").and_then(Value::as_str) == Some("commentary")
                && let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            {
                latest = Some((item_id, text.to_owned()));
                break;
            }
        }
        latest
            .map(|(id, text)| (Some(id), Some(text)))
            .unwrap_or((None, None))
    };
    Ok(PromptObservation::Matched(ObservedTurn {
        turn_id,
        input_item_id,
        input_kind,
        status,
        final_item_id,
        final_text,
        commentary_item_id,
        commentary_text,
    }))
}

fn open_read_only(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| {
        format!(
            "could not open app history read-only ({})",
            path.file_name().unwrap_or_default().to_string_lossy()
        )
    })?;
    connection
        .busy_timeout(BUSY_TIMEOUT)
        .context("could not configure read-only history timeout")?;
    connection
        .execute_batch("PRAGMA query_only = ON;")
        .context("could not enable read-only query mode")?;
    Ok(connection)
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(()),
        )
        .optional()
        .map(|value| value.is_some())
        .context("could not inspect app database schema")
}

fn extracted_user_text(item: &Value) -> Option<String> {
    match item.get("type")?.as_str()? {
        "userMessage" => item.get("content")?.as_array().map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        }),
        "functionCallOutput"
            if item
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| matches!(name, "send_message_to_thread" | "create_thread"))
                && item.get("namespace").and_then(Value::as_str) == Some("codex_app") =>
        {
            let output = item.get("output")?.as_str()?;
            let open = output.find("<input>")? + "<input>".len();
            let close = output.rfind("</input>")?;
            (close >= open).then(|| unescape_xml_entities(&output[open..close]))
        }
        _ => None,
    }
}

fn unescape_xml_entities(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(index) = remaining.find('&') {
        result.push_str(&remaining[..index]);
        let entity = &remaining[index..];
        let decoded = [
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&apos;", "'"),
            ("&amp;", "&"),
        ]
        .into_iter()
        .find_map(|(encoded, replacement)| {
            entity.strip_prefix(encoded).map(|rest| (replacement, rest))
        });
        if let Some((replacement, rest)) = decoded {
            result.push_str(replacement);
            remaining = rest;
        } else {
            result.push('&');
            remaining = &entity[1..];
        }
    }
    result.push_str(remaining);
    result
}

#[cfg(test)]
mod tests {
    use super::{extracted_user_text, latest_turn_status, observe_prompt};
    use rusqlite::{Connection, params};
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn latest_turn_status_reads_the_newest_turn_without_writing() {
        let root = std::env::temp_dir().join(format!("discodex-history-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temporary directory");
        let database = root.join("thread_history.sqlite");
        {
            let connection = Connection::open(&database).expect("fixture database");
            connection
                .execute_batch(
                    "CREATE TABLE thread_turns (thread_id TEXT, rollout_ordinal INTEGER, status TEXT);",
                )
                .expect("fixture schema");
            connection
                .execute(
                    "INSERT INTO thread_turns (thread_id, rollout_ordinal, status) VALUES (?1, ?2, ?3)",
                    params!["caller", 1, "completed"],
                )
                .expect("older turn");
            connection
                .execute(
                    "INSERT INTO thread_turns (thread_id, rollout_ordinal, status) VALUES (?1, ?2, ?3)",
                    params!["caller", 2, "inProgress"],
                )
                .expect("newer turn");
        }

        assert_eq!(
            latest_turn_status(&database, "caller").expect("read latest status"),
            Some("inProgress".to_owned())
        );
        let read_only =
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("read-only verification connection");
        assert_eq!(
            read_only
                .query_row("SELECT COUNT(*) FROM thread_turns", [], |row| row
                    .get::<_, i64>(0))
                .expect("unchanged fixture row count"),
            2
        );
        drop(read_only);
        fs::remove_dir_all(root).expect("remove temporary directory");
    }

    #[test]
    fn observe_prompt_uses_the_final_reference_and_can_pin_the_recovered_turn() {
        let root = std::env::temp_dir().join(format!("discodex-history-turn-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temporary directory");
        let database = root.join("thread_history.sqlite");
        {
            let connection = Connection::open(&database).expect("fixture database");
            connection
                .execute_batch(
                    "CREATE TABLE thread_turns (
                         thread_id TEXT,
                         turn_id TEXT,
                         rollout_ordinal INTEGER,
                         status TEXT,
                         final_agent_item_id TEXT
                     );
                     CREATE TABLE thread_items (
                         thread_id TEXT,
                         turn_id TEXT,
                         item_id TEXT,
                         rollout_ordinal INTEGER,
                         item_type TEXT,
                         item_json TEXT
                     );",
                )
                .expect("fixture schema");
            connection
                .execute(
                    "INSERT INTO thread_turns VALUES (?1, ?2, ?3, ?4, ?5)",
                    params!["thread-a", "turn-a", 3, "completed", "final-a"],
                )
                .expect("fixture turn");
            let input = serde_json::json!({
                "type": "functionCallOutput",
                "name": "send_message_to_thread",
                "namespace": "codex_app",
                "output": "<input>requested work</input>"
            });
            connection
                .execute(
                    "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        "thread-a",
                        "turn-a",
                        "input-a",
                        2,
                        "functionCallOutput",
                        input.to_string()
                    ],
                )
                .expect("fixture input");
            let final_item = serde_json::json!({
                "type": "agentMessage",
                "phase": "final_answer",
                "text": "completed answer"
            });
            connection
                .execute(
                    "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        "thread-a",
                        "turn-a",
                        "final-a",
                        3,
                        "agentMessage",
                        final_item.to_string()
                    ],
                )
                .expect("fixture final answer");
            let commentary = serde_json::json!({
                "type": "agentMessage",
                "phase": "commentary",
                "text": "working"
            });
            connection
                .execute(
                    "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        "thread-a",
                        "turn-a",
                        "commentary-a",
                        4,
                        "agentMessage",
                        commentary.to_string()
                    ],
                )
                .expect("fixture commentary");
        }

        let observed = observe_prompt(&database, "thread-a", "requested work", 1, None, None)
            .expect("read observed turn")
            .expect("match input");
        assert_eq!(observed.turn_id, "turn-a");
        assert_eq!(observed.input_item_id, "input-a");
        assert_eq!(observed.status, "completed");
        assert_eq!(observed.final_item_id.as_deref(), Some("final-a"));
        assert_eq!(observed.final_text.as_deref(), Some("completed answer"));
        assert_eq!(observed.commentary_text.as_deref(), Some("working"));
        assert!(
            observe_prompt(
                &database,
                "thread-a",
                "requested work",
                1,
                Some("other-turn"),
                None,
            )
            .expect("read pinned turn")
            .is_none()
        );

        let read_only =
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("read-only verification connection");
        assert_eq!(
            read_only
                .query_row("SELECT COUNT(*) FROM thread_items", [], |row| row
                    .get::<_, i64>(0))
                .expect("unchanged fixture rows"),
            3
        );
        drop(read_only);
        fs::remove_dir_all(root).expect("remove temporary directory");
    }

    #[test]
    fn created_thread_output_exposes_the_initial_prompt_for_observation() {
        let input = serde_json::json!({
            "type": "functionCallOutput",
            "name": "create_thread",
            "namespace": "codex_app",
            "output": "created thread\n<input>initial project prompt</input>"
        });
        assert_eq!(
            extracted_user_text(&input).as_deref(),
            Some("initial project prompt")
        );
    }

    #[test]
    fn send_message_output_decodes_xml_escaped_file_paths_once() {
        let input = serde_json::json!({
            "type": "functionCallOutput",
            "name": "send_message_to_thread",
            "namespace": "codex_app",
            "output": "<input>Read &lt;C:\\cache\\input.png&gt; and preserve &amp;lt; literally.</input>"
        });
        assert_eq!(
            extracted_user_text(&input).as_deref(),
            Some("Read <C:\\cache\\input.png> and preserve &lt; literally.")
        );
    }
}
