use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{CloseCode, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    response::IntoResponse,
};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use serde::Deserialize;
use tokio::sync::{
    broadcast::error::{RecvError, TryRecvError},
    mpsc,
};
use uuid::Uuid;
use vogt_engine_contract::{ClientControl, ServerControl};

use crate::{app::AppState, auth, pty::OutputChunk, pty::Session};

#[derive(Debug, Deserialize)]
pub struct AttachQuery {
    /// Legacy: token in query string. Deprecated — left in only so an existing
    /// client that hasn't been redeployed still works. Real auth is via the
    /// first text frame `{"type":"auth","token":"..."}`. Tokens passed here
    /// land in proxy/access logs and shouldn't be relied on for new clients.
    pub token: Option<String>,
}

/// Chunk size for streaming the scrollback snapshot back to the client.
/// xterm.js handles big binary frames fine, but keeping each under 64 KiB
/// avoids spikes in browser memory while the buffer parses.
const SNAPSHOT_CHUNK: usize = 64 * 1024;

/// Maximum input accepted in one frame. This prevents an accidental clipboard
/// dump from becoming a multi-megabyte editable command line inside the PTY.
const MAX_INPUT_BYTES: usize = 64 * 1024;

/// Upper bound on the bytes coalesced into a single outbound frame. Bursty
/// output (agent token streams, TUI redraws, a build) arrives as many small
/// broadcast chunks; batching the ones already queued into one WebSocket frame
/// means a chatty session wakes the client's single message-draining thread far
/// fewer times, which is what starves the other panes' sockets under load
/// Bounded so one burst cannot build an unbounded frame.
const OUTBOUND_COALESCE_CAP: usize = 256 * 1024;

/// How many in-band lag resyncs to attempt, with no normal live send in
/// between, before giving up and asking the client for a clean reattach. A
/// client that keeps falling behind every resync would otherwise drive
/// unbounded resnapshotting; the counter resets whenever live output flows
/// again.
const MAX_CONSECUTIVE_RESYNCS: u32 = 5;

/// How long a freshly-upgraded socket has to send `{"type":"auth",...}` before
/// we drop it. Keeps unauth clients from hanging on to a socket indefinitely.
const AUTH_DEADLINE: Duration = Duration::from_secs(5);

/// Pongs a socket may miss before the keepalive closes it `4000 idle`
/// (WI-2704). Any inbound frame counts as an answer, so a client that is
/// typing or probing is never closed for not echoing a Ping.
const KEEPALIVE_MISSED_PONGS: u32 = 2;

/// Close code for a socket the keepalive gave up on.
const CLOSE_IDLE: CloseCode = 4000;

/// Close code for an attach the engine could not authenticate because the
/// core was unreachable: retry, unlike `4401`.
const CLOSE_CORE_UNAVAILABLE: CloseCode = 4503;

/// How long an idle close waits for the outbound task to write the close
/// frame before the socket is dropped anyway. A half-open peer can leave the
/// write blocked on a full send buffer.
const IDLE_CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Milliseconds since `base`, for the shared last-heard-from stamp.
fn millis_since(base: Instant) -> u64 {
    base.elapsed().as_millis() as u64
}

/// Whether a socket last heard from `since_heard` ago has missed enough
/// Pongs to close.
fn keepalive_expired(since_heard: Duration, interval: Duration) -> bool {
    since_heard >= interval * KEEPALIVE_MISSED_PONGS
}

/// De-duplicate a live broadcast chunk against the already-replayed snapshot.
///
/// `chunk_pos` is the absolute byte offset where the chunk begins and
/// `snap_pos` is the exclusive end of the snapshot (`total_written` at the
/// moment the snapshot was taken). Returns:
/// - `None` if the whole chunk is `< snap_pos` (fully in the snapshot: drop it),
/// - `Some(0)` if the chunk begins at or after `snap_pos` (all new: send it all),
/// - `Some(skip)` for a chunk straddling `snap_pos` (send `data[skip..]`).
///
/// The boundary is exclusive on both sides — a chunk ending exactly at
/// `snap_pos` is fully covered, and a chunk beginning exactly at `snap_pos` is
/// fully new — so replay and live stream meet with no gap and no duplicate.
fn live_skip(chunk_pos: u64, chunk_len: usize, snap_pos: u64) -> Option<usize> {
    let chunk_end = chunk_pos + chunk_len as u64;
    if chunk_end <= snap_pos {
        return None;
    }
    if chunk_pos >= snap_pos {
        Some(0)
    } else {
        Some((snap_pos - chunk_pos) as usize)
    }
}

/// Coalesce a run of consecutive broadcast chunks into the bytes to forward.
///
/// `snap_pos` is the current dedup boundary: any part of a chunk at or before
/// it was already delivered (in the initial snapshot or a resync) and is
/// dropped via [`live_skip`]. Returns the concatenated not-yet-seen bytes and
/// the absolute position after the last chunk that contributed output — the
/// caller's new "sent up to here" cursor. When nothing new is forwarded the
/// returned position is `snap_pos`, so the caller can keep its existing cursor.
fn coalesce(snap_pos: u64, chunks: &[OutputChunk]) -> (Vec<u8>, u64) {
    let mut out = Vec::new();
    let mut end = snap_pos;
    for chunk in chunks {
        if let Some(skip) = live_skip(chunk.pos, chunk.data.len(), snap_pos) {
            out.extend_from_slice(&chunk.data[skip..]);
            end = chunk.pos + chunk.data.len() as u64;
        }
    }
    (out, end)
}

/// Send whatever broadcast chunks are already queued for this socket, without
/// blocking, advancing `sent_pos` past them. Used before answering a liveness
/// probe so the pong's position reflects output the client has actually been
/// sent. Returns `Ok(true)` when the drain hit `Lagged`: the broadcast receiver
/// reports a lag once and then silently resumes at the oldest retained chunk,
/// so the caller must resync now — leaving it to the main `rx.recv()` would
/// splice the next chunk on after a gap. A `Closed` is left for the main loop,
/// which sees it again.
async fn flush_available<S>(
    sink: &mut S,
    rx: &mut tokio::sync::broadcast::Receiver<OutputChunk>,
    snap_pos: u64,
    sent_pos: &mut u64,
) -> Result<bool, ()>
where
    S: SinkExt<Message> + Unpin,
{
    let mut drained: Vec<OutputChunk> = Vec::new();
    let mut queued = 0usize;
    let mut lagged = false;
    while queued < OUTBOUND_COALESCE_CAP {
        match rx.try_recv() {
            Ok(next) => {
                queued += next.data.len();
                drained.push(next);
            }
            Err(TryRecvError::Lagged(_)) => {
                lagged = true;
                break;
            }
            Err(_) => break,
        }
    }
    let (frame, end) = coalesce(snap_pos, &drained);
    if !frame.is_empty() {
        sink.send(Message::Binary(frame.into()))
            .await
            .map_err(|_| ())?;
    }
    if end > *sent_pos {
        *sent_pos = end;
    }
    Ok(lagged)
}

/// Re-synchronise a lagging client in-band, on the same socket, instead of
/// dropping it and forcing a reconnect + replay (a cascade under load).
///
/// Snapshots from `from_pos` (the client's last delivered position) and streams
/// it as the same `SnapshotStart` → payload → `SnapshotDone` sequence a fresh
/// attach uses. When the cursor is still inside the scrollback window the server
/// sends a `reset: false` delta (the client appends it); when it has aged out it
/// sends a `reset: true` full snapshot (the client clears and reloads). Either
/// way the socket stays open. Returns the new absolute position the client is
/// synchronised to, or `Err(())` if the socket died mid-send.
async fn send_resync<S>(sink: &mut S, session: &Session, from_pos: u64) -> Result<u64, ()>
where
    S: SinkExt<Message> + Unpin,
{
    // A resync always carries the client's cursor, so this is the warm/delta
    // path; the cold-attach tail cap never applies here.
    let (cols, rows) = *session.watch_size().borrow();
    let (payload, pos, reset) = session.snapshot_for_attach(Some(from_pos), None);
    let meta = ServerControl::SnapshotStart {
        session_id: Some(session.id),
        scrollback_bytes: payload.len() as u64,
        scrollback_pos: pos,
        reset,
        cols: Some(cols),
        rows: Some(rows),
    };
    sink.send(Message::Text(serde_json::to_string(&meta).unwrap().into()))
        .await
        .map_err(|_| ())?;
    // Zero-copy frames: `payload` is `Bytes`, so `slice` shares the buffer
    // rather than allocating and copying each 64 KiB frame.
    let mut offset = 0;
    while offset < payload.len() {
        let end = (offset + SNAPSHOT_CHUNK).min(payload.len());
        sink.send(Message::Binary(payload.slice(offset..end)))
            .await
            .map_err(|_| ())?;
        offset = end;
    }
    sink.send(Message::Text(
        serde_json::to_string(&ServerControl::SnapshotDone)
            .unwrap()
            .into(),
    ))
    .await
    .map_err(|_| ())?;
    Ok(pos)
}

/// Outcome of an in-band lag recovery attempt.
enum Recovery {
    /// Client re-synchronised to this absolute position on the same socket.
    Resynced(u64),
    /// Too many resyncs without progress — fall back to a clean reattach.
    GiveUp,
}

/// Attempt an in-band resync, tripping the circuit breaker after too many in a
/// row. Increments `resyncs`; the caller resets it whenever live output flows.
async fn recover_from_lag<S>(
    sink: &mut S,
    session: &Session,
    from_pos: u64,
    resyncs: &mut u32,
) -> Recovery
where
    S: SinkExt<Message> + Unpin,
{
    *resyncs += 1;
    if *resyncs > MAX_CONSECUTIVE_RESYNCS {
        let lag = ServerControl::Lag {
            note: "client too slow; reattach".into(),
        };
        let _ = sink
            .send(Message::Text(serde_json::to_string(&lag).unwrap().into()))
            .await;
        return Recovery::GiveUp;
    }
    match send_resync(sink, session, from_pos).await {
        Ok(pos) => Recovery::Resynced(pos),
        Err(()) => Recovery::GiveUp,
    }
}

pub async fn attach(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(q): Query<AttachQuery>,
) -> impl IntoResponse {
    // Do not check auth before upgrading — the bearer is supplied by the
    // first client text frame so it doesn't end up in access/proxy logs.
    // The legacy ?token= path still works for older clients.
    let legacy = q.token.clone();
    ws.on_upgrade(move |socket| handle_socket(socket, state, id, legacy))
}

async fn close_with(socket: &mut WebSocket, code: CloseCode, reason: &'static str) {
    let _ = socket.send(close_frame(code, reason)).await;
}

fn close_frame(code: CloseCode, reason: &'static str) -> Message {
    record_close(&code.to_string());
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

fn record_close(code: &str) {
    crate::metrics::metrics().ws_close.inc(&[("code", code)]);
}

/// Why an attach bearer was not accepted, as the socket should be told.
enum TokenVerdict {
    Ok(auth::AuthorizedIdentity),
    /// Nobody recognises it: a guess, counted and slowed.
    Refused,
    /// The core could not be asked. Not the client's fault, so not counted
    /// as an auth failure; closed `4503` so the client retries.
    Unavailable,
}

async fn token_ok(state: &AppState, candidate: &str) -> TokenVerdict {
    match auth::ws_session_identity(state, candidate).await {
        Ok(identity) => TokenVerdict::Ok(identity),
        Err(auth::AuthRefusal::Unauthorized(_)) => TokenVerdict::Refused,
        Err(auth::AuthRefusal::Unavailable(detail)) => {
            tracing::warn!(
                target: "vogt::audit",
                method = "WS",
                path = "/api/sessions/{id}/attach",
                detail = %detail,
                "could not authenticate attach: vogt-core unavailable"
            );
            TokenVerdict::Unavailable
        }
    }
}

/// What a successful attach handshake tells the snapshot: where to resume from
/// (a warm reattach), and the cold-attach tail cap.
struct AttachAuth {
    /// Absolute position the client has already rendered, if any. Present ->
    /// warm reattach (delta or full-reset resume); absent -> cold attach.
    resume_from: Option<u64>,
    /// Cold-attach only: bound the full snapshot to at most this many trailing
    /// bytes. Ignored when `resume_from` is present.
    snapshot_tail_bytes: Option<u64>,
    /// The client asked for `stamp` frames ahead of live output (WI-4950).
    stamps: bool,
    /// Who attached: what decides whether its keystrokes may answer a
    /// permission prompt (WI-983).
    identity: auth::AuthorizedIdentity,
}

/// Read the first frame after upgrade. Must be an `auth` control frame OR the
/// legacy `?token=` query param must have been correct. Returns `Some(_)` on
/// success, `None` on failure (after sending a close frame).
async fn authenticate(
    socket: &mut WebSocket,
    state: &Arc<AppState>,
    legacy_token: Option<&str>,
) -> Option<AttachAuth> {
    // The deprecated ?token= query path is off unless an operator opted back
    // in: a token there lands in proxy/access logs and browser history.
    if let Some(tok) = legacy_token {
        if state.config.ws_query_token_allowed {
            let verdict = token_ok(state, tok).await;
            if let TokenVerdict::Unavailable = verdict {
                close_with(socket, CLOSE_CORE_UNAVAILABLE, "core unavailable, retry").await;
                return None;
            }
            if let TokenVerdict::Ok(identity) = verdict {
                tracing::warn!(
                    target: "vogt::audit",
                    "WS attach authenticated via the deprecated ?token= query \
                     parameter; migrate the client to first-frame auth"
                );
                return Some(AttachAuth {
                    resume_from: None,
                    snapshot_tail_bytes: None,
                    stamps: false,
                    identity,
                });
            }
            // A wrong legacy token is a guess; count it, then fall through to
            // give the client its first-frame chance.
            auth::record_ws_auth_failure("wrong-token").await;
        } else {
            tracing::warn!(
                target: "vogt::audit",
                "WS attach supplied a ?token= query parameter but it is \
                 disabled (set ENGINE_WS_QUERY_TOKEN=true to re-enable); \
                 expecting first-frame auth"
            );
        }
    }

    let first = match tokio::time::timeout(AUTH_DEADLINE, socket.recv()).await {
        Ok(Some(Ok(msg))) => msg,
        Ok(Some(Err(_))) | Ok(None) => {
            return None;
        }
        Err(_) => {
            close_with(socket, 4408, "auth timeout").await;
            return None;
        }
    };
    let text = match first {
        Message::Text(s) => s,
        _ => {
            auth::record_ws_auth_failure("malformed").await;
            close_with(socket, 4401, "auth frame required").await;
            return None;
        }
    };
    let parsed: ClientControl = match serde_json::from_str(&text) {
        Ok(c) => c,
        Err(_) => {
            auth::record_ws_auth_failure("malformed").await;
            close_with(socket, 4401, "auth frame required").await;
            return None;
        }
    };
    let ClientControl::Auth {
        token,
        resume_from,
        snapshot_tail_bytes,
        stamps,
    } = parsed
    else {
        auth::record_ws_auth_failure("wrong-token").await;
        close_with(socket, 4401, "unauthorized").await;
        return None;
    };
    match token_ok(state, &token).await {
        TokenVerdict::Ok(identity) => Some(AttachAuth {
            resume_from,
            snapshot_tail_bytes,
            stamps,
            identity,
        }),
        TokenVerdict::Refused => {
            auth::record_ws_auth_failure("wrong-token").await;
            close_with(socket, 4401, "unauthorized").await;
            None
        }
        TokenVerdict::Unavailable => {
            close_with(socket, CLOSE_CORE_UNAVAILABLE, "core unavailable, retry").await;
            None
        }
    }
}

/// The attach exchange for a hibernated session: a full snapshot of its kept
/// output, `snapshot-done`, `hibernated`, and a normal close.
async fn send_hibernated(
    socket: &mut WebSocket,
    id: Uuid,
    bytes: bytes::Bytes,
    rows: u16,
    cols: u16,
) {
    let frames = [ServerControl::SnapshotStart {
        session_id: Some(id),
        scrollback_bytes: bytes.len() as u64,
        scrollback_pos: bytes.len() as u64,
        reset: true,
        cols: Some(cols),
        rows: Some(rows),
    }];
    for frame in frames {
        if socket
            .send(Message::Text(serde_json::to_string(&frame).unwrap().into()))
            .await
            .is_err()
        {
            return;
        }
    }
    let mut offset = 0;
    while offset < bytes.len() {
        let end = (offset + SNAPSHOT_CHUNK).min(bytes.len());
        if socket
            .send(Message::Binary(bytes.slice(offset..end)))
            .await
            .is_err()
        {
            return;
        }
        offset = end;
    }
    for frame in [ServerControl::SnapshotDone, ServerControl::Hibernated] {
        if socket
            .send(Message::Text(serde_json::to_string(&frame).unwrap().into()))
            .await
            .is_err()
        {
            return;
        }
    }
    close_with(socket, 1000, "hibernated").await;
}

/// Whether a keystroke from this socket may reach the PTY now: always for a
/// person; for anyone else, not while a permission prompt is showing
/// (WI-983, `person_gate`). The render runs off the async thread, and only
/// for a caller who is not a person, so a person's typing stays cheap.
async fn may_type(
    session: &Arc<Session>,
    identity: &auth::AuthorizedIdentity,
) -> Result<(), String> {
    if crate::person_gate::is_person(Some(identity), None) {
        return Ok(());
    }
    let reading = Arc::clone(session);
    let identity = identity.clone();
    tokio::task::spawn_blocking(move || {
        crate::person_gate::guard(
            &reading,
            Some(&identity),
            None,
            crate::person_gate::Via::Attach,
        )
    })
    .await
    .map_err(|e| format!("could not read the screen: {e}"))?
    .map_err(|refusal| refusal.to_string())
}

/// The snapshot header, the scrollback in zero-copy `Bytes` slices, and the
/// done marker. `false` when the socket went away part-way.
async fn send_snapshot(
    sink: &mut SplitSink<WebSocket, Message>,
    meta: &ServerControl,
    snapshot: &bytes::Bytes,
) -> bool {
    if sink
        .send(Message::Text(serde_json::to_string(meta).unwrap().into()))
        .await
        .is_err()
    {
        return false;
    }

    // Stream the scrollback in zero-copy `Bytes` slices: `snapshot`
    // is `Bytes`, so each frame shares the buffer instead of copying 64 KiB.
    let mut offset = 0;
    while offset < snapshot.len() {
        let end = (offset + SNAPSHOT_CHUNK).min(snapshot.len());
        if sink
            .send(Message::Binary(snapshot.slice(offset..end)))
            .await
            .is_err()
        {
            return false;
        }
        offset = end;
    }
    sink.send(Message::Text(
        serde_json::to_string(&ServerControl::SnapshotDone)
            .unwrap()
            .into(),
    ))
    .await
    .is_ok()
}

/// Write a client's input to the PTY and stamp the input clocks, on the
/// blocking pool. Both steps take blocking mutexes the PTY reader holds while
/// it parses output (the writer lock, the terminal lock), and the PTY write
/// itself blocks when the child is not reading. Waiting for those on an async
/// worker stalls every task scheduled there, so under load one busy session
/// made every terminal lag. Awaited one frame at a time, so input order holds.
async fn deliver_input(session: &Arc<Session>, data: Vec<u8>, person: bool) -> std::io::Result<()> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || {
        session.write_input(&data)?;
        if person {
            session.note_person_input();
            if has_typed_bytes(&data) {
                session.note_addressed(false);
            }
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

/// Inbound: client -> PTY stdin + control frames.
async fn inbound_loop(
    mut stream: SplitStream<WebSocket>,
    heard: Arc<AtomicU64>,
    clock: Instant,
    writer_session: Arc<Session>,
    identity: auth::AuthorizedIdentity,
    refused_tx: mpsc::UnboundedSender<String>,
    ping_tx: mpsc::UnboundedSender<u64>,
) {
    while let Some(msg) = stream.next().await {
        let Ok(msg) = msg else { break };
        heard.store(millis_since(clock), Ordering::Relaxed);
        match msg {
            Message::Binary(data) => {
                if data.len() > MAX_INPUT_BYTES {
                    continue;
                }
                if let Err(refusal) = may_type(&writer_session, &identity).await {
                    let _ = refused_tx.send(refusal);
                    continue;
                }
                // The socket already passed `may_type`. A person's
                // keystroke moves the retention clock; an agent's
                // (allowed while no permission dialog shows) does not.
                let person = crate::person_gate::is_person(Some(&identity), None);
                if deliver_input(&writer_session, data.to_vec(), person)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Message::Text(s) => {
                // Try to decode a control frame; fall back to raw text input.
                match serde_json::from_str::<ClientControl>(&s) {
                    Ok(ClientControl::Resize { cols, rows }) => {
                        let (cols, rows) = crate::pty::clamp_pty_size(cols, rows);
                        let _ = writer_session.resize(cols, rows);
                    }
                    Ok(ClientControl::Ping { id }) => {
                        // Hand the probe to the outbound task; it answers
                        // with the position it has actually sent this
                        // socket, after flushing queued output, so the pong
                        // can never report the server ahead of the client.
                        let _ = ping_tx.send(id);
                    }
                    Ok(ClientControl::Auth { .. }) => {
                        // Already authenticated; ignore further auth frames.
                    }
                    Err(_) => {
                        // Plain-text input (some tools send text frames).
                        if s.len() > MAX_INPUT_BYTES {
                            continue;
                        }
                        if let Err(refusal) = may_type(&writer_session, &identity).await {
                            let _ = refused_tx.send(refusal);
                            continue;
                        }
                        let person = crate::person_gate::is_person(Some(&identity), None);
                        if deliver_input(&writer_session, s.as_bytes().to_vec(), person)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }
}

struct OutboundCtx {
    sink: SplitSink<WebSocket, Message>,
    rx: tokio::sync::broadcast::Receiver<OutputChunk>,
    size_rx: tokio::sync::watch::Receiver<(u16, u16)>,
    idle_rx: tokio::sync::oneshot::Receiver<()>,
    refused_rx: mpsc::UnboundedReceiver<String>,
    ping_rx: mpsc::UnboundedReceiver<u64>,
    session: Arc<Session>,
    snap_pos: u64,
    ping_every: Duration,
    /// Send a `stamp` frame before each live output frame.
    stamps: bool,
}

/// Wall-clock ms since the epoch, for `stamp` frames.
fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The text frame that precedes a live output frame for a client that asked
/// for stamps: the engine's send time, so a trace can split network from
/// client time (WI-4950).
fn stamp_frame(at: u64) -> String {
    serde_json::to_string(&ServerControl::Stamp { at }).expect("Stamp serializes")
}

/// Outbound: broadcast chunks -> client. Bursts are coalesced into fewer
/// frames, and a lagging client is recovered in-band rather than dropped.
async fn outbound_loop(ctx: OutboundCtx) {
    let OutboundCtx {
        mut sink,
        mut rx,
        mut size_rx,
        mut idle_rx,
        mut refused_rx,
        mut ping_rx,
        session: outbound_session,
        snap_pos,
        ping_every,
        stamps,
    } = ctx;
    // `snap_pos` is the dedup boundary handed to `live_skip`; `sent_pos` is
    // the absolute offset the client has been streamed up to. Both jump
    // forward after an in-band resync.
    let mut snap_pos = snap_pos;
    let mut sent_pos = snap_pos;
    // Consecutive resyncs with no normal live send in between. Reset on any
    // live output; a client that trips the ceiling is handed back to a
    // clean reattach instead of driving unbounded resnapshotting.
    let mut resyncs: u32 = 0;
    let mut ping_tick =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = &mut idle_rx => {
                // Counted by the watchdog, which knows it closed even if
                // this write never completes.
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code: CLOSE_IDLE,
                        reason: "idle".into(),
                    })))
                    .await;
                return;
            }
            _ = ping_tick.tick() => {
                if sink.send(Message::Ping(bytes::Bytes::new())).await.is_err() {
                    break;
                }
            }
            Ok(()) = size_rx.changed() => {
                // Another client (or this one) resized the PTY. Flush the
                // output already queued — it was painted before the
                // resize — then tell this client the new size, so it
                // renders what follows at the width the program paints
                // for (WI-1089).
                let Ok(lagged) =
                    flush_available(&mut sink, &mut rx, snap_pos, &mut sent_pos).await
                else {
                    break;
                };
                if lagged {
                    match recover_from_lag(
                        &mut sink,
                        &outbound_session,
                        sent_pos,
                        &mut resyncs,
                    )
                    .await
                    {
                        Recovery::Resynced(pos) => {
                            snap_pos = pos;
                            sent_pos = pos;
                        }
                        Recovery::GiveUp => break,
                    }
                }
                let (cols, rows) = *size_rx.borrow_and_update();
                let frame = ServerControl::Resize { cols, rows };
                if sink
                    .send(Message::Text(serde_json::to_string(&frame).unwrap().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Some(reason) = refused_rx.recv() => {
                let frame = ServerControl::InputRefused { reason };
                if sink
                    .send(Message::Text(serde_json::to_string(&frame).unwrap().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Some(ping_id) = ping_rx.recv() => {
                // Flush anything already queued for this socket, then answer
                // the probe with `sent_pos` — the byte offset actually
                // written here. Because the pong is ordered AFTER those
                // chunks on the wire and carries only what has been sent, it
                // can never report the server ahead of what the client has
                // received, so a bursty session no longer trips a spurious
                // recycle (WI-126).
                let Ok(lagged) =
                    flush_available(&mut sink, &mut rx, snap_pos, &mut sent_pos).await
                else {
                    break;
                };
                if lagged {
                    match recover_from_lag(
                        &mut sink,
                        &outbound_session,
                        sent_pos,
                        &mut resyncs,
                    )
                    .await
                    {
                        Recovery::Resynced(pos) => {
                            snap_pos = pos;
                            sent_pos = pos;
                        }
                        Recovery::GiveUp => break,
                    }
                }
                let pong = ServerControl::Pong { id: ping_id, pos: sent_pos };
                if sink
                    .send(Message::Text(serde_json::to_string(&pong).unwrap().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            result = rx.recv() => {
                let first = match result {
                    Ok(chunk) => chunk,
                    // Lagged straight from the blocking recv: recover in-band.
                    Err(RecvError::Lagged(_)) => {
                        match recover_from_lag(
                            &mut sink,
                            &outbound_session,
                            sent_pos,
                            &mut resyncs,
                        )
                        .await
                        {
                            Recovery::Resynced(pos) => {
                                snap_pos = pos;
                                sent_pos = pos;
                                continue;
                            }
                            Recovery::GiveUp => break,
                        }
                    }
                    Err(RecvError::Closed) => break,
                };

                // Drain everything already queued so a burst becomes one
                // frame, not dozens — each frame is a client main-thread
                // wakeup. Bounded so one session can't build a huge frame.
                let mut drained = vec![first];
                let mut queued = drained[0].data.len();
                let mut lagged = false;
                let mut closed = false;
                while queued < OUTBOUND_COALESCE_CAP {
                    match rx.try_recv() {
                        Ok(next) => {
                            queued += next.data.len();
                            drained.push(next);
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Lagged(_)) => {
                            lagged = true;
                            break;
                        }
                        Err(TryRecvError::Closed) => {
                            closed = true;
                            break;
                        }
                    }
                }

                let (frame, end) = coalesce(snap_pos, &drained);
                if !frame.is_empty() {
                    if stamps
                        && sink
                            .send(Message::Text(stamp_frame(unix_ms_now()).into()))
                            .await
                            .is_err()
                    {
                        break;
                    }
                    if sink.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                    // Live output flowed: the client is keeping up again.
                    resyncs = 0;
                }
                // Only now, with the frame written, is `end` the client's
                // cursor: the resync below resumes from `sent_pos`.
                if end > sent_pos {
                    sent_pos = end;
                }

                if closed {
                    break;
                }
                if lagged {
                    match recover_from_lag(
                        &mut sink,
                        &outbound_session,
                        sent_pos,
                        &mut resyncs,
                    )
                    .await
                    {
                        Recovery::Resynced(pos) => {
                            snap_pos = pos;
                            sent_pos = pos;
                        }
                        Recovery::GiveUp => break,
                    }
                }
            }
        }
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    id: Uuid,
    legacy_token: Option<String>,
) {
    let Some(auth) = authenticate(&mut socket, &state, legacy_token.as_deref()).await else {
        return;
    };

    // A hibernated session replays the screen it kept, then says so and
    // closes: there is nothing live to stream, and attaching must not wake
    // it — the PWA pre-warms panes, so attach-to-wake would bring back every
    // hibernated session the first time anybody opened the GUI.
    if let Some((bytes, rows, cols, _)) = state.sessions.hibernated_screen(id) {
        send_hibernated(&mut socket, id, bytes, rows, cols).await;
        return;
    }
    let session = match state.sessions.get(id) {
        Ok(s) => s,
        Err(_) => {
            close_with(&mut socket, 4404, "no such session").await;
            return;
        }
    };

    crate::metrics::metrics().ws_attach.inc(&[]);
    let (mut sink, stream) = socket.split();
    // Keepalive (WI-2704): the inbound task stamps every frame it reads; the
    // outbound task pings on `ping_every`; the watchdog below closes the
    // socket once nothing has come back for `KEEPALIVE_MISSED_PONGS` pings.
    let ping_every = state.config.ws_ping_interval;
    let clock = Instant::now();
    let last_heard = Arc::new(AtomicU64::new(0));
    let heard = Arc::clone(&last_heard);
    let (idle_tx, idle_rx) = tokio::sync::oneshot::channel::<()>();
    // Carries liveness-probe ids from the inbound task to the outbound task.
    // The pong is *formed* by the outbound task with the position it has
    // actually streamed, not by the inbound task with `total_written` — see the
    // ping branch of the outbound select (WI-126).
    let (ping_tx, ping_rx) = mpsc::unbounded_channel::<u64>();

    // Subscribe BEFORE snapshotting so no broadcast chunks are missed in the gap.
    let rx = session.subscribe();
    // Likewise the size: read it before the snapshot, marked seen, so a resize
    // landing after this point still reaches the client as a `resize` frame.
    let mut size_rx = session.watch_size();
    let (cols, rows) = *size_rx.borrow_and_update();
    let (snapshot, snap_pos, reset) = session.snapshot_for_attach(
        auth.resume_from,
        auth.snapshot_tail_bytes.map(|b| b as usize),
    );

    // Send a meta JSON header so clients know the session ID and current pos.
    let meta = ServerControl::SnapshotStart {
        session_id: Some(session.id),
        scrollback_bytes: snapshot.len() as u64,
        scrollback_pos: snap_pos,
        reset,
        cols: Some(cols),
        rows: Some(rows),
    };
    if !send_snapshot(&mut sink, &meta, &snapshot).await {
        return;
    }

    let writer_session = Arc::clone(&session);
    // Refusals the inbound task hands the outbound one to say in band.
    let (refused_tx, refused_rx) = mpsc::unbounded_channel::<String>();
    let identity = auth.identity;
    // Inbound: client → PTY stdin + control frames.
    let inbound = tokio::spawn(inbound_loop(
        stream,
        heard,
        clock,
        writer_session,
        identity,
        refused_tx,
        ping_tx,
    ));

    // Outbound: broadcast chunks → client. Bursts are coalesced into fewer
    // frames, and a lagging client is recovered in-band rather than dropped
    let outbound_session = Arc::clone(&session);
    let outbound = tokio::spawn(outbound_loop(OutboundCtx {
        sink,
        rx,
        size_rx,
        idle_rx,
        refused_rx,
        ping_rx,
        session: outbound_session,
        snap_pos,
        ping_every,
        stamps: auth.stamps,
    }));

    // First one to finish terminates the other — aborted, not just dropped:
    // a dropped JoinHandle detaches, and a stale outbound task would keep its
    // broadcast receiver (and the dead socket) alive (WI-2704).
    let mut inbound = inbound;
    let mut outbound = outbound;
    let mut watchdog = tokio::time::interval(ping_every / 4);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_tx = Some(idle_tx);
    let closed_by_server = loop {
        tokio::select! {
            _ = &mut inbound => break false,
            _ = &mut outbound => break false,
            _ = watchdog.tick() => {
                let since = Duration::from_millis(
                    millis_since(clock).saturating_sub(last_heard.load(Ordering::Relaxed)),
                );
                if keepalive_expired(since, ping_every) {
                    crate::metrics::metrics().ws_idle_close.inc(&[]);
                    tracing::info!(session = %id, silent_ms = since.as_millis() as u64,
                        "closing idle attach socket: missed keepalive pongs");
                    if let Some(tx) = idle_tx.take() {
                        let _ = tx.send(());
                    }
                    record_close(&CLOSE_IDLE.to_string());
                    let _ = tokio::time::timeout(IDLE_CLOSE_GRACE, &mut outbound).await;
                    break true;
                }
            }
        }
    };
    inbound.abort();
    outbound.abort();
    if !closed_by_server {
        record_close("none");
    }
}

/// Whether a frame carries anything a person typed, once the terminal's own
/// escape sequences are skipped. Opening or focusing a terminal sends focus
/// reports, mouse events and device-attribute replies; none of those address
/// a blocked report (WI-1314). Arrow keys are escape sequences too, and do
/// not count; a bracketed paste does, by its text.
fn has_typed_bytes(data: &[u8]) -> bool {
    let mut i = 0;
    while i < data.len() {
        if data[i] != 0x1b {
            return true;
        }
        i += 1;
        match data.get(i) {
            // CSI: parameters, then a final byte in 0x40..=0x7e. A bare
            // `ESC [ M` is an X10 mouse report with three raw bytes after it.
            Some(b'[') => {
                let start = i + 1;
                i = start;
                while i < data.len() && !(0x40..=0x7e).contains(&data[i]) {
                    i += 1;
                }
                let x10 = i == start && data.get(i) == Some(&b'M');
                i += 1;
                if x10 {
                    i += 3;
                }
            }
            // OSC: up to BEL or ST (`ESC \`).
            Some(b']') => {
                i += 1;
                while i < data.len() && data[i] != 0x07 && data[i] != 0x1b {
                    i += 1;
                }
                i += if data.get(i) == Some(&0x1b) { 2 } else { 1 };
            }
            // SS3 (`ESC O x`, application-mode arrows) and other two-byte
            // escapes; a lone Escape key press is not addressing anything.
            Some(b'O') => i += 2,
            Some(_) => i += 1,
            None => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::keepalive_expired;
    use std::time::Duration;

    #[test]
    fn stamp_frame_is_the_engine_send_time_control_frame() {
        assert_eq!(
            super::stamp_frame(1_700_000_000_123),
            r#"{"type":"stamp","at":1700000000123}"#
        );
    }

    #[test]
    fn the_default_keepalive_closes_a_silent_socket_within_45_s() {
        // Two missed 20 s pings, checked every quarter interval: closed by
        // 45 s at the latest, never before 40 s (WI-2704).
        let every = Duration::from_secs(20);
        assert!(!keepalive_expired(Duration::from_secs(39), every));
        assert!(keepalive_expired(Duration::from_secs(40), every));
        assert!(Duration::from_secs(40) + every / 4 <= Duration::from_secs(45));
    }

    #[test]
    fn terminal_replies_are_not_typing_but_keys_and_pastes_are() {
        use super::has_typed_bytes;
        // WI-1314: what a terminal sends by itself does not address a block.
        for frame in [
            &b"\x1b[I"[..],
            b"\x1b[O",
            b"\x1b[?1;2c",
            b"\x1b[<0;10;5M",
            b"\x1b[M !!",
            b"\x1b]11;rgb:0000/0000/0000\x07",
            b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
            b"\x1b[A",
            b"\x1bOB",
            b"\x1b",
            b"",
        ] {
            assert!(!has_typed_bytes(frame), "{frame:?}");
        }
        for frame in [
            &b"y"[..],
            b"\r",
            b"\x1b[Ihello",
            b"\x1b[200~fixed it\x1b[201~",
        ] {
            assert!(has_typed_bytes(frame), "{frame:?}");
        }
    }

    use super::{coalesce, live_skip};
    use crate::pty::OutputChunk;
    use bytes::Bytes;

    fn chunk(pos: u64, data: &'static [u8]) -> OutputChunk {
        OutputChunk {
            pos,
            data: Bytes::from_static(data),
        }
    }

    #[test]
    fn coalesce_concatenates_consecutive_new_chunks() {
        // A burst of small chunks all past the boundary becomes one buffer, and
        // the returned cursor is the end of the last chunk.
        let chunks = [chunk(10, b"abc"), chunk(13, b"de"), chunk(15, b"f")];
        let (out, end) = coalesce(10, &chunks);
        assert_eq!(&out, b"abcdef");
        assert_eq!(end, 16);
    }

    #[test]
    fn coalesce_drops_chunks_already_below_the_boundary() {
        // The first chunk is fully within an earlier snapshot (pos+len <= 10);
        // only the not-yet-seen chunks survive, and the cursor tracks them.
        let chunks = [chunk(4, b"OLD"), chunk(10, b"new")];
        let (out, end) = coalesce(10, &chunks);
        assert_eq!(&out, b"new");
        assert_eq!(end, 13);
    }

    #[test]
    fn coalesce_trims_a_chunk_straddling_the_boundary() {
        // Chunk [8,13) with boundary 10: only bytes [10,13) are new.
        let chunks = [chunk(8, b"XXabc")];
        let (out, end) = coalesce(10, &chunks);
        assert_eq!(&out, b"abc");
        assert_eq!(end, 13);
    }

    #[test]
    fn coalesce_forwards_nothing_and_keeps_the_cursor_when_all_seen() {
        // Everything is at or before the boundary: no bytes, cursor unchanged so
        // the caller keeps its existing sent position.
        let chunks = [chunk(0, b"seen"), chunk(4, b"more")];
        let (out, end) = coalesce(8, &chunks);
        assert!(out.is_empty());
        assert_eq!(end, 8);
    }

    #[test]
    fn chunk_fully_in_snapshot_is_dropped() {
        // Chunk [0,5) with a snapshot ending at 5: fully covered.
        assert_eq!(live_skip(0, 5, 5), None);
        assert_eq!(live_skip(0, 3, 5), None);
    }

    #[test]
    fn chunk_fully_after_snapshot_is_sent_whole() {
        // Chunk beginning exactly at the boundary is entirely new.
        assert_eq!(live_skip(5, 4, 5), Some(0));
        assert_eq!(live_skip(10, 4, 5), Some(0));
    }

    #[test]
    fn chunk_straddling_snapshot_boundary_skips_the_replayed_head() {
        // Chunk [3,7) with snapshot ending at 5: send only bytes [5,7).
        assert_eq!(live_skip(3, 4, 5), Some(2));
        // One-byte overlap: send all but the first byte.
        assert_eq!(live_skip(4, 3, 5), Some(1));
    }

    #[test]
    fn boundary_is_gapless_and_duplicate_free() {
        // Two adjacent chunks around the boundary reconstruct [snap_pos, end)
        // exactly once: the first is dropped, the second sent whole.
        let snap_pos = 8;
        assert_eq!(live_skip(4, 4, snap_pos), None); // [4,8) fully replayed
        assert_eq!(live_skip(8, 4, snap_pos), Some(0)); // [8,12) all new
    }
}
