//! SQL for the session reply channel (WI-5314): `session_inputs` and
//! `session_messages`. The declared store's trait methods delegate here.

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::core::{Moment, SessionInputRecord, SessionMessage, SessionMessageQuery};
use crate::errors::VogtError;

fn sql_err(err: rusqlite::Error) -> VogtError {
    VogtError::from_sqlite(&err)
}

const INPUT_COLUMNS: &str =
    "id, engine_session_id, session_id, sender_actor_id, sender_session_id, created_at";
const MESSAGE_COLUMNS: &str = "id, seq, engine_session_id, session_id, author_actor_id, in_reply_to, addressee_actor_id, body, data, created_at, expires_at";

fn row_input(row: &Row<'_>) -> rusqlite::Result<SessionInputRecord> {
    Ok(SessionInputRecord {
        id: row.get("id")?,
        engine_session_id: row.get("engine_session_id")?,
        session_id: row.get("session_id")?,
        sender_actor_id: row.get("sender_actor_id")?,
        sender_session_id: row.get("sender_session_id")?,
        created_at: row.get("created_at")?,
    })
}

fn row_message(row: &Row<'_>) -> rusqlite::Result<SessionMessage> {
    let data: String = row.get("data")?;
    let data = serde_json::from_str(&data).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(SessionMessage {
        id: row.get("id")?,
        seq: row.get("seq")?,
        engine_session_id: row.get("engine_session_id")?,
        session_id: row.get("session_id")?,
        author_actor_id: row.get("author_actor_id")?,
        in_reply_to: row.get("in_reply_to")?,
        addressee_actor_id: row.get("addressee_actor_id")?,
        body: row.get("body")?,
        data,
        created_at: row.get("created_at")?,
        expires_at: row.get("expires_at")?,
    })
}

pub(super) fn input_by_id(
    conn: &Connection,
    id: &str,
) -> Result<Option<SessionInputRecord>, VogtError> {
    conn.query_row(
        &format!("SELECT {INPUT_COLUMNS} FROM session_inputs WHERE id = ?"),
        [id],
        row_input,
    )
    .optional()
    .map_err(sql_err)
}

/// The session's inputs at or after `since`, newest first.
pub(super) fn recent_inputs(
    conn: &Connection,
    engine_session_id: &str,
    since: Moment,
    limit: i64,
) -> Result<Vec<SessionInputRecord>, VogtError> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {INPUT_COLUMNS} FROM session_inputs WHERE engine_session_id = ? AND created_at >= ? ORDER BY created_at DESC, id DESC LIMIT ?"
        ))
        .map_err(sql_err)?;
    let rows = statement
        .query_map(params![engine_session_id, since, limit], row_input)
        .map_err(sql_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
}

/// Messages in cursor order. Every filter value is bound; the clauses are
/// literals.
pub(super) fn list_messages(
    conn: &Connection,
    query: &SessionMessageQuery,
) -> Result<Vec<SessionMessage>, VogtError> {
    let mut sql =
        format!("SELECT {MESSAGE_COLUMNS} FROM session_messages WHERE seq > ? AND expires_at > ?");
    let mut values: Vec<Box<dyn rusqlite::ToSql>> =
        vec![Box::new(query.after_seq), Box::new(query.now)];
    if let Some(addressee) = &query.addressee_actor_id {
        sql.push_str(" AND addressee_actor_id = ?");
        values.push(Box::new(addressee.clone()));
    }
    if let Some(engine) = &query.engine_session_id {
        sql.push_str(" AND engine_session_id = ?");
        values.push(Box::new(engine.clone()));
    }
    if let Some(id) = &query.id {
        sql.push_str(" AND id = ?");
        values.push(Box::new(id.clone()));
    }
    sql.push_str(" ORDER BY seq ASC LIMIT ?");
    values.push(Box::new(query.limit));
    let mut statement = conn.prepare(&sql).map_err(sql_err)?;
    let rows = statement
        .query_map(
            rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
            row_message,
        )
        .map_err(sql_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
}

/// How many replies the session posted at or after `since`.
pub(super) fn count_messages_since(
    conn: &Connection,
    engine_session_id: &str,
    since: Moment,
) -> Result<i64, VogtError> {
    conn.query_row(
        "SELECT COUNT(*) FROM session_messages WHERE engine_session_id = ? AND created_at >= ?",
        params![engine_session_id, since],
        |row| row.get(0),
    )
    .map_err(sql_err)
}

/// The oldest reply the session posted at or after `since`, for a retry hint.
pub(super) fn oldest_message_since(
    conn: &Connection,
    engine_session_id: &str,
    since: Moment,
) -> Result<Option<Moment>, VogtError> {
    conn.query_row(
        "SELECT MIN(created_at) FROM session_messages WHERE engine_session_id = ? AND created_at >= ?",
        params![engine_session_id, since],
        |row| row.get::<_, Option<Moment>>(0),
    )
    .map_err(sql_err)
}

pub(super) fn insert_input(conn: &Connection, input: &SessionInputRecord) -> Result<(), VogtError> {
    conn.execute(
        "INSERT INTO session_inputs (id, engine_session_id, session_id, sender_actor_id, sender_session_id, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![
            input.id,
            input.engine_session_id,
            input.session_id,
            input.sender_actor_id,
            input.sender_session_id,
            input.created_at,
        ],
    )
    .map(|_| ())
    .map_err(sql_err)
}

/// Insert a message and return the `seq` it was given: one above the highest
/// ever used. The write transaction is IMMEDIATE, so no other writer can take
/// the same number. A pruned top row could free its number; the max is also
/// kept in `meta` so a cursor never goes backwards.
pub(super) fn insert_message(
    conn: &Connection,
    message: &SessionMessage,
) -> Result<i64, VogtError> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'session_message_seq'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    let floor = stored
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let top: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM session_messages",
            [],
            |row| row.get(0),
        )
        .map_err(sql_err)?;
    let seq = floor.max(top) + 1;
    let data = serde_json::to_string(&message.data)
        .map_err(|err| VogtError::InvalidRequest(format!("message data: {err}")))?;
    conn.execute(
        "INSERT INTO session_messages (id, seq, engine_session_id, session_id, author_actor_id, in_reply_to, addressee_actor_id, body, data, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            message.id,
            seq,
            message.engine_session_id,
            message.session_id,
            message.author_actor_id,
            message.in_reply_to,
            message.addressee_actor_id,
            message.body,
            data,
            message.created_at,
            message.expires_at,
        ],
    )
    .map_err(sql_err)?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('session_message_seq', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [seq.to_string()],
    )
    .map_err(sql_err)?;
    Ok(seq)
}

/// Delete expired messages, then inputs older than `inputs_before` that no
/// message still names, `batch` rows at a time. Returns the rows removed.
pub(super) fn prune(
    conn: &Connection,
    now: Moment,
    inputs_before: Moment,
    batch: i64,
) -> Result<(i64, i64), VogtError> {
    let mut messages = 0;
    loop {
        let removed = conn
            .execute(
                "DELETE FROM session_messages WHERE id IN (SELECT id FROM session_messages WHERE expires_at <= ? LIMIT ?)",
                params![now, batch],
            )
            .map_err(sql_err)? as i64;
        messages += removed;
        if removed < batch {
            break;
        }
    }
    let mut inputs = 0;
    loop {
        let removed = conn
            .execute(
                "DELETE FROM session_inputs WHERE id IN (SELECT i.id FROM session_inputs i WHERE i.created_at < ? AND NOT EXISTS (SELECT 1 FROM session_messages m WHERE m.in_reply_to = i.id) LIMIT ?)",
                params![inputs_before, batch],
            )
            .map_err(sql_err)? as i64;
        inputs += removed;
        if removed < batch {
            break;
        }
    }
    Ok((messages, inputs))
}
