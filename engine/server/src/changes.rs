//! Session changes for an overseer (WI-1246).
//!
//! Every bus event has a monotonic sequence and the bus keeps a bounded ring
//! of them. `GET /api/sessions/changes` reads that ring after a cursor, and
//! `GET /api/sessions/wait-any` blocks until the next matching one, so an
//! overseer waits for a delta instead of sweeping on a timer.
//!
//! Not every bus event is a change. Activity states an overseer acts on
//! (`waiting-for-input`, `awaiting-approval`, `exited`, `stopped`, `errored`)
//! become `ready`, `approval`, `exited` and `errored`; `running`, `idle` and
//! `hibernated` do not, because hibernation has its own events and a session
//! that went quiet is not necessarily at its prompt. A session that did come
//! to rest at a prompt publishes `SessionReady` (WI-1519), which is the other
//! way a `ready` change arrives. `budget` is emitted from the budget watcher
//! (WI-1245 / C7). `reply` is a core `session.message` event: a session
//! answered whoever typed into it (WI-5314). Its summary carries the message
//! cursor and never the body. `commit` is a reserved kind and is not emitted
//! here.

use std::{collections::HashSet, time::Duration};

use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;
use vogt_engine_contract::{
    ActivityState, BlockedReport, ChangeEscalation, EscalationBoundary, EscalationNeeds,
    SessionChange, SessionChanges, SessionWaitAny,
};

use crate::{
    error::{ApiError, Result},
    events::{EventBus, Sequenced, ServerEvent},
};

/// The longest a single wait-any may block, the same ceiling as `/wait`.
pub const MAX_WAIT: Duration = Duration::from_secs(600);

/// How many changes one read returns at most.
const MAX_LIMIT: usize = 500;

/// Kinds a caller may name in `until`.
const KINDS: &[&str] = &[
    "ready",
    "approval",
    "exited",
    "errored",
    "blocked",
    "unblocked",
    "hibernated",
    "woken",
    "budget",
    "done",
    "quota_paused",
    "handoff",
    "reported",
    "ci",
    "reply",
    "escalated",
];

/// What an overseer waits for when it does not say.
const DEFAULT_UNTIL: &[&str] = &[
    "ready",
    "blocked",
    "quota_paused",
    "approval",
    "exited",
    "errored",
    "done",
    "handoff",
    "ci",
    "reply",
];

fn clip(text: &str) -> String {
    let mut out: String = text.chars().take(120).collect();
    if text.chars().count() > 120 {
        out.pop();
        out.push('…');
    }
    out
}

/// The core event a grant request raises (`grants.SESSION_GRANT_REQUESTED_EVENT`).
const GRANT_REQUESTED_KIND: &str = "session.grant_requested";
/// The core event a work-item comment raises (`work.WORK_COMMENTED_EVENT`).
pub(crate) const WORK_COMMENTED_KIND: &str = "work.commented";
/// The core event `session.report` raises (`session_report.SESSION_REPORTED_EVENT`).
pub(crate) const SESSION_REPORTED_KIND: &str = "session.reported";
/// The core event `session.reply` raises (`session_messages.SESSION_MESSAGE_EVENT`).
pub(crate) const SESSION_MESSAGE_KIND: &str = "session.message";
/// The core event `ci_watch` raises when a bound branch's CI settles.
pub(crate) const CI_BRANCH_CONCLUDED_KIND: &str = "ci.branch_concluded";
/// The core event for PR check rollups (`agent_tasks` `forge-pr-checks`).
pub(crate) const FORGE_PR_CHECKS_KIND: &str = "forge.pr.checks";

/// The ways a blocked report of this boundary can be resolved.
fn resolve_for(boundary: EscalationBoundary) -> Vec<String> {
    let ways: &[&str] = match boundary {
        EscalationBoundary::PermissionPrompt | EscalationBoundary::Decision => &["answer"],
        EscalationBoundary::Credential => &["grant", "do"],
        EscalationBoundary::DeniedAction => &["do", "lift_hold"],
        EscalationBoundary::Other => &["do"],
    };
    ways.iter().map(|w| (*w).to_string()).collect()
}

pub(crate) fn blocked_escalation(report: &BlockedReport) -> ChangeEscalation {
    ChangeEscalation {
        needs: report.needs,
        boundary: report.boundary,
        ask: clip(report.reason.trim()),
        key: report.key.clone(),
        resolve: resolve_for(report.boundary),
    }
}

/// A permission dialog as an escalation. The key is the one the WI-983
/// refusal names: `session:permission_prompt:sha256(question)[:16]`.
pub(crate) fn approval_escalation(
    id: Uuid,
    approval: Option<&vogt_engine_contract::ApprovalPrompt>,
) -> ChangeEscalation {
    let question = approval.map(|a| a.question.trim()).unwrap_or("");
    ChangeEscalation {
        needs: EscalationNeeds::Person,
        boundary: EscalationBoundary::PermissionPrompt,
        ask: clip(if question.is_empty() {
            "permission prompt"
        } else {
            question
        }),
        key: crate::pty::approval_key(id, question),
        resolve: vec!["answer".to_string()],
    }
}

/// A core grant request (WI-973), republished as `VogtChanged`, as the
/// change of its target session. Built from the summary alone, which names
/// the grant and never a value.
fn grant_change(summary: &serde_json::Value) -> Option<(Uuid, String, ChangeEscalation)> {
    let field = |k: &str| summary.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let target: Uuid = field("target").parse().ok()?;
    let var = field("var");
    let grant_id = field("grant_id");
    let ask = clip(&if var.is_empty() {
        "asks for a grant".to_string()
    } else {
        format!("asks for {var}")
    });
    let escalation = ChangeEscalation {
        needs: EscalationNeeds::Person,
        boundary: EscalationBoundary::Credential,
        ask: ask.clone(),
        key: format!("{target}:credential:grant:{grant_id}"),
        resolve: vec!["grant".to_string()],
    };
    Some((target, format!("grant request: {ask}"), escalation))
}

/// A `work.commented` handoff event with a resolved `engine_session_id`
/// (WI-5058).
fn handoff_change(summary: &serde_json::Value) -> Option<(Uuid, String)> {
    if summary.get("kind").and_then(|v| v.as_str()) != Some("handoff") {
        return None;
    }
    let target: Uuid = summary
        .get("engine_session_id")
        .and_then(|v| v.as_str())?
        .parse()
        .ok()?;
    let work_ref = summary.get("ref").and_then(|v| v.as_str()).unwrap_or("");
    let text = if work_ref.is_empty() {
        "handoff posted".to_string()
    } else {
        format!("handoff posted on {work_ref}")
    };
    Some((target, text))
}

/// A `session.reported` event (WI-1520, WI-5058).
fn reported_change(summary: &serde_json::Value) -> Option<(Uuid, String)> {
    let target: Uuid = summary
        .get("engine_session_id")
        .and_then(|v| v.as_str())?
        .parse()
        .ok()?;
    let kind = summary.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let text = summary
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("reported");
    let line = if kind.is_empty() {
        format!("reported: {text}")
    } else {
        format!("reported ({kind}): {text}")
    };
    Some((target, line))
}

/// A `session.message` event (WI-5314): a session replied to the sender of an
/// earlier `session.input`. The line names the message cursor, so a waker
/// reads it with `session.messages(since=…)`; the body never reaches the ring.
fn reply_change(summary: &serde_json::Value) -> Option<(Uuid, String)> {
    let target: Uuid = summary
        .get("engine_session_id")
        .and_then(|v| v.as_str())?
        .parse()
        .ok()?;
    let cursor = summary.get("cursor").and_then(|v| v.as_str())?;
    let line = match summary.get("in_reply_to").and_then(|v| v.as_str()) {
        Some(input) if !input.is_empty() => format!("reply {cursor} to {input}"),
        _ => format!("reply {cursor}"),
    };
    Some((target, line))
}

/// A `ci.branch_concluded` event naming at least one engine session id
/// (WI-5058).
fn ci_branch_change(summary: &serde_json::Value) -> Option<(Uuid, String)> {
    let target = summary
        .get("sessions_notified")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str()?.parse::<Uuid>().ok())
                .next()
        })?;
    let state = summary
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("concluded");
    let subject = summary
        .get("work_item")
        .and_then(|v| v.as_str())
        .or_else(|| summary.get("branch").and_then(|v| v.as_str()))
        .unwrap_or("branch");
    Some((target, format!("CI {state} on {subject}")))
}

/// The change one bus event is, when it is one an overseer reads.
pub fn change_of(sequenced: &Sequenced) -> Option<SessionChange> {
    let mut escalation = None;
    let (session, kind, summary) = match &sequenced.event {
        ServerEvent::VogtChanged { kind, summary, .. } if kind == GRANT_REQUESTED_KIND => {
            let (target, text, esc) = grant_change(summary)?;
            escalation = Some(esc);
            (target, "escalated", text)
        }
        ServerEvent::VogtChanged { kind, summary, .. } if kind == WORK_COMMENTED_KIND => {
            let (target, text) = handoff_change(summary)?;
            (target, "handoff", text)
        }
        ServerEvent::VogtChanged { kind, summary, .. } if kind == SESSION_REPORTED_KIND => {
            let (target, text) = reported_change(summary)?;
            (target, "reported", text)
        }
        ServerEvent::VogtChanged { kind, summary, .. } if kind == SESSION_MESSAGE_KIND => {
            let (target, text) = reply_change(summary)?;
            (target, "reply", text)
        }
        ServerEvent::VogtChanged { kind, summary, .. } if kind == CI_BRANCH_CONCLUDED_KIND => {
            let (target, text) = ci_branch_change(summary)?;
            (target, "ci", text)
        }
        ServerEvent::Activity {
            id,
            state: ActivityState::AwaitingApproval,
            approval,
            ..
        } => {
            escalation = Some(approval_escalation(*id, approval.as_ref()));
            (*id, "approval", "activity approval".to_string())
        }
        ServerEvent::Activity { id, state, .. } => {
            let kind = match state {
                ActivityState::WaitingForInput => "ready",
                ActivityState::AwaitingApproval => "approval",
                ActivityState::Exited | ActivityState::Stopped => "exited",
                ActivityState::Errored => "errored",
                ActivityState::Running | ActivityState::Idle | ActivityState::Hibernated => {
                    return None
                }
            };
            (*id, kind, format!("activity {kind}"))
        }
        // An agent that finished its turn and rests at its prompt: `idle` is
        // not itself a change (a quiet mid-turn is not ready), so readiness is
        // its own event (WI-1519).
        ServerEvent::SessionReady { id } => (*id, "ready", "ready".to_string()),
        // An autopilot agent declared itself done (WI-1518): the change an
        // overseer waits for when a worker finishes its backlog.
        ServerEvent::SessionDone { id, .. } => (*id, "done", "done".to_string()),
        ServerEvent::SessionBlocked { id, blocked } => match blocked {
            Some(report) => {
                escalation = Some(blocked_escalation(report));
                (*id, "blocked", format!("blocked: {}", report.reason))
            }
            None => (*id, "unblocked", "unblocked".to_string()),
        },
        ServerEvent::SessionQuotaPaused {
            id,
            pause: Some(pause),
        } => (
            *id,
            "quota_paused",
            format!(
                "quota_paused ({}, resumes {})",
                pause.pool, pause.resumes_at
            ),
        ),
        ServerEvent::SessionQuotaPaused { pause: None, .. } => return None,
        ServerEvent::SessionHibernated { id, trigger } => {
            let why = match trigger {
                vogt_engine_contract::HibernateTrigger::Manual => "manual",
                vogt_engine_contract::HibernateTrigger::Idle => "idle",
                vogt_engine_contract::HibernateTrigger::Memory => "memory",
                vogt_engine_contract::HibernateTrigger::Shutdown => "shutdown",
                vogt_engine_contract::HibernateTrigger::Recovered => "recovered",
                vogt_engine_contract::HibernateTrigger::Budget => "budget",
                vogt_engine_contract::HibernateTrigger::Done => "done",
            };
            (*id, "hibernated", format!("hibernated ({why})"))
        }
        ServerEvent::SessionWoken { id } => (*id, "woken", "woken".to_string()),
        ServerEvent::SessionBudget { id, level, summary } => {
            (*id, "budget", format!("{level}: {summary}"))
        }
        ServerEvent::SessionKilled { id, exit_code } => (
            *id,
            "exited",
            match exit_code {
                Some(code) => format!("killed (exit {code})"),
                None => "killed".to_string(),
            },
        ),
        _ => return None,
    };
    Some(SessionChange {
        seq: sequenced.seq,
        at: sequenced.at.clone(),
        session,
        kind: kind.to_string(),
        summary: clip(&summary),
        escalation,
    })
}

/// `until` as a set, or the default overseer set when the caller named none.
pub fn parse_until(raw: Option<&str>) -> Result<HashSet<String>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_UNTIL.iter().map(|k| (*k).to_string()).collect());
    };
    let mut out = HashSet::new();
    for part in raw.split(',') {
        let kind = part.trim();
        if !KINDS.contains(&kind) {
            return Err(ApiError::BadRequest(format!(
                "until {kind:?} is not one of {}",
                KINDS.join(", ")
            )));
        }
        out.insert(kind.to_string());
    }
    Ok(out)
}

/// Session ids to keep, or every session when the caller named none.
fn parse_ids(raw: Option<&str>) -> Result<Option<HashSet<Uuid>>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mut out = HashSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.insert(Uuid::parse_str(part).map_err(|_| {
            ApiError::BadRequest(format!("ids contains {part:?}, which is not a session id"))
        })?);
    }
    Ok((!out.is_empty()).then_some(out))
}

fn matches(change: &SessionChange, ids: Option<&HashSet<Uuid>>, until: &HashSet<String>) -> bool {
    // `escalated` names no event of its own: it matches any change that
    // carries an escalation (WI-996 E1).
    ids.is_none_or(|ids| ids.contains(&change.session))
        && (until.contains(&change.kind)
            || (change.escalation.is_some() && until.contains("escalated")))
}

/// Changes published after `since`, filtered, oldest first.
pub fn changes(
    bus: &EventBus,
    since: u64,
    ids: Option<&str>,
    limit: Option<usize>,
) -> Result<SessionChanges> {
    let ids = parse_ids(ids)?;
    let limit = limit.unwrap_or(100).clamp(1, MAX_LIMIT);
    let (replay, truncated, head) = bus.since(since);
    let mut out = Vec::new();
    for sequenced in &replay {
        if out.len() == limit {
            break;
        }
        if let Some(change) =
            change_of(sequenced).filter(|c| matches(c, ids.as_ref(), &all_kinds()))
        {
            out.push(change);
        }
    }
    // A page the limit cut short resumes at its last row. Otherwise the cursor
    // is the head `since` saw, not one read afterwards: an event published
    // between the two would be skipped by the next read forever.
    let cut = replay.len() > out.len();
    let next_cursor = if cut {
        out.last().map(|c| c.seq).unwrap_or(head)
    } else {
        head
    };
    Ok(SessionChanges {
        changes: out,
        next_cursor,
        truncated,
    })
}

fn all_kinds() -> HashSet<String> {
    KINDS.iter().map(|k| (*k).to_string()).collect()
}

/// Block until a matching change lands after `cursor`, or the timeout passes.
///
/// Subscribes before reading the ring, the same order as `/wait`, so a change
/// published between the two is caught on the live stream and deduped by seq.
pub async fn wait_any(
    bus: &EventBus,
    ids: Option<&str>,
    until: &HashSet<String>,
    cursor: u64,
    timeout: Duration,
) -> Result<SessionWaitAny> {
    if timeout > MAX_WAIT {
        return Err(ApiError::BadRequest(format!(
            "timeout_s is at most {}",
            MAX_WAIT.as_secs()
        )));
    }
    let ids = parse_ids(ids)?;
    let mut rx = bus.subscribe_seq();
    // A cursor past the head belongs to a process that has since restarted
    // (the sequence begins again at 1). Treating it as current would filter
    // every new event out; treat it as the start instead.
    let cursor = if cursor > bus.head() { 0 } else { cursor };
    let (replay, _, _) = bus.since(cursor);
    if let Some(change) = replay
        .iter()
        .filter_map(change_of)
        .find(|c| matches(c, ids.as_ref(), until))
    {
        return Ok(SessionWaitAny {
            outcome: "changed".to_string(),
            next_cursor: change.seq,
            change: Some(change),
        });
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => {
                return Ok(SessionWaitAny {
                    outcome: "timeout".to_string(),
                    change: None,
                    next_cursor: bus.head(),
                });
            }
            Ok(Err(RecvError::Closed)) => {
                return Err(ApiError::Internal("the event bus closed".into()));
            }
            // Missed events: the ring still has them, unless the cursor fell
            // off it, which the next read reports as truncated.
            Ok(Err(RecvError::Lagged(skipped))) => {
                bus.note_lag("session-wait-any", skipped);
                let (replay, _, _) = bus.since(cursor);
                if let Some(change) = replay
                    .iter()
                    .filter_map(change_of)
                    .find(|c| matches(c, ids.as_ref(), until))
                {
                    return Ok(SessionWaitAny {
                        outcome: "changed".to_string(),
                        next_cursor: change.seq,
                        change: Some(change),
                    });
                }
            }
            Ok(Ok(sequenced)) => {
                if sequenced.seq <= cursor {
                    continue;
                }
                if let Some(change) =
                    change_of(&sequenced).filter(|c| matches(c, ids.as_ref(), until))
                {
                    return Ok(SessionWaitAny {
                        outcome: "changed".to_string(),
                        next_cursor: change.seq,
                        change: Some(change),
                    });
                }
            }
        }
    }
}

/// Replay events after a `Last-Event-ID`, then the live sequenced stream,
/// deduped by seq. Used by the server-wide SSE stream: the payload stays the
/// raw event, and the sequence rides on the SSE `id`.
pub fn replay_then_live(
    bus: &EventBus,
    last_event_id: Option<u64>,
) -> (
    Vec<Sequenced>,
    bool,
    tokio::sync::broadcast::Receiver<Sequenced>,
) {
    let rx = bus.subscribe_seq();
    let (replay, truncated, _) =
        last_event_id
            .map(|seq| bus.since(seq))
            .unwrap_or((vec![], false, 0));
    (replay, truncated, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vogt_engine_contract::{BlockedReport, DoneSource};

    fn activity(state: ActivityState) -> ServerEvent {
        ServerEvent::Activity {
            id: Uuid::nil(),
            state,
            activity_changed_at: String::new(),
            approval: None,
            turn_started_at: None,
        }
    }

    #[test]
    fn activity_states_map_to_overseer_kinds_and_the_rest_are_dropped() {
        let bus = EventBus::new(16);
        for state in [
            ActivityState::WaitingForInput,
            ActivityState::AwaitingApproval,
            ActivityState::Exited,
            ActivityState::Stopped,
            ActivityState::Errored,
            ActivityState::Running,
            ActivityState::Idle,
            ActivityState::Hibernated,
        ] {
            bus.publish(activity(state));
        }
        let got = changes(&bus, 0, None, None).unwrap();
        assert_eq!(
            got.changes
                .iter()
                .map(|c| c.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["ready", "approval", "exited", "exited", "errored"]
        );
        assert!(!got.truncated);
        assert_eq!(got.next_cursor, 5);
    }

    #[test]
    fn blocked_hibernate_and_kill_map_and_a_long_reason_is_clipped() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(7);
        bus.publish(ServerEvent::SessionBlocked {
            id,
            blocked: Some(BlockedReport {
                reason: "x".repeat(200),
                items: vec![],
                since: String::new(),
                ..Default::default()
            }),
        });
        bus.publish(ServerEvent::SessionBlocked { id, blocked: None });
        bus.publish(ServerEvent::SessionWoken { id });
        bus.publish(ServerEvent::SessionKilled {
            id,
            exit_code: Some(9),
        });
        let got = changes(&bus, 0, None, None).unwrap();
        assert_eq!(
            got.changes
                .iter()
                .map(|c| c.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["blocked", "unblocked", "woken", "exited"]
        );
        assert_eq!(got.changes[0].summary.chars().count(), 120);
        assert!(got.changes[0].summary.ends_with('…'));
        assert_eq!(got.changes[3].summary, "killed (exit 9)");
    }

    #[test]
    fn a_declared_done_is_a_done_change_and_an_overseer_waits_for_it_by_default() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(9);
        bus.publish(ServerEvent::SessionDone {
            id,
            at: "2026-10-17T00:00:00Z".into(),
            source: DoneSource::Marker,
        });
        let got = changes(&bus, 0, None, None).unwrap();
        assert_eq!(got.changes.len(), 1);
        assert_eq!(got.changes[0].kind, "done");
        assert_eq!(got.changes[0].session, id);
        assert!(parse_until(None).unwrap().contains("done"));
        assert!(parse_until(Some("done")).unwrap().contains("done"));
    }

    #[test]
    fn ids_filter_and_limit_and_an_empty_read_advances_to_the_head() {
        let bus = EventBus::new(16);
        let mine = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        bus.publish(ServerEvent::SessionWoken { id: other });
        bus.publish(ServerEvent::SessionWoken { id: mine });
        bus.publish(ServerEvent::SessionWoken { id: mine });
        let got = changes(&bus, 0, Some(&mine.to_string()), Some(1)).unwrap();
        assert_eq!(got.changes.len(), 1);
        assert_eq!(got.changes[0].seq, 2);
        assert_eq!(got.next_cursor, 2);
        let none = changes(&bus, 3, None, None).unwrap();
        assert!(none.changes.is_empty());
        assert_eq!(none.next_cursor, 3);
    }

    #[test]
    fn until_rejects_an_unknown_kind_and_ids_reject_a_bad_uuid() {
        assert!(parse_until(Some("ready,nope")).is_err());
        assert!(parse_until(None).unwrap().contains("ready"));
        let bus = EventBus::new(8);
        assert!(changes(&bus, 0, Some("not-a-uuid"), None).is_err());
    }

    #[tokio::test]
    async fn wait_any_returns_a_buffered_change_then_blocks_then_times_out() {
        let bus = EventBus::new(16);
        bus.publish(activity(ActivityState::WaitingForInput));
        let until = parse_until(Some("ready")).unwrap();
        let hit = wait_any(&bus, None, &until, 0, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(hit.outcome, "changed");
        assert_eq!(hit.change.unwrap().seq, 1);

        let bus2 = bus.clone();
        let pending = tokio::spawn(async move {
            let until = parse_until(Some("exited")).unwrap();
            wait_any(&bus2, None, &until, 1, Duration::from_secs(5)).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        bus.publish(activity(ActivityState::Exited));
        let hit = pending.await.unwrap().unwrap();
        assert_eq!(hit.outcome, "changed");
        assert_eq!(hit.change.unwrap().kind, "exited");

        let timed = wait_any(&bus, None, &until, bus.head(), Duration::from_millis(20))
            .await
            .unwrap();
        assert_eq!(timed.outcome, "timeout");
        assert!(timed.change.is_none());

        let too_long = wait_any(&bus, None, &until, 0, Duration::from_secs(601)).await;
        assert!(too_long.is_err());
    }

    #[tokio::test]
    async fn a_cursor_at_the_head_does_not_replay_what_is_already_there() {
        let bus = EventBus::new(16);
        bus.publish(activity(ActivityState::AwaitingApproval));
        let until = all_kinds();
        let head = bus.head();
        let timed = wait_any(&bus, None, &until, head, Duration::from_millis(30))
            .await
            .unwrap();
        assert_eq!(timed.outcome, "timeout");
        assert!(timed.change.is_none());
        assert_eq!(timed.next_cursor, head);
    }

    #[test]
    fn escalated_matches_blocked_reports_dialogs_and_grant_requests_with_their_payload() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(7);
        bus.publish(activity(ActivityState::WaitingForInput));
        bus.publish(ServerEvent::SessionBlocked {
            id,
            blocked: Some(BlockedReport {
                reason: " gh pr merge denied ".to_string(),
                needs: EscalationNeeds::Overseer,
                boundary: EscalationBoundary::DeniedAction,
                key: "k1".to_string(),
                ..Default::default()
            }),
        });
        bus.publish(activity(ActivityState::AwaitingApproval));
        bus.publish(ServerEvent::VogtChanged {
            kind: GRANT_REQUESTED_KIND.to_string(),
            entity_kind: "session".to_string(),
            entity_id: "ses_1".to_string(),
            seq: 1,
            summary: serde_json::json!({"target": id.to_string(), "var": "GH_TOKEN", "grant_id": "grt_1"}),
        });
        // Another core event, and a grant request naming no session, are not changes.
        bus.publish(ServerEvent::VogtChanged {
            kind: "work.transitioned".to_string(),
            entity_kind: "work".to_string(),
            entity_id: "wrk_1".to_string(),
            seq: 2,
            summary: serde_json::Value::Null,
        });
        bus.publish(ServerEvent::VogtChanged {
            kind: GRANT_REQUESTED_KIND.to_string(),
            entity_kind: "session".to_string(),
            entity_id: "ses_2".to_string(),
            seq: 3,
            summary: serde_json::json!({"var": "X"}),
        });

        let until = parse_until(Some("escalated")).unwrap();
        let replay = bus.since(0).0;
        let got: Vec<SessionChange> = replay
            .iter()
            .filter_map(change_of)
            .filter(|c| matches(c, None, &until))
            .collect();
        assert_eq!(
            got.iter().map(|c| c.kind.as_str()).collect::<Vec<_>>(),
            ["blocked", "approval", "escalated"]
        );

        let blocked = got[0].escalation.as_ref().unwrap();
        assert_eq!(blocked.needs, EscalationNeeds::Overseer);
        assert_eq!(blocked.boundary, EscalationBoundary::DeniedAction);
        assert_eq!(blocked.ask, "gh pr merge denied");
        assert_eq!(blocked.key, "k1");
        assert_eq!(blocked.resolve, ["do", "lift_hold"]);

        // The dialog key is the WI-983 refusal's: sha256(question)[:16].
        let dialog = got[1].escalation.as_ref().unwrap();
        assert_eq!(dialog.boundary, EscalationBoundary::PermissionPrompt);
        assert_eq!(dialog.needs, EscalationNeeds::Person);
        assert_eq!(
            dialog.key,
            format!("{}:permission_prompt:e3b0c44298fc1c14", Uuid::nil())
        );
        assert_eq!(dialog.resolve, ["answer"]);

        assert_eq!(got[2].session, id);
        let grant = got[2].escalation.as_ref().unwrap();
        assert_eq!(grant.boundary, EscalationBoundary::Credential);
        assert_eq!(grant.ask, "asks for GH_TOKEN");
        assert_eq!(grant.key, format!("{id}:credential:grant:grt_1"));
        assert_eq!(grant.resolve, ["grant"]);

        // The default set is unchanged: a grant request is not in it.
        let default = parse_until(None).unwrap();
        assert!(!default.contains("escalated"));
        assert!(!matches(&got[2], None, &default));
    }

    #[tokio::test]
    async fn wait_any_until_escalated_wakes_on_a_grant_request() {
        let bus = std::sync::Arc::new(EventBus::new(16));
        let until = parse_until(Some("escalated")).unwrap();
        let id = Uuid::from_u128(9);
        let bus2 = bus.clone();
        let waiter =
            tokio::spawn(
                async move { wait_any(&bus2, None, &until, 0, Duration::from_secs(5)).await },
            );
        tokio::time::sleep(Duration::from_millis(20)).await;
        bus.publish(activity(ActivityState::WaitingForInput));
        bus.publish(ServerEvent::VogtChanged {
            kind: GRANT_REQUESTED_KIND.to_string(),
            entity_kind: "session".to_string(),
            entity_id: "ses_9".to_string(),
            seq: 4,
            summary: serde_json::json!({"target": id.to_string(), "grant_id": "grt_9"}),
        });
        let hit = waiter.await.unwrap().unwrap();
        assert_eq!(hit.outcome, "changed");
        let change = hit.change.unwrap();
        assert_eq!(change.kind, "escalated");
        assert_eq!(change.escalation.unwrap().ask, "asks for a grant");
    }

    #[test]
    fn quota_paused_handoff_reported_and_ci_events_map_to_changes() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(42);
        bus.publish(ServerEvent::SessionQuotaPaused {
            id,
            pause: Some(vogt_engine_contract::QuotaPause {
                message: "Individual quota reached".into(),
                pool: "agy".into(),
                resumes_at: "2026-12-01T03:00:00Z".into(),
                since: "2026-12-01T02:00:00Z".into(),
            }),
        });
        // Clearing a quota pause is not a change.
        bus.publish(ServerEvent::SessionQuotaPaused { id, pause: None });
        // Plain note comments are ignored; handoff comments become `handoff`.
        bus.publish(ServerEvent::VogtChanged {
            kind: WORK_COMMENTED_KIND.into(),
            entity_kind: "comment".into(),
            entity_id: "cmt_note".into(),
            seq: 1,
            summary: serde_json::json!({"ref": "WI-5058", "comment_id": "cmt_note"}),
        });
        bus.publish(ServerEvent::VogtChanged {
            kind: WORK_COMMENTED_KIND.into(),
            entity_kind: "comment".into(),
            entity_id: "cmt_ho".into(),
            seq: 2,
            summary: serde_json::json!({
                "ref": "WI-5058",
                "comment_id": "cmt_ho",
                "kind": "handoff",
                "session": "ses_1",
                "engine_session_id": id.to_string(),
            }),
        });
        bus.publish(ServerEvent::VogtChanged {
            kind: SESSION_REPORTED_KIND.into(),
            entity_kind: "session_report".into(),
            entity_id: "rpt_1".into(),
            seq: 3,
            summary: serde_json::json!({
                "kind": "done",
                "engine_session_id": id.to_string(),
                "summary": "all tests green",
            }),
        });
        bus.publish(ServerEvent::VogtChanged {
            kind: CI_BRANCH_CONCLUDED_KIND.into(),
            entity_kind: "work_item_branch".into(),
            entity_id: "WI-5058:wi-5058@abc:passed".into(),
            seq: 4,
            summary: serde_json::json!({
                "work_item": "WI-5058",
                "branch": "wi-5058",
                "state": "passed",
                "sessions_notified": [id.to_string()],
            }),
        });
        let got = changes(&bus, 0, None, None).unwrap();
        assert_eq!(
            got.changes
                .iter()
                .map(|c| c.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["quota_paused", "handoff", "reported", "ci"]
        );
        assert!(got.changes[0].summary.contains("agy"));
        assert!(got.changes[1].summary.contains("WI-5058"));
        assert!(got.changes[2].summary.contains("all tests green"));
        assert!(got.changes[3].summary.contains("CI passed on WI-5058"));
        let default = parse_until(None).unwrap();
        assert!(default.contains("quota_paused"));
        assert!(default.contains("handoff"));
        assert!(default.contains("ci"));
    }

    fn message_event(id: Uuid, seq: i64) -> ServerEvent {
        ServerEvent::VogtChanged {
            kind: SESSION_MESSAGE_KIND.into(),
            entity_kind: "session".into(),
            entity_id: "ses_1".into(),
            seq,
            summary: serde_json::json!({
                "engine_session_id": id.to_string(),
                "message_id": "smg_1",
                "cursor": "m7",
                "addressee_actor_id": "act_sender",
                "in_reply_to": "sin_1",
            }),
        }
    }

    #[test]
    fn a_session_message_event_is_a_reply_change_with_its_cursor() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(43);
        bus.publish(message_event(id, 1));
        let got = changes(&bus, 0, None, None).unwrap();
        assert_eq!(got.changes.len(), 1, "{got:?}");
        let change = &got.changes[0];
        assert_eq!(change.kind, "reply");
        assert_eq!(change.session, id);
        assert_eq!(change.summary, "reply m7 to sin_1");
        assert!(change.escalation.is_none());
        // The change line names ids only: the summary has no body to leak,
        // and the line carries nothing beyond the cursor and the input id.
        let line = serde_json::to_string(change).unwrap();
        assert!(!line.contains("body"), "{line}");
        assert!(!line.contains("act_sender"), "{line}");
        assert!(parse_until(None).unwrap().contains("reply"));
        assert!(parse_until(Some("reply")).is_ok());
    }

    #[test]
    fn a_session_message_with_no_cursor_or_target_is_not_a_change() {
        let bus = EventBus::new(16);
        bus.publish(ServerEvent::VogtChanged {
            kind: SESSION_MESSAGE_KIND.into(),
            entity_kind: "session".into(),
            entity_id: "ses_1".into(),
            seq: 1,
            summary: serde_json::json!({"engine_session_id": Uuid::from_u128(1).to_string()}),
        });
        bus.publish(ServerEvent::VogtChanged {
            kind: SESSION_MESSAGE_KIND.into(),
            entity_kind: "session".into(),
            entity_id: "ses_1".into(),
            seq: 2,
            summary: serde_json::json!({"cursor": "m1"}),
        });
        assert!(changes(&bus, 0, None, None).unwrap().changes.is_empty());
    }

    #[tokio::test]
    async fn wait_any_wakes_on_a_reply() {
        let bus = EventBus::new(16);
        let id = Uuid::from_u128(44);
        let until = parse_until(Some("reply")).unwrap();
        let bus2 = bus.clone();
        let ids = id.to_string();
        let waiter = tokio::spawn(async move {
            wait_any(&bus2, Some(&ids), &until, 0, Duration::from_secs(5)).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // A ready is not what was asked for, and another session's reply is
        // not this session's.
        bus.publish(ServerEvent::SessionReady { id });
        bus.publish(message_event(Uuid::from_u128(45), 2));
        bus.publish(message_event(id, 3));
        let hit = waiter.await.unwrap().unwrap();
        assert_eq!(hit.outcome, "changed");
        let change = hit.change.unwrap();
        assert_eq!(change.kind, "reply");
        assert!(change.summary.contains("m7"));
    }
}
