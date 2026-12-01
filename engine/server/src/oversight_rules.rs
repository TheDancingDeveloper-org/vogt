//! Mechanical oversight reactions that run in the engine without an LLM turn
//! (WI-5058).
//!
//! Two reactions are configurable:
//!
//! - **Dismiss known benign dialogs** (`dismiss_benign_dialogs`): automatically
//!   accepts startup gates (`folder-trust`, `external-imports`) on supervised
//!   or worker sessions so oversight does not wake for a routine trust gate.
//!   Any dialog that requires a person (`permission`, `read-outside-cwd`) or
//!   asks an open question (`question`) is strictly refused here and at config
//!   load — it can never be configured as benign.
//! - **Remove a finished worker after handoff**
//!   (`remove_finished_after_handoff`): once a supervised worker has BOTH
//!   posted a `handoff` comment AND finished (`done` / `AUTOPILOT: DONE` or
//!   `exited`), removes the session after a grace delay (`remove_finished_delay`)
//!   without waking oversight to call `session_remove`. Never removes an
//!   oversight session, a pinned (`keep_awake`) session, an unsupervised
//!   session, or a blocked / quota-paused / approval-waiting session.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Serialize;
use uuid::Uuid;
use vogt_engine_contract::{ActivityState, SessionRole};

use crate::{
    approval::{self, Detected, MenuOption},
    error::{ApiError, Result},
    metrics::metrics,
    person_gate,
    pty::Session,
    sessions::SessionRegistry,
};

/// Dialog kinds that may be configured for automatic dismissal without an LLM
/// turn. Every entry here is a startup gate; `person_gate::needs_person`
/// kinds (`permission`, `read-outside-cwd`) and `question` are never allowed.
pub const BENIGN_DIALOG_KINDS: &[&str] = &["folder-trust", "external-imports"];

/// Default grace period between a worker finishing with a handoff and automatic
/// removal.
pub const DEFAULT_REMOVE_FINISHED_DELAY: Duration = Duration::from_secs(30);

/// Maximum automatic dismissal attempts per `(session_id, question)` so a
/// stuck dialog falls through to oversight instead of looping.
const MAX_DISMISS_ATTEMPTS: u32 = 2;

/// Configured mechanical oversight reactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesPolicy {
    /// Remove a supervised worker automatically once it has posted a handoff
    /// AND reached `done` or `exited`. Default: `false` (opt-in).
    pub remove_finished_after_handoff: bool,
    /// Grace delay after both handoff and finish have been observed before
    /// removing the worker. Default: 30s.
    pub remove_finished_delay: Duration,
    /// Benign dialog kinds (`folder-trust`, `external-imports`) to accept
    /// automatically without an LLM turn. Default: empty (opt-in).
    pub dismiss_benign_dialogs: Vec<String>,
}

impl Default for RulesPolicy {
    fn default() -> Self {
        Self {
            remove_finished_after_handoff: false,
            remove_finished_delay: DEFAULT_REMOVE_FINISHED_DELAY,
            dismiss_benign_dialogs: Vec::new(),
        }
    }
}

impl RulesPolicy {
    pub fn should_dismiss_dialog(&self, kind: &str) -> bool {
        !person_gate::needs_person(kind)
            && BENIGN_DIALOG_KINDS.contains(&kind)
            && self.dismiss_benign_dialogs.iter().any(|k| k == kind)
    }

    pub fn status(&self) -> RulesStatus {
        RulesStatus {
            remove_finished_after_handoff: self.remove_finished_after_handoff,
            remove_finished_delay_secs: self.remove_finished_delay.as_secs(),
            dismiss_benign_dialogs: self.dismiss_benign_dialogs.clone(),
        }
    }
}

/// Wire snapshot of configured mechanical rules for `GET /api/status`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RulesStatus {
    pub remove_finished_after_handoff: bool,
    pub remove_finished_delay_secs: u64,
    pub dismiss_benign_dialogs: Vec<String>,
}

/// Validate and deduplicate a list of benign dialog kinds for configuration.
/// Refuses any permission/person-gated kind or unknown value.
pub fn normalize_benign_dialogs(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in raw {
        let kind = entry.trim();
        if kind.is_empty() || kind.eq_ignore_ascii_case("none") {
            continue;
        }
        if person_gate::needs_person(kind) || !BENIGN_DIALOG_KINDS.contains(&kind) {
            return Err(ApiError::Config(format!(
                "dismiss_benign_dialogs {kind:?} is not a benign dialog kind (allowed: {})",
                BENIGN_DIALOG_KINDS.join(", ")
            )));
        }
        if !out.iter().any(|k| k == kind) {
            out.push(kind.to_string());
        }
    }
    Ok(out)
}

/// Pick the affirmative menu option for a known benign startup gate.
/// Always returns `None` for any dialog that needs a person or is not in
/// [`BENIGN_DIALOG_KINDS`].
pub fn pick_benign_option(dialog: &Detected) -> Option<&MenuOption> {
    if person_gate::needs_person(dialog.kind) || !BENIGN_DIALOG_KINDS.contains(&dialog.kind) {
        return None;
    }
    let is_negative = |label: &str| {
        let lower = label.trim().to_ascii_lowercase();
        lower.starts_with("no")
            || lower.starts_with("quit")
            || lower.starts_with("exit")
            || lower.starts_with("cancel")
            || lower.contains("disable")
            || lower.contains("restricted")
    };
    match dialog.kind {
        "folder-trust" => dialog
            .options
            .iter()
            .find(|o| {
                let lower = o.label.trim().to_ascii_lowercase();
                !is_negative(&lower) && (lower.starts_with("yes") || lower.contains("trust"))
            })
            .or_else(|| {
                dialog
                    .options
                    .iter()
                    .find(|o| o.number == 1 && !is_negative(&o.label))
            }),
        "external-imports" => dialog
            .options
            .iter()
            .find(|o| {
                let lower = o.label.trim().to_ascii_lowercase();
                !is_negative(&lower) && (lower.starts_with("yes") || lower.contains("allow"))
            })
            .or_else(|| {
                dialog
                    .options
                    .iter()
                    .find(|o| o.number == 1 && !is_negative(&o.label))
            }),
        _ => None,
    }
}

/// Bounds automatic dismissal attempts per `(session, question)` so a dialog
/// that fails to clear falls through to oversight instead of looping.
#[derive(Debug, Default)]
pub struct DismissTracker {
    attempts: HashMap<(Uuid, String), u32>,
}

impl DismissTracker {
    /// Record an attempt and return `true` while under [`MAX_DISMISS_ATTEMPTS`].
    pub fn record_attempt(&mut self, session: Uuid, question: &str) -> bool {
        let key = (session, question.trim().to_string());
        let count = self.attempts.entry(key).or_insert(0);
        if *count >= MAX_DISMISS_ATTEMPTS {
            return false;
        }
        *count += 1;
        true
    }

    /// Forget tracking for a removed/exited session.
    pub fn forget(&mut self, session: Uuid) {
        self.attempts.retain(|(id, _), _| *id != session);
    }
}

/// Attempt to dismiss a known benign dialog on `session` without an LLM turn.
///
/// Returns `true` when the dialog matched a configured benign rule and keys
/// were sent (so the caller should suppress waking oversight for this dialog).
/// Returns `false` when no benign rule applied, the dialog requires a person,
/// retries were exhausted, or writing failed (letting normal escalation run).
pub async fn try_dismiss_benign_dialog(
    session: &Arc<Session>,
    rules: &RulesPolicy,
    tracker: &mut DismissTracker,
) -> bool {
    if rules.dismiss_benign_dialogs.is_empty() || !session.is_alive() {
        return false;
    }
    let reading = Arc::clone(session);
    let dialog = tokio::task::spawn_blocking(move || reading.current_dialog())
        .await
        .ok()
        .flatten();
    let Some(dialog) = dialog else {
        return false;
    };
    if !rules.should_dismiss_dialog(dialog.kind) {
        return false;
    }
    let Some(chosen) = pick_benign_option(&dialog).cloned() else {
        metrics()
            .oversight_rule_actions
            .inc(&[("rule", "dismiss_benign_dialog"), ("outcome", "skipped")]);
        return false;
    };
    if !tracker.record_attempt(session.id, &dialog.question) {
        metrics()
            .oversight_rule_actions
            .inc(&[("rule", "dismiss_benign_dialog"), ("outcome", "skipped")]);
        tracing::warn!(
            session = %session.id,
            kind = dialog.kind,
            "benign dialog still open after max auto-dismiss attempts; escalating to oversight"
        );
        return false;
    }
    let Some(keys) = approval::keys_to_choose(&dialog.options, chosen.number, dialog.horizontal)
    else {
        metrics()
            .oversight_rule_actions
            .inc(&[("rule", "dismiss_benign_dialog"), ("outcome", "skipped")]);
        return false;
    };
    for key in keys.split_inclusive(['A', 'B', 'C', 'D', '\r']) {
        if let Err(e) = session.write_input(key.as_bytes()) {
            metrics()
                .oversight_rule_actions
                .inc(&[("rule", "dismiss_benign_dialog"), ("outcome", "error")]);
            tracing::warn!(
                session = %session.id,
                kind = dialog.kind,
                error = %e,
                "could not send auto-dismiss keystrokes for benign dialog"
            );
            return false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    session.note_addressed(true);
    metrics()
        .oversight_rule_actions
        .inc(&[("rule", "dismiss_benign_dialog"), ("outcome", "ok")]);
    tracing::info!(
        target: "vogt::audit",
        event = "oversight.rule.dismiss_dialog",
        session_id = %session.id,
        kind = dialog.kind,
        question = %dialog.question,
        option = chosen.number,
        label = %chosen.label,
        "mechanical rule dismissed a benign startup dialog without an LLM turn"
    );
    true
}

#[derive(Debug, Default)]
struct WorkerFinish {
    handoff_seen: bool,
    finished_seen: bool,
    ready_at: Option<Instant>,
}

/// Pure, clock-driven tracker for the `remove_finished_after_handoff` rule.
///
/// A worker becomes eligible for removal only after BOTH a handoff comment AND
/// a finish signal (`done` or `exited`) have been observed (in either order),
/// and after `delay` has passed since the second signal arrived.
#[derive(Debug, Default)]
pub struct FinishedTracker {
    workers: HashMap<Uuid, WorkerFinish>,
    /// Sessions removed by the rule itself so their synthetic kill/exited
    /// event does not wake oversight redundantly.
    rule_removed: HashSet<Uuid>,
}

impl FinishedTracker {
    pub fn note_handoff(&mut self, worker: Uuid, now: Instant) {
        let entry = self.workers.entry(worker).or_default();
        entry.handoff_seen = true;
        if entry.finished_seen && entry.ready_at.is_none() {
            entry.ready_at = Some(now);
        }
    }

    pub fn note_finished(&mut self, worker: Uuid, now: Instant) {
        let entry = self.workers.entry(worker).or_default();
        entry.finished_seen = true;
        if entry.handoff_seen && entry.ready_at.is_none() {
            entry.ready_at = Some(now);
        }
    }

    pub fn forget(&mut self, worker: Uuid) {
        self.workers.remove(&worker);
    }

    /// Workers whose handoff+finish grace delay has elapsed. Removes them from
    /// the pending map so each worker is returned once.
    pub fn due(&mut self, now: Instant, delay: Duration) -> Vec<Uuid> {
        let ready: Vec<Uuid> = self
            .workers
            .iter()
            .filter_map(|(id, state)| {
                let at = state.ready_at?;
                (now.duration_since(at) >= delay).then_some(*id)
            })
            .collect();
        for id in &ready {
            self.workers.remove(id);
        }
        ready
    }

    /// Record that the mechanical rule just removed `worker`.
    pub fn mark_rule_removed(&mut self, worker: Uuid) {
        self.workers.remove(&worker);
        self.rule_removed.insert(worker);
    }

    /// True when `worker` was removed by the mechanical rule itself.
    pub fn was_rule_removed(&self, worker: Uuid) -> bool {
        self.rule_removed.contains(&worker)
    }

    /// Bound memory if many sessions are removed over a long process lifetime.
    pub fn prune_rule_removed(&mut self, live: &SessionRegistry) {
        if self.rule_removed.len() > 256 {
            self.rule_removed.retain(|id| live.get(*id).is_ok());
        }
    }
}

/// Whether a live session is safe to remove mechanically after handoff.
///
/// Never removes an oversight session, a pinned (`keep_awake`) session, an
/// unsupervised session, or one that is blocked, quota-paused, or waiting on
/// an approval dialog.
pub fn eligible_for_auto_remove(session: &Session) -> bool {
    session.role() == SessionRole::Worker
        && session.supervisor().is_some()
        && !session.keep_awake()
        && session.blocked().is_none()
        && session.quota_pause().is_none()
        && session.activity() != ActivityState::AwaitingApproval
}

/// Remove a finished worker that passed [`FinishedTracker::due`]. Returns
/// `true` when the session was removed.
pub fn execute_auto_remove(
    registry: &SessionRegistry,
    tracker: &mut FinishedTracker,
    worker_id: Uuid,
) -> bool {
    let Ok(session) = registry.get(worker_id) else {
        return false;
    };
    if !eligible_for_auto_remove(&session) {
        metrics()
            .oversight_rule_actions
            .inc(&[("rule", "remove_finished_worker"), ("outcome", "skipped")]);
        return false;
    }
    let supervisor = session.supervisor();
    let work_item = session.work_item();
    // Mark before `remove` so the synchronous `SessionKilled` event emitted by
    // `remove` is already recognised as rule-initiated.
    tracker.mark_rule_removed(worker_id);
    match registry.remove(worker_id) {
        Ok(()) => {
            metrics()
                .oversight_rule_actions
                .inc(&[("rule", "remove_finished_worker"), ("outcome", "ok")]);
            tracing::info!(
                target: "vogt::audit",
                event = "oversight.rule.remove_finished",
                session_id = %worker_id,
                supervisor = ?supervisor,
                work_item = ?work_item,
                "mechanical rule removed a finished worker after handoff without an LLM turn"
            );
            true
        }
        Err(e) => {
            metrics()
                .oversight_rule_actions
                .inc(&[("rule", "remove_finished_worker"), ("outcome", "error")]);
            tracing::warn!(
                session = %worker_id,
                error = %e,
                "mechanical rule could not remove finished worker"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(kind: &'static str, options: &[(&str, bool)]) -> Detected {
        Detected {
            question: "test question?".into(),
            command_excerpt: String::new(),
            deadline_seconds: None,
            kind,
            options: options
                .iter()
                .enumerate()
                .map(|(i, (label, selected))| MenuOption {
                    number: (i + 1) as u32,
                    label: (*label).to_string(),
                    selected: *selected,
                })
                .collect(),
            horizontal: false,
        }
    }

    #[test]
    fn benign_dialog_config_allows_startup_gates_and_refuses_permission_prompts() {
        assert_eq!(
            normalize_benign_dialogs(&[
                " folder-trust ".into(),
                "folder-trust".into(),
                "external-imports".into(),
            ])
            .unwrap(),
            vec!["folder-trust".to_string(), "external-imports".to_string()]
        );
        assert_eq!(
            normalize_benign_dialogs(&["none".into()]).unwrap(),
            Vec::<String>::new()
        );
        for forbidden in ["permission", "read-outside-cwd", "question", "unknown"] {
            assert!(
                normalize_benign_dialogs(&[forbidden.into()]).is_err(),
                "{forbidden} must be refused"
            );
        }
    }

    #[test]
    fn benign_option_picker_handles_startup_gates_and_never_picks_permission_prompts() {
        let claude_trust = dialog(
            "folder-trust",
            &[("Yes, I trust this folder", true), ("No, exit", false)],
        );
        assert_eq!(pick_benign_option(&claude_trust).unwrap().number, 1);

        let codex_trust = dialog(
            "folder-trust",
            &[("Trust and continue", true), ("Open restricted", false)],
        );
        assert_eq!(pick_benign_option(&codex_trust).unwrap().number, 1);

        let imports = dialog(
            "external-imports",
            &[
                ("Yes, allow external imports", false),
                ("No, disable external imports", true),
            ],
        );
        assert_eq!(pick_benign_option(&imports).unwrap().number, 1);

        let perm = dialog("permission", &[("Yes", true), ("No", false)]);
        assert!(pick_benign_option(&perm).is_none());

        let outside = dialog("read-outside-cwd", &[("Yes", true), ("No", false)]);
        assert!(pick_benign_option(&outside).is_none());
    }

    #[test]
    fn dismiss_tracker_caps_attempts_per_question() {
        let mut tracker = DismissTracker::default();
        let id = Uuid::new_v4();
        assert!(tracker.record_attempt(id, "Trust this folder?"));
        assert!(tracker.record_attempt(id, "Trust this folder?"));
        assert!(!tracker.record_attempt(id, "Trust this folder?"));
        // A different question gets its own budget.
        assert!(tracker.record_attempt(id, "Allow external CLAUDE.md imports?"));
        tracker.forget(id);
        assert!(tracker.record_attempt(id, "Trust this folder?"));
    }

    #[test]
    fn finished_tracker_requires_both_handoff_and_finish_in_either_order() {
        let mut tracker = FinishedTracker::default();
        let w1 = Uuid::new_v4();
        let w2 = Uuid::new_v4();
        let w3 = Uuid::new_v4();
        let t0 = Instant::now();
        let delay = Duration::from_secs(30);

        // w1: handoff first, then finished
        tracker.note_handoff(w1, t0);
        assert!(tracker.due(t0 + delay * 2, delay).is_empty());
        // w2: finished first, then handoff
        tracker.note_finished(w2, t0);
        assert!(tracker.due(t0 + delay * 2, delay).is_empty());
        // w3: only finished, never handed off -> never due
        tracker.note_finished(w3, t0);
        assert!(tracker.due(t0 + delay * 2, delay).is_empty());

        // Now complete both w1 (at t0+10) and w2 (at t0+15).
        tracker.note_finished(w1, t0 + Duration::from_secs(10));
        tracker.note_handoff(w2, t0 + Duration::from_secs(15));

        // Before delay elapses
        assert!(tracker.due(t0 + Duration::from_secs(39), delay).is_empty());
        // At t0 + 40s, w1 (ready at t0+10) is due; w2 (ready at t0+15) is not yet
        assert_eq!(tracker.due(t0 + Duration::from_secs(40), delay), vec![w1]);
        // At t0 + 45s, w2 is due; w1 is not repeated; w3 never fires
        assert_eq!(tracker.due(t0 + Duration::from_secs(45), delay), vec![w2]);
        assert!(tracker.due(t0 + Duration::from_secs(500), delay).is_empty());
    }
}
