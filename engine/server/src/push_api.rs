//! HTTP handlers for the push API + the background task that dispatches
//! notifications when sessions enter `waiting-for-input`.

use std::sync::Arc;

use axum::{extract::State, Json};
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use crate::{
    activity::ActivityState,
    app::AppState,
    error::Result,
    events::ServerEvent,
    push::{DispatchCounts, NotificationKind, PushPreferences, Subscription},
};

#[derive(Debug, Deserialize)]
pub struct SubscribeReq {
    #[serde(flatten)]
    pub sub: Subscription,
    pub label: Option<String>,
}

pub async fn public_key(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({
        "vapid_public_key": state.push.vapid_public_key(),
        "fcm_enabled": state.config.fcm_service_account_json.is_some(),
    }))
}

pub async fn subscribe(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SubscribeReq>,
) -> Result<Json<serde_json::Value>> {
    // The dispatcher POSTs to a stored WebPush endpoint from inside the pod
    // netns, so an attacker-chosen endpoint is a blind SSRF into loopback (the
    // core), the tailnet, or — under the docker-socket overlay — the host
    // network. Require https and refuse a non-routable host at the
    // subscribe boundary.
    if let Subscription::WebPush { endpoint, .. } = &req.sub {
        if !state.config.push_allow_insecure_endpoints {
            validate_webpush_endpoint(endpoint)?;
        }
    }
    let stored = state.push.add(req.sub, req.label)?;
    Ok(Json(
        json!({ "ok": true, "id": stored.id, "prefs": stored.prefs }),
    ))
}

/// Refuse a WebPush endpoint that is not an https URL to a routable host.
/// Hostnames are allowed (real push services use them); only an IP
/// *literal* in a private/loopback/link-local range is rejected here, which is
/// the direct SSRF vector.
fn validate_webpush_endpoint(endpoint: &str) -> Result<()> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| {
        crate::error::ApiError::BadRequest("push endpoint is not a valid URL".into())
    })?;
    if url.scheme() != "https" {
        return Err(crate::error::ApiError::BadRequest(
            "push endpoint must be https".into(),
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(crate::error::ApiError::BadRequest(
            "push endpoint has no host".into(),
        ));
    };
    // IPv6 literals arrive bracketed in a URL host.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                    || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        };
        if blocked {
            return Err(crate::error::ApiError::BadRequest(
                "push endpoint host is not routable".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UpdateReq {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub clear_label: bool,
    #[serde(default)]
    pub prefs: Option<PushPreferences>,
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateReq>,
) -> Result<Json<serde_json::Value>> {
    let label = if req.clear_label {
        Some(None)
    } else if req.label.is_some() {
        Some(req.label)
    } else {
        None
    };
    let updated = state.push.update(&req.id, label, req.prefs)?;
    Ok(Json(json!({
        "ok": true,
        "id": updated.id,
        "label": updated.label,
        "prefs": updated.prefs,
    })))
}

#[derive(Debug, Deserialize)]
pub struct UnsubscribeReq {
    pub id: String,
}

pub async fn unsubscribe(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UnsubscribeReq>,
) -> Result<Json<serde_json::Value>> {
    let removed = state.push.remove(&req.id)?;
    Ok(Json(json!({ "ok": removed })))
}

pub async fn list(State(state): State<Arc<AppState>>) -> Json<Vec<serde_json::Value>> {
    let xs = state
        .push
        .list()
        .into_iter()
        .map(|s| {
            // Strip the secret bits before exposing — endpoint URL alone is enough.
            let kind = match &s.sub {
                Subscription::WebPush { endpoint, .. } => json!({
                    "kind": "web-push",
                    "endpoint_host": endpoint
                        .split("//").nth(1).and_then(|x| x.split('/').next()),
                }),
                Subscription::Fcm { .. } => json!({ "kind": "fcm" }),
            };
            json!({
                "id": s.id,
                "label": s.label,
                "created_at": s.created_at.to_string(),
                "kind": kind,
                "prefs": s.prefs,
                "pending_digest_count": s.pending_digest.as_ref().map(|digest| digest.total_count).unwrap_or(0),
                "pending_digest_since": s.pending_digest.as_ref().map(|digest| digest.queued_at.to_string()),
            })
        })
        .collect();
    Json(xs)
}

#[derive(Debug, Deserialize)]
pub struct TestReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

pub async fn test_dispatch(
    State(state): State<Arc<AppState>>,
    Json(req): Json<TestReq>,
) -> Json<serde_json::Value> {
    let title = req.title.unwrap_or_else(|| "Vogt test".into());
    let body = req
        .body
        .unwrap_or_else(|| "Push notifications are working.".into());
    let counts = state
        .push
        .notify(
            NotificationKind::Test,
            &title,
            &body,
            json!({ "kind": "test" }),
        )
        .await;
    Json(json!({ "ok": counts.ok, "fail": counts.fail, "queued": counts.queued }))
}

pub async fn flush_digests(State(state): State<Arc<AppState>>) -> Json<DispatchCounts> {
    Json(state.push.flush_ready_digests().await)
}

/// Spawn the background task that watches the event bus and pushes a
/// notification when any session transitions to `waiting-for-input`,
/// `awaiting-approval` or `errored`.
///
/// A permission dialog rides the `waiting-for-input` preference (it is the
/// most urgent kind of waiting: the agent CLI denies by itself when its
/// countdown runs out), with its own title and the command it asks about in
/// the body, so the person can answer before the deadline.
pub fn spawn_activity_watcher(state: Arc<AppState>) {
    let mut rx = state.bus.subscribe();
    Arc::clone(&state.boot_tasks).spawn("push-activity", async move {
        let mut seen = PushedOnce::default();
        loop {
            // A lag used to end this loop — `while let Ok(..)` — and with it
            // every push for the life of the process, silently (WI-920). A
            // lag now costs the events it skipped and nothing more.
            let Some(ev) = state
                .bus
                .recv_or_skip(&mut rx, "push-activity-watcher")
                .await
            else {
                break;
            };
            // An agent reporting itself blocked on a person is the same kind
            // of interruption as a prompt waiting for input, and rides the
            // same preference.
            if let ServerEvent::SessionBlocked { id, blocked } = &ev {
                let Some(report) = blocked else {
                    seen.clear_blocked(*id);
                    continue;
                };
                // A report only oversight can resolve is not the person's to
                // answer; the escalation ladder promotes it if it goes
                // unanswered (WI-4951 1a).
                if !blocked_needs_person(report.needs) {
                    continue;
                }
                if !seen.first_blocked(*id, report) {
                    continue;
                }
                let PushMessage { title, body, data } = blocked_push(*id, report);
                let counts = state
                    .push
                    .notify(NotificationKind::WaitingForInput, &title, &body, data)
                    .await;
                info!(session = %id, ok = counts.ok, fail = counts.fail, queued = counts.queued, "push dispatched");
                continue;
            }
            // A grant request (WI-973) asks a person for a credential the
            // session cannot get by itself: the same interruption as a
            // blocked report, on the same preference (WI-996 E0).
            if let ServerEvent::VogtChanged { kind, summary, .. } = &ev {
                if let Some(push) = decision_asked_push(kind, summary) {
                    let counts = state
                        .push
                        .notify(
                            NotificationKind::WaitingForInput,
                            &push.title,
                            &push.body,
                            push.data,
                        )
                        .await;
                    info!(
                        ok = counts.ok,
                        fail = counts.fail,
                        queued = counts.queued,
                        "decision push dispatched"
                    );
                    continue;
                }
                let Some(push) = grant_request_push(kind, summary, |target| {
                    target
                        .parse()
                        .ok()
                        .and_then(|id| state.sessions.get(id).ok())
                        .map(|s| s.name())
                }) else {
                    continue;
                };
                let counts = state
                    .push
                    .notify(
                        NotificationKind::WaitingForInput,
                        &push.title,
                        &push.body,
                        push.data,
                    )
                    .await;
                info!(
                    ok = counts.ok,
                    fail = counts.fail,
                    queued = counts.queued,
                    "grant-request push dispatched"
                );
                continue;
            }
            if let ServerEvent::Activity {
                id,
                state: act,
                approval,
                ..
            } = ev
            {
                let (kind, verb, data_kind) = match act {
                    ActivityState::WaitingForInput => (
                        NotificationKind::WaitingForInput,
                        "is waiting for input",
                        "waiting-for-input",
                    ),
                    ActivityState::AwaitingApproval => (
                        NotificationKind::WaitingForInput,
                        "needs approval",
                        "awaiting-approval",
                    ),
                    ActivityState::Errored => (NotificationKind::Errored, "errored", "errored"),
                    _ => {
                        seen.clear_prompt(id);
                        continue;
                    }
                };
                // The same prompt re-reported (an Activity flip back and forth
                // over one dialog) is one interruption, not one per flip
                // (WI-4951 1b).
                let prompt_key = format!(
                    "{data_kind}:{}",
                    approval
                        .as_ref()
                        .map(|a| a.command_excerpt.as_str())
                        .unwrap_or("")
                );
                if !seen.first_prompt(id, prompt_key) {
                    continue;
                }
                let session = state.sessions.get(id).ok();
                let name = session
                    .as_ref()
                    .map(|s| s.name())
                    .unwrap_or_else(|| id.to_string());
                let title = format!("{name} {verb}");
                let approval_body = approval.as_ref().map(approval_push_body);
                let body = approval_body
                    .as_deref()
                    .unwrap_or("Tap to open the session in Vogt.");
                let data = json!({
                    "kind": data_kind,
                    "session_id": id.to_string(),
                    "url": format!("/#/t/{id}"),
                });
                let counts = state.push.notify(kind, &title, body, data).await;
                info!(session = %id, ok = counts.ok, fail = counts.fail, queued = counts.queued, "push dispatched");
            }
        }
    });
}

/// Whether a blocked report is the person's to answer. `overseer` is left
/// to oversight; the escalation ladder promotes it to the person if it goes
/// unanswered.
fn blocked_needs_person(needs: vogt_engine_contract::EscalationNeeds) -> bool {
    !matches!(needs, vogt_engine_contract::EscalationNeeds::Overseer)
}

/// What the watcher has already pushed per session, so one blocked report
/// or one prompt pushes once, however often it is re-announced. An entry is
/// cleared when the session leaves that state, so the next one pushes again.
#[derive(Default)]
struct PushedOnce {
    blocked: std::collections::HashMap<uuid::Uuid, String>,
    prompt: std::collections::HashMap<uuid::Uuid, String>,
}

impl PushedOnce {
    fn first_blocked(
        &mut self,
        id: uuid::Uuid,
        report: &vogt_engine_contract::BlockedReport,
    ) -> bool {
        let key = format!(
            "{}:{}:{}",
            report.boundary.as_str(),
            serde_json::to_string(&report.needs).unwrap_or_default(),
            report.reason
        );
        self.blocked.insert(id, key.clone()).as_deref() != Some(key.as_str())
    }

    fn clear_blocked(&mut self, id: uuid::Uuid) {
        self.blocked.remove(&id);
    }

    fn first_prompt(&mut self, id: uuid::Uuid, key: String) -> bool {
        self.prompt.insert(id, key.clone()).as_deref() != Some(key.as_str())
    }

    fn clear_prompt(&mut self, id: uuid::Uuid) {
        self.prompt.remove(&id);
    }
}

/// The core event `decision_ask` raises (`decisions.DECISION_ASKED_EVENT`).
const DECISION_ASKED_KIND: &str = "decision.asked";

/// The push for a newly asked decision, or `None` for any other event.
///
/// The question is worker-set text and a push leaves the box, so, as with a
/// blocked report, it is not carried; the decision is answered in the Inbox.
fn decision_asked_push(kind: &str, summary: &serde_json::Value) -> Option<PushMessage> {
    if kind != DECISION_ASKED_KIND {
        return None;
    }
    let field = |k: &str| summary.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let work = field("work_item");
    let body = if work.is_empty() {
        "Open the Inbox to answer.".to_string()
    } else {
        format!("About {work}. Open the Inbox to answer.")
    };
    let data = json!({
        "kind": "decision-asked",
        "decision_id": field("decision_id"),
        "session_id": field("asker_session"),
        "needs": "person",
        "boundary": "decision",
        "url": "/#/inbox",
    });
    Some(PushMessage {
        title: "A Vogt session asks you to decide".to_string(),
        body,
        data,
    })
}

/// The core event a grant request raises (`grants.SESSION_GRANT_REQUESTED_EVENT`).
const GRANT_REQUESTED_KIND: &str = "session.grant_requested";

/// A notification to send: title, body and the click payload.
struct PushMessage {
    title: String,
    body: String,
    data: serde_json::Value,
}

/// The push for a newly requested grant, or `None` for any other event.
///
/// Built from the event summary alone, which names the grant and never a
/// value. The grant is decided in the Inbox, so that is where the tap goes.
/// `name_of` maps the target engine session id to its display name.
fn grant_request_push(
    kind: &str,
    summary: &serde_json::Value,
    name_of: impl FnOnce(&str) -> Option<String>,
) -> Option<PushMessage> {
    if kind != GRANT_REQUESTED_KIND {
        return None;
    }
    let field = |k: &str| summary.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let target = field("target");
    let var = field("var");
    let name = name_of(target).unwrap_or_else(|| {
        if target.is_empty() {
            "A session".to_string()
        } else {
            target.to_string()
        }
    });
    let what = if var.is_empty() { "a grant" } else { var };
    // WI-5134: a write grant says so up front, so the person knows they are
    // approving a secret write, not a read.
    let title = if field("mode") == "write" {
        format!("[WRITE] {name} asks to write {what}")
    } else {
        format!("{name} asks for {what}")
    };
    let body = match summary.get("uses").and_then(|v| v.as_i64()) {
        Some(n) => format!("{n} use(s). Approve or deny it in the Inbox."),
        None => "Approve or deny it in the Inbox.".to_string(),
    };
    let data = json!({
        "kind": "grant-request",
        "grant_id": field("grant_id"),
        "session_id": target,
        "needs": "person",
        "boundary": "credential",
        "mode": if field("mode") == "write" { "write" } else { "read" },
        "url": "/#/inbox",
    });
    Some(PushMessage { title, body, data })
}

/// The push for a blocked report. A push leaves the box, and both the
/// reason and the session's name are worker-set text, so it carries neither:
/// only the boundary, who it needs and the content key. The ask stays in
/// the Inbox.
fn blocked_push(id: uuid::Uuid, report: &vogt_engine_contract::BlockedReport) -> PushMessage {
    let title = "A Vogt session is blocked on you".to_string();
    let body = format!(
        "A {} needs {}; open the Inbox.",
        report.boundary.as_str().replace('_', " "),
        match report.needs {
            vogt_engine_contract::EscalationNeeds::Person => "you",
            vogt_engine_contract::EscalationNeeds::Overseer => "its overseer",
            vogt_engine_contract::EscalationNeeds::Either => "you or its overseer",
        }
    );
    let data = json!({
        "kind": "session-blocked",
        "session_id": id.to_string(),
        "needs": report.needs,
        "boundary": report.boundary,
        "key": report.key,
        "url": format!("/#/t/{id}"),
    });
    PushMessage { title, body, data }
}

/// A push body for a permission dialog: the deadline, when there is one, and
/// the first lines of what it asks about, short enough for a lock screen.
pub fn approval_push_body(approval: &vogt_engine_contract::ApprovalPrompt) -> String {
    let what: String = approval
        .command_excerpt
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
        .chars()
        .take(160)
        .collect();
    match approval.deadline_seconds {
        Some(secs) => format!("Auto-deny in {secs}s. {what}"),
        None => what,
    }
}

/// The core event kinds worth a phone interruption.
///
/// A named set, never a `starts_with("drift.")` prefix. The requirement says
/// "and for nothing else by default", and a prefix silently opts in to every
/// kind the core adds later — which is exactly how a notification surface
/// grows without anyone deciding that it should. `drift.resolved` is
/// deliberately absent: somebody resolving drift is somebody already looking
/// at it.
///
/// Spelled as the core spells it: `DRIFT_RAISED_EVENT` in
/// `services/drift_service.py`. `vogt-engine-contract` gave `drift.opened` as
/// its example of a kind — a string the core has never emitted — and a filter
/// written from that comment would match nothing while looking correct. That
/// comment is fixed now; this note stays, because the next person adding a
/// kind here will reach for the same place. `tests/test_drift.py` asserts the
/// two spellings still agree.
const DRIFT_NOTIFY_KINDS: [&str; 1] = ["drift.raised"];

/// How long to keep collecting drift before sending one notification about
/// all of it. See `spawn_vogt_drift_watcher`.
const DRIFT_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// Spawn the background task that turns newly raised drift into a push
///
/// This is the fan-out half only. The polling half is
/// `vogt_core::spawn_event_follower`, which follows the core's `events.list`
/// cursor and republishes each change onto this bus as `VogtChanged` — so
/// this watcher subscribes to the bus exactly as `spawn_activity_watcher`
/// above does, and inherits the follower's properties instead of restating
/// them: silent when no core or no core token is configured, quiet through an
/// outage, and starting from the core's current head so a boot replays
/// nothing.
///
/// **What reading the bus costs, stated rather than discovered.** The
/// follower's cursor is in memory, so drift raised while this process was
/// down is never republished and never notified. A redeploy is therefore a
/// hole in the notification stream. That is accepted, on two grounds. A drift
/// proposal is not an event that expires — it stays open in the inbox on the
/// projects surface until somebody rules on it, so the *work* is never lost,
/// only the interruption. And the alternative costs more than it looks:
/// a second cursor, persisted, is a second thing to seed, to migrate and to
/// get wrong, and its characteristic failure is a phone replaying an estate's
/// history after a restart — which is the failure that makes someone turn the
/// channel off, taking `waiting-for-input` with it. A missed buzz is
/// recoverable by opening the app; a channel someone disabled is not.
///
/// **It coalesces, and its sibling above does not.** That is the one
/// deliberate difference, and it is about how the two events arrive. Two
/// sessions entering `waiting-for-input` in the same instant is a
/// coincidence; drift arriving in a burst is the *normal* case, because
/// `drift.detect` sweeps and raises everything it finds in one pass — and the
/// follower then delivers that whole batch from a single poll. One
/// notification per proposal would be thirty buzzes from one sweep.
///
/// Latency is the follower's interval plus this window: up to five seconds
/// before the event reaches the bus, then up to ten more spent collecting.
/// For "come and look at this when you can" that is well inside useful, and
/// it is the price of not buzzing thirty times.
///
/// Quiet-hours digesting is not reimplemented here: `PushManager::notify`
/// already queues rather than sends during quiet hours, per subscription,
/// which is the right layer for it.
pub fn spawn_vogt_drift_watcher(state: Arc<AppState>) {
    use tokio::sync::broadcast::error::RecvError;

    let mut rx = state.bus.subscribe();
    Arc::clone(&state.boot_tasks).spawn("push-drift", async move {
        loop {
            // Block until there is drift at all. Everything else on this bus
            // — every activity change, every session lifecycle event — falls
            // through here costing one comparison.
            match rx.recv().await {
                Ok(event) if is_notifiable_drift(&event) => {}
                Ok(_) => continue,
                // Lagged means this task fell behind a burst and lost events.
                // Not a reason to stop watching, and what was lost is drift
                // proposals that stay open in the inbox regardless.
                Err(RecvError::Lagged(skipped)) => {
                    state.bus.note_lag("push-drift-watcher", skipped);
                    continue;
                }
                Err(RecvError::Closed) => return,
            }

            // The window. Anything further inside it is counted, not
            // announced.
            let mut count: u32 = 1;
            let deadline = tokio::time::Instant::now() + DRIFT_COALESCE_WINDOW;
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Ok(event)) => {
                        if is_notifiable_drift(&event) {
                            count = count.saturating_add(1);
                        }
                    }
                    Ok(Err(RecvError::Lagged(_))) => continue,
                    Ok(Err(RecvError::Closed)) => break,
                    Err(_elapsed) => break,
                }
            }

            let title = if count == 1 {
                "New drift".to_string()
            } else {
                format!("{count} new drift proposals")
            };
            // The payload says what happened and where to act, and cannot say
            // more: the change event carries kind, entity kind, id and seq by
            // design — a client that wants the change reads it from Vogt — so
            // there is no summary here to quote. The inbox is on the projects
            // surface, which is where accepting or rejecting is possible; a
            // notification that opens somewhere you cannot act wasted the tap.
            let body = "The estate disagrees with what was declared about it. \
                        Tap to review the drift inbox.";
            let data = json!({
                "kind": "drift",
                "count": count,
                "url": "/#/projects",
            });
            let counts = state
                .push
                .notify(NotificationKind::Drift, &title, body, data)
                .await;
            info!(
                drift = count,
                ok = counts.ok,
                fail = counts.fail,
                queued = counts.queued,
                "drift push dispatched"
            );
        }
    });
}

/// Is this bus event drift that is worth waking someone for?
fn is_notifiable_drift(event: &ServerEvent) -> bool {
    matches!(event, ServerEvent::VogtChanged { kind, .. }
        if DRIFT_NOTIFY_KINDS.contains(&kind.as_str()))
}

/// Spawn the background task that periodically scans live sessions and
/// pushes a one-shot notification when a session has sat continuously
/// `Idle` (not exited) for longer than `idle_stall_after_ms` — the case
/// where output just stops without printing a recognizable prompt, so the
/// `waiting-for-input` heuristic in `activity.rs` never fires.
pub fn spawn_idle_stall_watcher(state: Arc<AppState>) {
    use std::collections::HashSet;
    use uuid::Uuid;

    Arc::clone(&state.boot_tasks).spawn("push-idle-stall", async move {
        let mut notified: HashSet<Uuid> = HashSet::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let threshold = std::time::Duration::from_millis(state.config.idle_stall_after_ms);
            let mut still_idle: HashSet<Uuid> = HashSet::new();
            for session in state.sessions.live_sessions() {
                if session.exit_code().is_some() {
                    continue;
                }
                if session.activity() != ActivityState::Idle {
                    continue;
                }
                if session.activity_duration() < threshold {
                    continue;
                }
                still_idle.insert(session.id);
                if notified.contains(&session.id) {
                    continue;
                }
                let title = format!("{} has been idle a while", session.name());
                let body = "No output for a long time. Check whether it's stuck.";
                let data = json!({
                    "kind": "idle-stall",
                    "session_id": session.id.to_string(),
                    "url": format!("/#/t/{}", session.id),
                });
                let counts = state
                    .push
                    .notify(NotificationKind::IdleStall, &title, body, data)
                    .await;
                info!(session = %session.id, ok = counts.ok, fail = counts.fail, queued = counts.queued, "idle-stall push dispatched");
                notified.insert(session.id);
            }
            // Forget sessions that are no longer stalled (state changed, or
            // gone) so a future stall on the same id notifies again.
            notified.retain(|id| still_idle.contains(id));
        }
    });
}

pub fn spawn_digest_flusher(state: Arc<AppState>) {
    Arc::clone(&state.boot_tasks).spawn("push-digest", async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let counts = state.push.flush_ready_digests().await;
            if counts.ok > 0 || counts.fail > 0 {
                info!(ok = counts.ok, fail = counts.fail, "push digests flushed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_overseer_reports_skip_the_person() {
        use vogt_engine_contract::EscalationNeeds as N;
        assert!(blocked_needs_person(N::Person));
        assert!(blocked_needs_person(N::Either));
        assert!(!blocked_needs_person(N::Overseer));
    }

    #[test]
    fn a_prompt_pushes_once_until_the_session_leaves_it() {
        let id = uuid::Uuid::new_v4();
        let mut seen = PushedOnce::default();
        assert!(seen.first_prompt(id, "awaiting-approval:rm -rf x".into()));
        assert!(!seen.first_prompt(id, "awaiting-approval:rm -rf x".into()));
        assert!(seen.first_prompt(id, "awaiting-approval:ls".into()));
        seen.clear_prompt(id);
        assert!(seen.first_prompt(id, "awaiting-approval:ls".into()));
    }

    #[test]
    fn decision_asked_pushes_without_the_question_text() {
        let summary = json!({
            "decision_id": "dec_1",
            "asker_session": "abc",
            "work_item": "WI-1",
            "question": "secret-ish worker text",
        });
        let push = decision_asked_push("decision.asked", &summary).unwrap();
        assert_eq!(push.data["url"], "/#/inbox");
        assert_eq!(push.data["decision_id"], "dec_1");
        assert!(!push.body.contains("worker text") && !push.title.contains("worker text"));
        assert!(decision_asked_push("decision.answered", &summary).is_none());
    }

    #[test]
    fn webpush_endpoint_validation_blocks_ssrf_targets() {
        assert!(validate_webpush_endpoint("https://fcm.googleapis.com/fcm/x").is_ok());
        assert!(
            validate_webpush_endpoint("https://updates.push.services.mozilla.com/wp/x").is_ok()
        );
        // Non-https and non-routable IP literals are refused.
        assert!(validate_webpush_endpoint("http://fcm.googleapis.com/x").is_err());
        assert!(validate_webpush_endpoint("https://127.0.0.1/x").is_err());
        assert!(validate_webpush_endpoint("https://10.0.0.5/x").is_err());
        assert!(validate_webpush_endpoint("https://192.168.1.75:5500/x").is_err());
        assert!(validate_webpush_endpoint("https://169.254.169.254/x").is_err());
        assert!(validate_webpush_endpoint("https://[::1]/x").is_err());
        assert!(validate_webpush_endpoint("https://[fd00::1]/x").is_err());
        assert!(validate_webpush_endpoint("not a url").is_err());
    }

    #[test]
    fn a_blocked_push_carries_no_worker_text() {
        let token = "ghp_0123456789abcdefABCDEF0123456789abcd";
        let report = vogt_engine_contract::BlockedReport {
            reason: format!("need a token, tried {token}"),
            items: vec![format!("paste {token}")],
            since: "2026-10-31T00:00:00Z".into(),
            needs: vogt_engine_contract::EscalationNeeds::Overseer,
            boundary: vogt_engine_contract::EscalationBoundary::Credential,
            key: "s:credential:abc".into(),
        };
        let id = uuid::Uuid::nil();
        let PushMessage { title, body, data } = blocked_push(id, &report);
        assert_eq!(title, "A Vogt session is blocked on you");
        assert_eq!(body, "A credential needs its overseer; open the Inbox.");
        for text in [&title, &body, &data.to_string()] {
            assert!(!text.contains(token), "{text}");
            assert!(!text.contains("need a token"), "{text}");
        }
        assert_eq!(data["key"], "s:credential:abc");
        assert_eq!(data["needs"], "overseer");
        assert_eq!(data["boundary"], "credential");
        assert_eq!(data["session_id"], id.to_string());
    }

    #[test]
    fn a_grant_request_pushes_to_the_inbox_and_nothing_else_does() {
        let summary = json!({
            "grant_id": "grt_1", "target": "abc", "kind": "credential",
            "var": "GH_TOKEN", "uses": 1, "state": "pending",
        });
        let push = grant_request_push("session.grant_requested", &summary, |t| {
            assert_eq!(t, "abc");
            Some("worker-1".into())
        })
        .expect("a grant request pushes");
        assert_eq!(push.title, "worker-1 asks for GH_TOKEN");
        assert_eq!(push.body, "1 use(s). Approve or deny it in the Inbox.");
        assert_eq!(push.data["kind"], "grant-request");
        assert_eq!(push.data["grant_id"], "grt_1");
        assert_eq!(push.data["needs"], "person");
        assert_eq!(push.data["url"], "/#/inbox");

        // An unknown session falls back to its id; a bare summary still reads.
        let push = grant_request_push("session.grant_requested", &summary, |_| None).unwrap();
        assert_eq!(push.title, "abc asks for GH_TOKEN");
        let push = grant_request_push("session.grant_requested", &serde_json::Value::Null, |_| {
            None
        })
        .unwrap();
        assert_eq!(push.title, "A session asks for a grant");

        // A write grant is marked as one (WI-5134).
        let mut write = summary.clone();
        write["mode"] = json!("write");
        let push = grant_request_push("session.grant_requested", &write, |_| None).unwrap();
        assert_eq!(push.title, "[WRITE] abc asks to write GH_TOKEN");
        assert_eq!(push.data["mode"], "write");

        for kind in ["session.grant_decided", "drift.raised", "work.created"] {
            assert!(
                grant_request_push(kind, &summary, |_| None).is_none(),
                "{kind}"
            );
        }
    }

    fn vogt_event(kind: &str) -> ServerEvent {
        ServerEvent::VogtChanged {
            kind: kind.to_string(),
            entity_kind: "drift_proposal".into(),
            entity_id: "d-1".into(),
            seq: 1,
            summary: serde_json::Value::Null,
        }
    }

    /// The requirement's "and for nothing else by default", at the filter that keeps it.
    #[test]
    fn only_newly_raised_drift_notifies() {
        assert!(is_notifiable_drift(&vogt_event("drift.raised")));

        // Already being looked at by somebody.
        assert!(!is_notifiable_drift(&vogt_event("drift.resolved")));
        // Ordinary estate traffic, and the reason this is a named set rather
        // than a prefix: every one of these reaches the same bus.
        for kind in [
            "work.created",
            "work.transitioned",
            "project.imported",
            "observation.recorded",
            // The string the contract crate used to give as its example. If
            // this ever starts notifying, someone believed the comment over
            // the core.
            "drift.opened",
        ] {
            assert!(
                !is_notifiable_drift(&vogt_event(kind)),
                "{kind} must not notify"
            );
        }
    }

    /// A kind the core grows later must not opt itself in. This is the whole
    /// argument for a named set over `kind.starts_with("drift.")`.
    #[test]
    fn a_new_core_event_kind_does_not_opt_itself_in() {
        assert!(!is_notifiable_drift(&vogt_event("drift.escalated")));
        assert!(!is_notifiable_drift(&vogt_event("contract.violated")));
    }

    /// Nothing else on the bus is drift, whatever shape it arrives in.
    #[test]
    fn session_events_are_not_drift() {
        assert!(!is_notifiable_drift(&ServerEvent::Activity {
            id: uuid::Uuid::nil(),
            state: ActivityState::WaitingForInput,
            activity_changed_at: String::new(),
            approval: None,
            turn_started_at: None,
        }));
    }
}
