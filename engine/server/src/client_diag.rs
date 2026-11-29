//! Client diagnostics ingest — the PWA's own account of what it did, placed on
//! the engine's log stream.
//!
//! The engine can see that a phone asked for `POST /api/assistant/tts` and got
//! a 200; it cannot see what the WebView then did with the bytes — whether
//! `audio.play()` resolved or rejected (and with what), whether the element
//! fired `ended` at once, what the Blob's type was, or what the hands-free
//! state machine was doing. Debugging that from the server side was guesswork.
//! This route closes the loop: the client posts small batches of structured
//! events and each one is emitted here through `tracing`, under the
//! `client_diag` target with `client_diag` as the message, so it lands in the
//! same stdout an operator already reads (`docker logs`, Komodo) and is
//! trivially greppable. Nothing is stored; there is no query API.
//!
//! Bounded on purpose: a batch is at most `MAX_EVENTS` events, an event name is
//! a short identifier, and an event's fields serialise to at most
//! `MAX_FIELDS_BYTES`. Any valid token may post — a diagnostic is not a
//! capability — and the ordinary mutating-request rate limit applies. The client
//! sends lengths and names, never transcript text.

use std::{path::PathBuf, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    app::AppState,
    error::{ApiError, Result},
};

/// Most events accepted in one batch.
pub const MAX_EVENTS: usize = 64;
/// Longest event name.
pub const MAX_EVENT_NAME: usize = 64;
/// Largest serialised `fields` object per event.
pub const MAX_FIELDS_BYTES: usize = 2048;

#[derive(Debug, Deserialize)]
pub struct ClientEvent {
    /// Client clock, ms since the epoch — kept so ordering survives batching.
    pub t: u64,
    /// Dotted identifier, e.g. `tts.play.rejected`.
    pub event: String,
    #[serde(default)]
    pub fields: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
pub struct ClientLogBatch {
    pub events: Vec<ClientEvent>,
}

fn valid_event_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_EVENT_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `POST /api/client-log` — validate the batch, emit each event, answer 204.
pub async fn ingest(Json(batch): Json<ClientLogBatch>) -> Result<StatusCode> {
    if batch.events.is_empty() {
        return Err(ApiError::BadRequest("no events".into()));
    }
    if batch.events.len() > MAX_EVENTS {
        return Err(ApiError::BadRequest(format!(
            "too many events in one batch (max {MAX_EVENTS})"
        )));
    }
    for event in &batch.events {
        if !valid_event_name(&event.event) {
            return Err(ApiError::BadRequest(
                "event name must be a short dotted identifier".into(),
            ));
        }
        let fields = serde_json::to_string(&event.fields).unwrap_or_default();
        if fields.len() > MAX_FIELDS_BYTES {
            return Err(ApiError::BadRequest(format!(
                "event fields too large (max {MAX_FIELDS_BYTES} bytes)"
            )));
        }
        tracing::info!(
            target: "client_diag",
            event = %event.event,
            t = event.t,
            fields = %fields,
            "client_diag"
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

// --- stored terminal traces (WI-4950) ---------------------------------------
//
// `POST /api/client-diag` keeps the PWA's "Send diagnostics" upload — sizes and
// timings only, never terminal text — under `state_dir/client-diag/<session>/`.
// The shape is typed, so a stray text field is dropped on parse, and every
// bound below is checked before anything touches disk.

/// Largest request body for an upload.
pub const MAX_TRACE_BODY_BYTES: usize = 512 * 1024;
/// Most events in one trace (the client's own ring cap).
pub const MAX_TRACE_EVENTS: usize = 4000;
/// Most traces kept per session; the oldest is dropped.
pub const MAX_TRACES_PER_SESSION: usize = 10;
/// Most sessions with stored traces; the least recently written is dropped.
pub const MAX_TRACE_SESSIONS: usize = 64;
const MAX_NOTE_CHARS: usize = 500;
const MAX_KIND: usize = 16;
const MAX_LABEL: usize = 24;
const MAX_FACTS_BYTES: usize = 4096;

#[derive(Debug, Deserialize, Serialize)]
pub struct TraceEvent {
    /// Client epoch ms.
    pub t: u64,
    /// Event kind: `ws`, `wq`, `wd`, `key`, `echo`, `long`, `resize`, `wake`,
    /// `snap-start`, `snap-done`, `srv`.
    pub k: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<f64>,
    /// Short label (a wake reason), never terminal text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TraceUpload {
    pub session: String,
    #[serde(default)]
    pub note: String,
    pub started: u64,
    pub sent: u64,
    pub events: Vec<TraceEvent>,
    #[serde(default)]
    pub facts: Map<String, Value>,
}

fn kind_ok(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_KIND
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn validate_trace(up: &TraceUpload) -> Result<Uuid> {
    let id = Uuid::parse_str(&up.session)
        .map_err(|_| ApiError::BadRequest("session must be a session id".into()))?;
    if up.events.is_empty() {
        return Err(ApiError::BadRequest("no events".into()));
    }
    if up.events.len() > MAX_TRACE_EVENTS {
        return Err(ApiError::BadRequest(format!(
            "too many events (max {MAX_TRACE_EVENTS})"
        )));
    }
    if up.note.chars().count() > MAX_NOTE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "note too long (max {MAX_NOTE_CHARS} characters)"
        )));
    }
    for ev in &up.events {
        if !kind_ok(&ev.k)
            || ev
                .s
                .as_deref()
                .is_some_and(|s| s.chars().count() > MAX_LABEL)
        {
            return Err(ApiError::BadRequest("invalid event".into()));
        }
    }
    let facts = serde_json::to_string(&up.facts).unwrap_or_default();
    if facts.len() > MAX_FACTS_BYTES {
        return Err(ApiError::BadRequest("facts too large".into()));
    }
    Ok(id)
}

fn trace_root(state: &AppState) -> PathBuf {
    state.config.state_dir.join("client-diag")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Drop the oldest entries of `dir` (by file name, which sorts by time) until
/// `keep` remain.
async fn prune_oldest(dir: &std::path::Path, keep: usize) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let mut names = Vec::new();
    while let Ok(Some(e)) = rd.next_entry().await {
        names.push(e.file_name());
    }
    names.sort();
    let excess = names.len().saturating_sub(keep);
    for name in names.into_iter().take(excess) {
        let p = dir.join(&name);
        if tokio::fs::remove_dir_all(&p).await.is_err() {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
}

/// `POST /api/client-diag` — validate, store under the session, answer 204.
pub async fn submit(
    State(state): State<Arc<AppState>>,
    Json(up): Json<TraceUpload>,
) -> Result<StatusCode> {
    let id = validate_trace(&up)?;
    let root = trace_root(&state);
    let dir = root.join(id.to_string());
    tokio::fs::create_dir_all(&dir).await?;
    let stored_at = now_ms();
    let body = serde_json::to_vec(&json!({ "stored_at": stored_at, "trace": up }))
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    tokio::fs::write(dir.join(format!("{stored_at:016}.json")), body).await?;
    prune_oldest(&dir, MAX_TRACES_PER_SESSION).await;
    // Session directories carry no name order by time, so bound them by
    // modification time: drop the stalest beyond the cap.
    if let Ok(mut rd) = tokio::fs::read_dir(&root).await {
        let mut dirs = Vec::new();
        while let Ok(Some(e)) = rd.next_entry().await {
            let modified = e.metadata().await.ok().and_then(|m| m.modified().ok());
            dirs.push((modified, e.path()));
        }
        if dirs.len() > MAX_TRACE_SESSIONS {
            dirs.sort_by_key(|(m, _)| *m);
            let excess = dirs.len() - MAX_TRACE_SESSIONS;
            for (_, p) in dirs.into_iter().take(excess) {
                let _ = tokio::fs::remove_dir_all(p).await;
            }
        }
    }
    tracing::info!(
        target: "client_diag",
        session = %id,
        events = up.events.len(),
        note_chars = up.note.chars().count(),
        "client_diag.trace stored"
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct TraceQuery {
    /// How many of the newest traces to return (default 1, at most 10).
    pub limit: Option<usize>,
}

/// `GET /api/sessions/{id}/client-diag` — the newest stored traces, newest first.
pub async fn list(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(q): Query<TraceQuery>,
) -> Result<Json<Value>> {
    let dir = trace_root(&state).join(id.to_string());
    let limit = q.limit.unwrap_or(1).clamp(1, MAX_TRACES_PER_SESSION);
    let mut names = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            names.push(e.file_name());
        }
    }
    names.sort();
    names.reverse();
    let mut traces = Vec::new();
    for name in names.into_iter().take(limit) {
        if let Ok(bytes) = tokio::fs::read(dir.join(name)).await {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                traces.push(v);
            }
        }
    }
    Ok(Json(json!({ "session": id, "traces": traces })))
}

#[cfg(test)]
mod tests {
    use super::{valid_event_name, validate_trace, TraceEvent, TraceUpload};

    fn upload(n: usize) -> TraceUpload {
        TraceUpload {
            session: "00000000-0000-0000-0000-000000000001".into(),
            note: "slow".into(),
            started: 1,
            sent: 2,
            events: (0..n)
                .map(|i| TraceEvent {
                    t: i as u64,
                    k: "ws".into(),
                    v: Some(10.0),
                    w: None,
                    s: None,
                })
                .collect(),
            facts: Default::default(),
        }
    }

    #[test]
    fn trace_validation_bounds() {
        assert!(validate_trace(&upload(3)).is_ok());
        assert!(validate_trace(&upload(0)).is_err());
        assert!(validate_trace(&upload(super::MAX_TRACE_EVENTS + 1)).is_err());
        let mut bad = upload(1);
        bad.session = "../etc".into();
        assert!(validate_trace(&bad).is_err());
        let mut bad = upload(1);
        bad.events[0].k = "has space".into();
        assert!(validate_trace(&bad).is_err());
        let mut bad = upload(1);
        bad.note = "x".repeat(501);
        assert!(validate_trace(&bad).is_err());
    }

    #[test]
    fn event_names_are_short_dotted_identifiers() {
        assert!(valid_event_name("tts.play.rejected"));
        assert!(valid_event_name("voice_state-2"));
        assert!(!valid_event_name(""));
        assert!(!valid_event_name("has space"));
        assert!(!valid_event_name(&"x".repeat(65)));
    }
}
