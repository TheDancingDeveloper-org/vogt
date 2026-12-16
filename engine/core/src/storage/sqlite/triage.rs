//! SQL for forge triage (WI-5662): `triage_settings`, `triage_threads`,
//! `triage_runs` and `triage_actions`. The declared store's trait methods
//! delegate here. Every filter value is bound; clauses are literals.

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::core::{
    Moment, TriageActionRecord, TriageRun, TriageSettingsRecord, TriageThread, TriageThreadQuery,
};
use crate::errors::VogtError;

fn sql_err(err: rusqlite::Error) -> VogtError {
    VogtError::from_sqlite(&err)
}

fn json_err(err: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
}

const SETTINGS_COLUMNS: &str = "project_id, mode, auto_act, max_turns, sandbox_repro, triage_labels, watermark, revision, updated_by, updated_at";
const THREAD_COLUMNS: &str = "id, seq, project_id, forge, repo, number, kind, url, title, author, state, tier, category, summary, linked_work_ref, trigger_id, seen_comments, last_external_at, last_reply_at, revision, updated_at";
const RUN_COLUMNS: &str = "id, thread_id, trigger_comment_id, model, turns, tokens_in, tokens_out, cost_usd, outcome, error, started_at, finished_at";
const ACTION_COLUMNS: &str =
    "id, run_id, kind, payload_json, status, applied_by, forge_ref, created_at";

fn row_settings(row: &Row<'_>) -> rusqlite::Result<TriageSettingsRecord> {
    let labels: String = row.get("triage_labels")?;
    Ok(TriageSettingsRecord {
        project_id: row.get("project_id")?,
        mode: row.get("mode")?,
        auto_act: row.get::<_, i64>("auto_act")? != 0,
        max_turns: row.get("max_turns")?,
        sandbox_repro: row.get::<_, i64>("sandbox_repro")? != 0,
        triage_labels: serde_json::from_str(&labels).map_err(json_err)?,
        watermark: row.get("watermark")?,
        revision: row.get("revision")?,
        updated_by: row.get("updated_by")?,
        updated_at: row.get("updated_at")?,
    })
}

fn row_thread(row: &Row<'_>) -> rusqlite::Result<TriageThread> {
    Ok(TriageThread {
        id: row.get("id")?,
        seq: row.get("seq")?,
        project_id: row.get("project_id")?,
        forge: row.get("forge")?,
        repo: row.get("repo")?,
        number: row.get("number")?,
        kind: row.get("kind")?,
        url: row.get("url")?,
        title: row.get("title")?,
        author: row.get("author")?,
        state: row.get("state")?,
        tier: row.get("tier")?,
        category: row.get("category")?,
        summary: row.get("summary")?,
        linked_work_ref: row.get("linked_work_ref")?,
        trigger_id: row.get("trigger_id")?,
        seen_comments: row.get("seen_comments")?,
        last_external_at: row.get("last_external_at")?,
        last_reply_at: row.get("last_reply_at")?,
        revision: row.get("revision")?,
        updated_at: row.get("updated_at")?,
    })
}

fn row_run(row: &Row<'_>) -> rusqlite::Result<TriageRun> {
    Ok(TriageRun {
        id: row.get("id")?,
        thread_id: row.get("thread_id")?,
        trigger_comment_id: row.get("trigger_comment_id")?,
        model: row.get("model")?,
        turns: row.get("turns")?,
        tokens_in: row.get("tokens_in")?,
        tokens_out: row.get("tokens_out")?,
        cost_usd: row.get("cost_usd")?,
        outcome: row.get("outcome")?,
        error: row.get("error")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
    })
}

fn row_action(row: &Row<'_>) -> rusqlite::Result<TriageActionRecord> {
    let payload: String = row.get("payload_json")?;
    Ok(TriageActionRecord {
        id: row.get("id")?,
        run_id: row.get("run_id")?,
        kind: row.get("kind")?,
        payload: serde_json::from_str(&payload).map_err(json_err)?,
        status: row.get("status")?,
        applied_by: row.get("applied_by")?,
        forge_ref: row.get("forge_ref")?,
        created_at: row.get("created_at")?,
    })
}

fn collect<T>(
    conn: &Connection,
    sql: &str,
    values: &[&dyn rusqlite::ToSql],
    map: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, VogtError> {
    let mut statement = conn.prepare(sql).map_err(sql_err)?;
    let rows = statement.query_map(values, map).map_err(sql_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
}

pub(super) fn settings(
    conn: &Connection,
    project_id: &str,
) -> Result<Option<TriageSettingsRecord>, VogtError> {
    conn.query_row(
        &format!("SELECT {SETTINGS_COLUMNS} FROM triage_settings WHERE project_id = ?"),
        [project_id],
        row_settings,
    )
    .optional()
    .map_err(sql_err)
}

pub(super) fn all_settings(conn: &Connection) -> Result<Vec<TriageSettingsRecord>, VogtError> {
    collect(
        conn,
        &format!("SELECT {SETTINGS_COLUMNS} FROM triage_settings ORDER BY project_id"),
        &[],
        row_settings,
    )
}

pub(super) fn upsert_settings(
    conn: &Connection,
    record: &TriageSettingsRecord,
) -> Result<(), VogtError> {
    let labels = serde_json::to_string(&record.triage_labels)
        .map_err(|err| VogtError::InvalidRequest(format!("triage labels: {err}")))?;
    conn.execute(
        "INSERT INTO triage_settings (project_id, mode, auto_act, max_turns, sandbox_repro, triage_labels, watermark, revision, updated_by, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (project_id) DO UPDATE SET mode = excluded.mode, auto_act = excluded.auto_act, max_turns = excluded.max_turns, sandbox_repro = excluded.sandbox_repro, triage_labels = excluded.triage_labels, watermark = excluded.watermark, revision = excluded.revision, updated_by = excluded.updated_by, updated_at = excluded.updated_at",
        params![
            record.project_id,
            record.mode,
            record.auto_act as i64,
            record.max_turns,
            record.sandbox_repro as i64,
            labels,
            record.watermark,
            record.revision,
            record.updated_by,
            record.updated_at,
        ],
    )
    .map(|_| ())
    .map_err(sql_err)
}

pub(super) fn thread(conn: &Connection, id: &str) -> Result<Option<TriageThread>, VogtError> {
    conn.query_row(
        &format!("SELECT {THREAD_COLUMNS} FROM triage_threads WHERE id = ?"),
        [id],
        row_thread,
    )
    .optional()
    .map_err(sql_err)
}

pub(super) fn thread_by_key(
    conn: &Connection,
    project_id: &str,
    forge: &str,
    repo: &str,
    number: i64,
) -> Result<Option<TriageThread>, VogtError> {
    conn.query_row(
        &format!(
            "SELECT {THREAD_COLUMNS} FROM triage_threads WHERE project_id = ? AND forge = ? AND repo = ? AND number = ?"
        ),
        params![project_id, forge, repo, number],
        row_thread,
    )
    .optional()
    .map_err(sql_err)
}

pub(super) fn list_threads(
    conn: &Connection,
    query: &TriageThreadQuery,
) -> Result<Vec<TriageThread>, VogtError> {
    let mut sql = format!("SELECT {THREAD_COLUMNS} FROM triage_threads WHERE 1 = 1");
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(project) = &query.project_id {
        sql.push_str(" AND project_id = ?");
        values.push(Box::new(project.clone()));
    }
    if let Some(states) = &query.states {
        if states.is_empty() {
            return Ok(Vec::new());
        }
        sql.push_str(" AND state IN (");
        sql.push_str(&vec!["?"; states.len()].join(", "));
        sql.push(')');
        for state in states {
            values.push(Box::new(state.clone()));
        }
    }
    if let Some(text) = query
        .query
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        sql.push_str(" AND (title LIKE ? ESCAPE '\\' OR repo LIKE ? ESCAPE '\\' OR author LIKE ? ESCAPE '\\')");
        let escaped = text
            .trim()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        for _ in 0..3 {
            values.push(Box::new(pattern.clone()));
        }
    }
    if let Some(work) = &query.linked_work_ref {
        sql.push_str(" AND linked_work_ref = ?");
        values.push(Box::new(work.clone()));
    }
    if let Some(since) = query.updated_since {
        sql.push_str(" AND updated_at >= ?");
        values.push(Box::new(since));
    }
    sql.push_str(" ORDER BY last_external_at DESC, seq DESC LIMIT ? OFFSET ?");
    values.push(Box::new(query.limit));
    values.push(Box::new(query.offset));
    let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
    collect(conn, &sql, &refs, row_thread)
}

pub(super) fn count_threads(
    conn: &Connection,
    states: &[&str],
    updated_since: Option<Moment>,
) -> Result<i64, VogtError> {
    if states.is_empty() {
        return Ok(0);
    }
    let mut sql = format!(
        "SELECT COUNT(*) FROM triage_threads WHERE state IN ({})",
        vec!["?"; states.len()].join(", ")
    );
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = states
        .iter()
        .map(|state| Box::new(state.to_string()) as Box<dyn rusqlite::ToSql>)
        .collect();
    if let Some(since) = updated_since {
        sql.push_str(" AND updated_at >= ?");
        values.push(Box::new(since));
    }
    let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
    conn.query_row(&sql, refs.as_slice(), |row| row.get(0))
        .map_err(sql_err)
}

/// Insert a thread, giving it the next `seq` and the id `TT-<seq>`.
pub(super) fn insert_thread(conn: &Connection, thread: &TriageThread) -> Result<String, VogtError> {
    let seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM triage_threads",
            [],
            |row| row.get(0),
        )
        .map_err(sql_err)?;
    let id = format!("TT-{seq}");
    conn.execute(
        &format!(
            "INSERT INTO triage_threads ({THREAD_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ),
        params![
            id,
            seq,
            thread.project_id,
            thread.forge,
            thread.repo,
            thread.number,
            thread.kind,
            thread.url,
            thread.title,
            thread.author,
            thread.state,
            thread.tier,
            thread.category,
            thread.summary,
            thread.linked_work_ref,
            thread.trigger_id,
            thread.seen_comments,
            thread.last_external_at,
            thread.last_reply_at,
            thread.revision,
            thread.updated_at,
        ],
    )
    .map_err(sql_err)?;
    Ok(id)
}

pub(super) fn update_thread(conn: &Connection, thread: &TriageThread) -> Result<(), VogtError> {
    let changed = conn
        .execute(
            "UPDATE triage_threads SET title = ?, author = ?, url = ?, state = ?, tier = ?, category = ?, summary = ?, linked_work_ref = ?, trigger_id = ?, seen_comments = ?, last_external_at = ?, last_reply_at = ?, revision = ?, updated_at = ? WHERE id = ?",
            params![
                thread.title,
                thread.author,
                thread.url,
                thread.state,
                thread.tier,
                thread.category,
                thread.summary,
                thread.linked_work_ref,
                thread.trigger_id,
                thread.seen_comments,
                thread.last_external_at,
                thread.last_reply_at,
                thread.revision,
                thread.updated_at,
                thread.id,
            ],
        )
        .map_err(sql_err)?;
    if changed == 0 {
        return Err(VogtError::NotFound(format!(
            "no triage thread {}",
            thread.id
        )));
    }
    Ok(())
}

pub(super) fn runs(
    conn: &Connection,
    thread_id: &str,
    limit: i64,
) -> Result<Vec<TriageRun>, VogtError> {
    collect(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS} FROM triage_runs WHERE thread_id = ? ORDER BY started_at DESC, id DESC LIMIT ?"
        ),
        &[&thread_id, &limit],
        row_run,
    )
}

pub(super) fn run_by_trigger(
    conn: &Connection,
    thread_id: &str,
    trigger: &str,
) -> Result<Option<TriageRun>, VogtError> {
    conn.query_row(
        &format!(
            "SELECT {RUN_COLUMNS} FROM triage_runs WHERE thread_id = ? AND trigger_comment_id = ?"
        ),
        params![thread_id, trigger],
        row_run,
    )
    .optional()
    .map_err(sql_err)
}

pub(super) fn upsert_run(conn: &Connection, run: &TriageRun) -> Result<(), VogtError> {
    conn.execute(
        &format!(
            "INSERT INTO triage_runs ({RUN_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET turns = excluded.turns, tokens_in = excluded.tokens_in, tokens_out = excluded.tokens_out, cost_usd = excluded.cost_usd, outcome = excluded.outcome, error = excluded.error, finished_at = excluded.finished_at"
        ),
        params![
            run.id,
            run.thread_id,
            run.trigger_comment_id,
            run.model,
            run.turns,
            run.tokens_in,
            run.tokens_out,
            run.cost_usd,
            run.outcome,
            run.error,
            run.started_at,
            run.finished_at,
        ],
    )
    .map(|_| ())
    .map_err(sql_err)
}

pub(super) fn actions(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<TriageActionRecord>, VogtError> {
    collect(
        conn,
        &format!(
            "SELECT {ACTION_COLUMNS} FROM triage_actions WHERE run_id = ? ORDER BY created_at, id"
        ),
        &[&run_id],
        row_action,
    )
}

/// Comments posted (applied) for a project's threads at or after `since`.
pub(super) fn count_applied_comments(
    conn: &Connection,
    project_id: &str,
    since: Moment,
) -> Result<i64, VogtError> {
    conn.query_row(
        "SELECT COUNT(*) FROM triage_actions a JOIN triage_runs r ON r.id = a.run_id JOIN triage_threads t ON t.id = r.thread_id WHERE t.project_id = ? AND a.kind = 'comment' AND a.status = 'applied' AND a.created_at >= ?",
        params![project_id, since],
        |row| row.get(0),
    )
    .map_err(sql_err)
}

pub(super) fn upsert_action(
    conn: &Connection,
    action: &TriageActionRecord,
) -> Result<(), VogtError> {
    let payload = serde_json::to_string(&action.payload)
        .map_err(|err| VogtError::InvalidRequest(format!("triage action payload: {err}")))?;
    conn.execute(
        &format!(
            "INSERT INTO triage_actions ({ACTION_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET payload_json = excluded.payload_json, status = excluded.status, applied_by = excluded.applied_by, forge_ref = excluded.forge_ref"
        ),
        params![
            action.id,
            action.run_id,
            action.kind,
            payload,
            action.status,
            action.applied_by,
            action.forge_ref,
            action.created_at,
        ],
    )
    .map(|_| ())
    .map_err(sql_err)
}
