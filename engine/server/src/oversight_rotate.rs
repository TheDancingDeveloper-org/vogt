//! Stateless oversight coordinator: compact current-state brief generator and
//! automatic context-threshold rotation (WI-5060).
//!
//! Long-lived oversight sessions accumulate unbounded context tokens, making
//! every subsequent turn more expensive. This module provides:
//!
//! 1. **Oversight brief generator** ([`render_oversight_brief`] and
//!    [`fetch_oversight_brief`]): builds a compact, bounded Markdown brief from
//!    Vogt records — standing rules (charters), pending and recent answered
//!    operator decisions, open tracked work items, live sessions, and latest
//!    handoffs — so a fresh oversight session can rebuild its situational
//!    awareness from Vogt's declared state rather than a huge transcript.
//! 2. **Automatic context-threshold rotation** ([`RotationPolicy`],
//!    [`RotationTracker`], [`rotate_oversight_session`]): when an oversight
//!    session (`role=oversight`) reaches `context_tokens_threshold` at a turn
//!    boundary, the engine writes a handoff, starts a successor oversight
//!    session with the generated brief (preserving `role=oversight` and
//!    `keep_awake`), and retires the old session.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::Serialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;
use vogt_engine_contract::{
    HibernateTrigger, ServerEvent, SessionBudget, SessionRole, SessionSpec, SessionSummary,
};

use crate::{
    error::Result, events::EventBus, pty::Session, sessions::SessionRegistry, vogt_core::VogtCore,
};

/// Default minimum interval between rotations for a given oversight name/lineage.
pub const DEFAULT_ROTATE_MIN_INTERVAL: Duration = Duration::from_secs(300);

/// Maximum number of open work items rendered into the compact oversight brief.
const MAX_BRIEF_WORK_ITEMS: usize = 25;
/// Maximum number of live sessions rendered into the compact oversight brief.
const MAX_BRIEF_SESSIONS: usize = 25;
/// Maximum number of latest handoffs rendered into the compact oversight brief.
const MAX_BRIEF_HANDOFFS: usize = 10;
/// Maximum number of pending/recent operator decisions rendered into the brief.
const MAX_BRIEF_DECISIONS: usize = 15;
/// Maximum characters kept per handoff excerpt in the brief.
const MAX_HANDOFF_EXCERPT_CHARS: usize = 280;

/// Deployment policy for automatic oversight session rotation (WI-5060).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationPolicy {
    /// Context-token threshold at which an oversight session is automatically
    /// rotated (`ENGINE_OVERSIGHT_ROTATE_CONTEXT_TOKENS`). `0` disables
    /// automatic rotation.
    pub context_tokens_threshold: u64,
    /// Minimum cooldown between rotations (`ENGINE_OVERSIGHT_ROTATE_MIN_INTERVAL`).
    pub min_interval: Duration,
}

impl Default for RotationPolicy {
    fn default() -> Self {
        Self {
            context_tokens_threshold: 0,
            min_interval: DEFAULT_ROTATE_MIN_INTERVAL,
        }
    }
}

impl RotationPolicy {
    pub fn enabled(&self) -> bool {
        self.context_tokens_threshold > 0
    }
}

/// Wire snapshot of oversight rotation configuration and counters for `GET /api/status`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RotationStatus {
    pub context_tokens_threshold: u64,
    pub min_interval_secs: u64,
    pub rotations_total: u64,
    pub rotations_failed: u64,
}

/// Runtime state tracking in-flight/completed rotations and cooldowns so one
/// oversight session is never rotated twice and a failing rotation does not
/// tight-loop.
#[derive(Default)]
pub struct RotationTracker {
    /// Session ids already rotated (or currently rotating).
    rotated: Mutex<HashSet<Uuid>>,
    /// Last rotation attempt timestamp per oversight lineage key (base name).
    last_attempt: Mutex<HashMap<String, Instant>>,
    rotations_total: AtomicU64,
    rotations_failed: AtomicU64,
}

impl RotationTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check whether `session` is eligible for rotation right now under `policy`.
    pub fn should_rotate(
        &self,
        session_id: Uuid,
        role: SessionRole,
        lineage: &str,
        context_tokens: u64,
        policy: &RotationPolicy,
        now: Instant,
    ) -> bool {
        if !policy.enabled() || role != SessionRole::Oversight {
            return false;
        }
        if context_tokens < policy.context_tokens_threshold {
            return false;
        }
        if self.rotated.lock().contains(&session_id) {
            return false;
        }
        if let Some(prev) = self.last_attempt.lock().get(lineage) {
            if now.saturating_duration_since(*prev) < policy.min_interval {
                return false;
            }
        }
        true
    }

    /// Mark `session_id` as in-flight for rotation and record the attempt time.
    /// Returns `false` if it was already marked.
    pub fn begin_rotation(&self, session_id: Uuid, lineage: &str, now: Instant) -> bool {
        let mut rotated = self.rotated.lock();
        if !rotated.insert(session_id) {
            return false;
        }
        self.last_attempt.lock().insert(lineage.to_string(), now);
        true
    }

    /// Record a completed rotation.
    pub fn record_success(&self) {
        self.rotations_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a failed rotation and unmark `session_id` so it may retry after
    /// `min_interval` elapses.
    pub fn record_failure(&self, session_id: Uuid) {
        self.rotated.lock().remove(&session_id);
        self.rotations_failed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn status(&self, policy: &RotationPolicy) -> RotationStatus {
        RotationStatus {
            context_tokens_threshold: policy.context_tokens_threshold,
            min_interval_secs: policy.min_interval.as_secs(),
            rotations_total: self.rotations_total.load(Ordering::Relaxed),
            rotations_failed: self.rotations_failed.load(Ordering::Relaxed),
        }
    }
}

/// One open tracked work item for the compact oversight brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefWorkItem {
    pub reference: String,
    pub state: String,
    pub priority: String,
    pub title: String,
}

/// One live session for the compact oversight brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefSession {
    pub id: String,
    pub name: String,
    pub role: String,
    pub work_item: Option<String>,
    pub activity: String,
    pub blocked: Option<String>,
    pub context_tokens: Option<i64>,
}

/// One recent handoff for the compact oversight brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefHandoff {
    pub source: String,
    pub created_at: String,
    pub excerpt: String,
}

/// One operator decision (pending or recently answered) for the compact brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefDecision {
    pub id: String,
    pub state: String,
    pub question: String,
    pub answer: Option<String>,
    pub work_item: Option<String>,
}

/// One persisted charter (standing rule) from Vogt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefCharter {
    pub scope: String,
    pub version: i64,
    pub body: String,
}

/// All inputs required to render a compact oversight current-state brief.
#[derive(Debug, Clone, Default)]
pub struct OversightBriefInput {
    pub generated_at: String,
    pub predecessor_id: Option<String>,
    pub predecessor_name: Option<String>,
    pub context_tokens_at_rotation: Option<u64>,
    pub rotation_handoff: Option<String>,
    pub charters: Vec<BriefCharter>,
    pub pending_decisions: Vec<BriefDecision>,
    pub recent_decisions: Vec<BriefDecision>,
    pub open_work_items: Vec<BriefWorkItem>,
    pub live_sessions: Vec<BriefSession>,
    pub latest_handoffs: Vec<BriefHandoff>,
    pub unavailable_notes: Vec<String>,
}

/// Render a compact, bounded Markdown brief for an oversight session from Vogt
/// records. Deterministic and pure so it can be unit-tested directly.
pub fn render_oversight_brief(input: &OversightBriefInput) -> String {
    let mut out = String::new();
    out.push_str("# Oversight Current-State Brief\n\n");
    if !input.generated_at.is_empty() {
        out.push_str(&format!("Generated at: {}\n", input.generated_at));
    }
    if let (Some(name), Some(id)) = (&input.predecessor_name, &input.predecessor_id) {
        let tokens = input
            .context_tokens_at_rotation
            .map(|t| format!(" at {t} context tokens"))
            .unwrap_or_default();
        out.push_str(&format!("Rotated from: `{name}` (`{id}`){tokens}\n"));
    }
    out.push_str("\n## Stateless Coordinator Rules\n\n");
    out.push_str(
        "- Rebuild situational awareness from Vogt records (`work_list`, `session_list`, `decision_list`, `charter_get`) rather than relying on prior transcript history.\n\
         - Persist every operator decision and standing rule in Vogt (`decision_ask` for operator choices, `charter_set` for standing rules, `work_comment` for item notes/handoffs) — never leave durable rules only in transcript.\n\n",
    );

    if let Some(handoff) = input
        .rotation_handoff
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("## Rotation Handoff\n\n");
        out.push_str(handoff);
        out.push_str("\n\n");
    }

    // Standing rules (persisted charters).
    out.push_str("## Standing Rules (Charters)\n\n");
    if input.charters.is_empty() {
        out.push_str("_No charters recorded in Vogt._\n\n");
    } else {
        for c in &input.charters {
            out.push_str(&format!(
                "### {} (v{})\n\n{}\n\n",
                c.scope,
                c.version,
                c.body.trim()
            ));
        }
    }

    // Pending operator decisions.
    out.push_str("## Pending Operator Decisions\n\n");
    if input.pending_decisions.is_empty() {
        out.push_str("_None._\n\n");
    } else {
        for d in input.pending_decisions.iter().take(MAX_BRIEF_DECISIONS) {
            let wi = d
                .work_item
                .as_deref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- `{}`{wi}: {}\n",
                d.id,
                compact_line(&d.question, 160)
            ));
        }
        if input.pending_decisions.len() > MAX_BRIEF_DECISIONS {
            out.push_str(&format!(
                "- _…and {} more pending decisions (`decision_list`)._\n",
                input.pending_decisions.len() - MAX_BRIEF_DECISIONS
            ));
        }
        out.push('\n');
    }

    // Recent answered operator decisions (durable operator rulings).
    if !input.recent_decisions.is_empty() {
        out.push_str("## Recent Operator Decisions\n\n");
        for d in input.recent_decisions.iter().take(MAX_BRIEF_DECISIONS) {
            let ans = d
                .answer
                .as_deref()
                .map(|a| compact_line(a, 140))
                .unwrap_or_else(|| "(no answer text)".to_string());
            out.push_str(&format!(
                "- `{}` — {}: **{}**\n",
                d.id,
                compact_line(&d.question, 100),
                ans
            ));
        }
        out.push('\n');
    }

    // Open tracked work items.
    out.push_str("## Open Tracked Work Items\n\n");
    if input.open_work_items.is_empty() {
        out.push_str("_None._\n\n");
    } else {
        for w in input.open_work_items.iter().take(MAX_BRIEF_WORK_ITEMS) {
            out.push_str(&format!(
                "- **{}** [{} · {}] {}\n",
                w.reference,
                w.state,
                w.priority,
                compact_line(&w.title, 120)
            ));
        }
        if input.open_work_items.len() > MAX_BRIEF_WORK_ITEMS {
            out.push_str(&format!(
                "- _…and {} more open items (`work_list`)._\n",
                input.open_work_items.len() - MAX_BRIEF_WORK_ITEMS
            ));
        }
        out.push('\n');
    }

    // Live sessions.
    out.push_str("## Live Sessions\n\n");
    if input.live_sessions.is_empty() {
        out.push_str("_None._\n\n");
    } else {
        for s in input.live_sessions.iter().take(MAX_BRIEF_SESSIONS) {
            let wi = s
                .work_item
                .as_deref()
                .map(|w| format!(" · {w}"))
                .unwrap_or_default();
            let blk = s
                .blocked
                .as_deref()
                .map(|b| format!(" · BLOCKED: {}", compact_line(b, 80)))
                .unwrap_or_default();
            let ctx = s
                .context_tokens
                .map(|t| format!(" · {t} tok"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- `{}` (`{}`) [{} · {}{wi}{ctx}{blk}]\n",
                s.name, s.id, s.role, s.activity
            ));
        }
        if input.live_sessions.len() > MAX_BRIEF_SESSIONS {
            out.push_str(&format!(
                "- _…and {} more live sessions (`session_list`)._\n",
                input.live_sessions.len() - MAX_BRIEF_SESSIONS
            ));
        }
        out.push('\n');
    }

    // Latest handoffs.
    out.push_str("## Latest Handoffs\n\n");
    if input.latest_handoffs.is_empty() {
        out.push_str("_None._\n\n");
    } else {
        for h in input.latest_handoffs.iter().take(MAX_BRIEF_HANDOFFS) {
            let ts = if h.created_at.is_empty() {
                String::new()
            } else {
                format!(" ({})", h.created_at)
            };
            out.push_str(&format!(
                "- **{}**{ts}: {}\n",
                h.source,
                compact_line(&h.excerpt, MAX_HANDOFF_EXCERPT_CHARS)
            ));
        }
        out.push('\n');
    }

    if !input.unavailable_notes.is_empty() {
        out.push_str("## Unavailable Sources\n\n");
        for note in &input.unavailable_notes {
            out.push_str(&format!("- {note}\n"));
        }
        out.push('\n');
    }

    out
}

/// Collapse whitespace and truncate to `max_chars` with an ellipsis if needed.
fn compact_line(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Strip a trailing `-rotN` suffix from an oversight session name to get its
/// stable lineage base name, and compute the next rotated successor name.
pub fn successor_name(predecessor_name: &str) -> String {
    let (base, next_n) = if let Some((prefix, suffix)) = predecessor_name.rsplit_once("-rot") {
        if let Ok(n) = suffix.parse::<u32>() {
            (prefix, n.saturating_add(1))
        } else {
            (predecessor_name, 2)
        }
    } else {
        (predecessor_name, 2)
    };
    format!("{base}-rot{next_n}")
}

/// Stable lineage key for cooldown tracking (strips `-rotN` suffix).
pub fn lineage_key(name: &str) -> &str {
    if let Some((prefix, suffix)) = name.rsplit_once("-rot") {
        if suffix.parse::<u32>().is_ok() {
            return prefix;
        }
    }
    name
}

/// Build an [`OversightBriefInput`] by querying `vogt-core` (when available)
/// and reading live sessions from `registry`. Missing or failing core reads are
/// recorded honestly in `unavailable_notes` rather than silently omitted.
pub async fn fetch_oversight_brief(
    core: Option<&VogtCore>,
    registry: &SessionRegistry,
    predecessor: Option<&SessionSummary>,
    context_tokens: Option<u64>,
    rotation_handoff: Option<String>,
    now: OffsetDateTime,
) -> OversightBriefInput {
    let generated_at = now.format(&Rfc3339).unwrap_or_default();
    let live_sessions: Vec<BriefSession> = registry
        .list(false)
        .sessions
        .into_iter()
        .filter(|s| Some(s.id) != predecessor.map(|p| p.id))
        .map(|s| BriefSession {
            id: s.id.to_string(),
            name: s.name,
            role: match s.role {
                SessionRole::Oversight => "oversight".to_string(),
                SessionRole::Worker => "worker".to_string(),
            },
            work_item: s.work_item,
            activity: format!("{:?}", s.activity).to_lowercase(),
            blocked: s.blocked.map(|b| b.reason),
            context_tokens: s.economics.map(|e| e.context_tokens),
        })
        .collect();

    let mut input = OversightBriefInput {
        generated_at,
        predecessor_id: predecessor.map(|p| p.id.to_string()),
        predecessor_name: predecessor.map(|p| p.name.clone()),
        context_tokens_at_rotation: context_tokens,
        rotation_handoff,
        live_sessions,
        ..Default::default()
    };

    let Some(core) = core else {
        input.unavailable_notes.push(
            "vogt-core is not configured; charters, decisions, work items, and handoffs could not be fetched."
                .to_string(),
        );
        return input;
    };

    // 1. Standing rules (workspace charter).
    match core.get_json_answer("/charters?scope_kind=workspace").await {
        Ok(val) => {
            if let Some(c) = val.get("charter").and_then(|v| v.as_object()) {
                let body = c
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !body.is_empty() {
                    input.charters.push(BriefCharter {
                        scope: "Workspace charter".to_string(),
                        version: c.get("version").and_then(|v| v.as_i64()).unwrap_or(1),
                        body,
                    });
                }
            }
        }
        Err(e) => input
            .unavailable_notes
            .push(format!("workspace charter unavailable: {e}")),
    }

    // 2. Pending operator decisions.
    match core.get_json_answer("/decisions?state=pending").await {
        Ok(val) => {
            if let Some(arr) = val.get("decisions").and_then(|v| v.as_array()) {
                for item in arr {
                    input.pending_decisions.push(BriefDecision {
                        id: json_str(item, "id"),
                        state: "pending".to_string(),
                        question: json_str(item, "question"),
                        answer: None,
                        work_item: item
                            .get("work_item_ref")
                            .or_else(|| item.get("work_item"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    });
                }
            }
        }
        Err(e) => input
            .unavailable_notes
            .push(format!("pending decisions unavailable: {e}")),
    }

    // 3. Recent answered operator decisions.
    match core.get_json_answer("/decisions?state=answered").await {
        Ok(val) => {
            if let Some(arr) = val.get("decisions").and_then(|v| v.as_array()) {
                for item in arr.iter().take(MAX_BRIEF_DECISIONS) {
                    input.recent_decisions.push(BriefDecision {
                        id: json_str(item, "id"),
                        state: "answered".to_string(),
                        question: json_str(item, "question"),
                        answer: item
                            .get("answer")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        work_item: item
                            .get("work_item_ref")
                            .or_else(|| item.get("work_item"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    });
                }
            }
        }
        Err(e) => input
            .unavailable_notes
            .push(format!("recent decisions unavailable: {e}")),
    }

    // 4. Open tracked work items.
    match core.get_json_answer("/work?limit=50").await {
        Ok(val) => {
            if let Some(arr) = val.get("items").and_then(|v| v.as_array()) {
                for item in arr {
                    let state = json_str(item, "state");
                    if matches!(state.as_str(), "done" | "cancelled" | "closed") {
                        continue;
                    }
                    input.open_work_items.push(BriefWorkItem {
                        reference: json_str(item, "ref"),
                        state,
                        priority: json_str(item, "priority"),
                        title: json_str(item, "title"),
                    });
                }
            }
        }
        Err(e) => input
            .unavailable_notes
            .push(format!("open work items unavailable: {e}")),
    }

    // 5. Latest handoffs from recent work.commented events.
    match core
        .get_json_answer("/events?kind=work.commented&limit=30")
        .await
    {
        Ok(val) => {
            if let Some(arr) = val.get("events").and_then(|v| v.as_array()) {
                for ev in arr {
                    let payload = ev.get("payload").unwrap_or(ev);
                    let kind = payload.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    if kind != "handoff" {
                        continue;
                    }
                    let source = payload
                        .get("ref")
                        .or_else(|| payload.get("work_item"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("work")
                        .to_string();
                    let excerpt = payload
                        .get("body")
                        .or_else(|| payload.get("summary"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let created_at = ev
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !excerpt.is_empty() {
                        input.latest_handoffs.push(BriefHandoff {
                            source,
                            created_at,
                            excerpt,
                        });
                    }
                }
            }
        }
        Err(e) => input
            .unavailable_notes
            .push(format!("latest handoffs unavailable: {e}")),
    }

    input
}

fn json_str(val: &serde_json::Value, key: &str) -> String {
    val.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Write the predecessor's rotation handoff file under `state_dir/oversight-handoffs/`.
fn write_handoff_file(state_dir: &Path, session_id: Uuid, body: &str) -> std::io::Result<String> {
    let dir = state_dir.join("oversight-handoffs");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{session_id}.md"));
    std::fs::write(&path, body)?;
    Ok(path.display().to_string())
}

/// Result of a successful oversight session rotation.
#[derive(Debug)]
pub struct RotationOutcome {
    pub predecessor_id: Uuid,
    pub successor_id: Uuid,
    pub handoff_path: String,
    pub brief: String,
}

/// Execute an oversight session rotation:
/// 1. Write a handoff file (and post a `work_comment` `kind=handoff` if bound to a work item).
/// 2. Generate the compact current-state brief from Vogt records + live sessions.
/// 3. Start a successor session with `role=oversight`, the generated brief, and
///    the predecessor's `keep_awake`, `wake_on`, `cwd`, `template`/`command`, and `budget`.
/// 4. Retire the old oversight session (unpinning `keep_awake` and hibernating
///    it with `successor_session_id`, or removing it if it cannot be hibernated).
///
/// If starting the successor fails, the predecessor is left untouched.
#[allow(clippy::too_many_arguments)]
pub async fn rotate_oversight_session(
    registry: &SessionRegistry,
    core: Option<&VogtCore>,
    bus: &EventBus,
    state_dir: &Path,
    predecessor: &Arc<Session>,
    context_tokens: u64,
    threshold: u64,
    now: OffsetDateTime,
) -> Result<RotationOutcome> {
    let pred_summary = predecessor.summary();
    let pred_keep_awake = predecessor.keep_awake();
    let pred_name = predecessor.name();
    let next_name = successor_name(&pred_name);
    let ts = now.format(&Rfc3339).unwrap_or_default();

    let handoff_text = format!(
        "Automatic oversight rotation at {ts}: `{pred_name}` (`{}`) reached {context_tokens} context tokens (threshold {threshold}). Successor `{next_name}` started with freshly rebuilt Vogt current-state brief.",
        predecessor.id
    );

    let handoff_path = write_handoff_file(state_dir, predecessor.id, &handoff_text)
        .unwrap_or_else(|e| {
            tracing::warn!(session = %predecessor.id, error = %e, "failed to write oversight handoff file");
            String::new()
        });

    // Best-effort: if the oversight session is bound to a work item, also post
    // a handoff comment to Vogt core.
    if let (Some(core), Some(wi)) = (core, predecessor.work_item()) {
        let body = serde_json::json!({
            "kind": "handoff",
            "body": handoff_text,
            "reason": format!("automatic oversight rotation at {context_tokens} context tokens"),
        });
        if let Err(e) = core.post_json(&format!("/work/{wi}/comments"), &body).await {
            tracing::warn!(
                session = %predecessor.id,
                work_item = %wi,
                error = %e,
                "failed to post oversight rotation handoff comment to vogt-core"
            );
        }
    }

    let brief_input = fetch_oversight_brief(
        core,
        registry,
        Some(&pred_summary),
        Some(context_tokens),
        Some(handoff_text.clone()),
        now,
    )
    .await;
    let brief = render_oversight_brief(&brief_input);
    let charter_text = if brief_input.charters.is_empty() {
        None
    } else {
        Some(
            brief_input
                .charters
                .iter()
                .map(|c| format!("### {} (v{})\n\n{}", c.scope, c.version, c.body.trim()))
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    };

    let spec = SessionSpec {
        name: next_name,
        command: if predecessor.template().is_some() {
            None
        } else {
            predecessor
                .command()
                .map(|c| c.split_whitespace().map(str::to_string).collect())
        },
        template: predecessor.template(),
        placement: None,
        pod_placement: None,
        cwd: Some(pred_summary.cwd.clone()),
        env: None,
        prompt: Some(brief.clone()),
        companion: None,
        charter: charter_text,
        model: None,
        effort: None,
        resume: None,
        permission_mode: None,
        mcp_set: None,
        mcp_extra: None,
        account: predecessor.account(),
        autopilot: false,
        policy: None,
        role: SessionRole::Oversight,
        work_item: predecessor.work_item(),
        supervisor: None,
        started_by: Some(predecessor.id),
        wake_on: predecessor.wake_on(),
        session_ref: None,
        worktree: None,
        source: None,
        cols: None,
        rows: None,
        scrollback_bytes: None,
        budget: predecessor.budget().or(Some(SessionBudget {
            turns: None,
            context_tokens: Some(threshold),
            wall_clock_minutes: None,
            session_wall_clock_minutes: None,
        })),
    };

    let successor = registry.create(spec)?;
    // Respect the predecessor's keep_awake setting explicitly (create() pins
    // oversight sessions awake by default, so honour false if predecessor was
    // unpinned).
    successor.set_keep_awake(pred_keep_awake);

    // Retire the predecessor: unpin keep_awake so it never auto-wakes as a
    // duplicate overseer, then hibernate with successor_session_id (falling
    // back to remove if it has no resumable conversation).
    predecessor.set_keep_awake(false);
    let retire_reason = format!(
        "rotated at {context_tokens} context tokens to successor {}",
        successor.id
    );
    match registry
        .hibernate_internal(
            predecessor.id,
            Some(retire_reason.clone()),
            HibernateTrigger::Budget,
            false,
            Some(successor.id.to_string()),
        )
        .await
    {
        Ok(_) => {}
        Err(e) => {
            tracing::info!(
                session = %predecessor.id,
                successor = %successor.id,
                error = %e,
                "predecessor oversight session could not be hibernated; removing instead"
            );
            let _ = registry.remove(predecessor.id);
        }
    }

    bus.publish(ServerEvent::SessionBudget {
        id: predecessor.id,
        level: "rotate".to_string(),
        summary: retire_reason,
    });

    Ok(RotationOutcome {
        predecessor_id: predecessor.id,
        successor_id: successor.id,
        handoff_path,
        brief,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_brief_includes_all_vogt_sections_and_rules() {
        let input = OversightBriefInput {
            generated_at: "2026-12-01T03:00:00Z".into(),
            predecessor_id: Some("00000000-0000-0000-0000-000000000001".into()),
            predecessor_name: Some("vogt-oversight".into()),
            context_tokens_at_rotation: Some(250_000),
            rotation_handoff: Some("Handed off cleanly at 250k tokens.".into()),
            charters: vec![BriefCharter {
                scope: "Workspace charter".into(),
                version: 3,
                body: "Always land through graft on rust-2.".into(),
            }],
            pending_decisions: vec![BriefDecision {
                id: "dec_1".into(),
                state: "pending".into(),
                question: "Approve prod deploy?".into(),
                answer: None,
                work_item: Some("WI-5060".into()),
            }],
            recent_decisions: vec![BriefDecision {
                id: "dec_0".into(),
                state: "answered".into(),
                question: "Use Gemini low for harness fixes?".into(),
                answer: Some("Yes, use agy/agy2 effort=low.".into()),
                work_item: None,
            }],
            open_work_items: vec![BriefWorkItem {
                reference: "WI-5060".into(),
                state: "open".into(),
                priority: "p2".into(),
                title: "Stateless coordinator".into(),
            }],
            live_sessions: vec![BriefSession {
                id: "ses_1".into(),
                name: "worker-1".into(),
                role: "worker".into(),
                work_item: Some("WI-5060".into()),
                activity: "running".into(),
                blocked: None,
                context_tokens: Some(42_000),
            }],
            latest_handoffs: vec![BriefHandoff {
                source: "WI-5058".into(),
                created_at: "2026-12-01T02:00:00Z".into(),
                excerpt: "Event-driven wake landed.".into(),
            }],
            unavailable_notes: vec![],
        };

        let md = render_oversight_brief(&input);
        assert!(md.contains("Rotated from: `vogt-oversight`"));
        assert!(md.contains("250000 context tokens"));
        assert!(md.contains("decision_ask"));
        assert!(md.contains("charter_set"));
        assert!(md.contains("Workspace charter (v3)"));
        assert!(md.contains("Always land through graft on rust-2."));
        assert!(md.contains("dec_1"));
        assert!(md.contains("Approve prod deploy?"));
        assert!(md.contains("dec_0"));
        assert!(md.contains("Yes, use agy/agy2 effort=low."));
        assert!(md.contains("**WI-5060** [open · p2] Stateless coordinator"));
        assert!(md.contains("`worker-1` (`ses_1`) [worker · running · WI-5060 · 42000 tok]"));
        assert!(md.contains("**WI-5058**"));
        assert!(md.contains("Event-driven wake landed."));
        assert!(!md.contains("## Unavailable Sources"));
    }

    #[test]
    fn render_brief_bounds_long_lists_and_reports_unavailable_sources() {
        let mut items = Vec::new();
        for i in 0..30 {
            items.push(BriefWorkItem {
                reference: format!("WI-{i}"),
                state: "open".into(),
                priority: "p2".into(),
                title: format!("Item {i}"),
            });
        }
        let input = OversightBriefInput {
            open_work_items: items,
            unavailable_notes: vec!["vogt-core unreachable".into()],
            ..Default::default()
        };
        let md = render_oversight_brief(&input);
        assert!(md.contains("…and 5 more open items"));
        assert!(md.contains("## Unavailable Sources"));
        assert!(md.contains("vogt-core unreachable"));
    }

    #[test]
    fn successor_name_and_lineage_increment_cleanly() {
        assert_eq!(successor_name("oversight"), "oversight-rot2");
        assert_eq!(successor_name("oversight-rot2"), "oversight-rot3");
        assert_eq!(lineage_key("oversight"), "oversight");
        assert_eq!(lineage_key("oversight-rot3"), "oversight");
    }

    #[test]
    fn tracker_enforces_role_threshold_and_cooldown() {
        let tracker = RotationTracker::new();
        let policy = RotationPolicy {
            context_tokens_threshold: 100_000,
            min_interval: Duration::from_secs(300),
        };
        let id = Uuid::new_v4();
        let t0 = Instant::now();

        // Worker is never rotated.
        assert!(!tracker.should_rotate(id, SessionRole::Worker, "w", 200_000, &policy, t0));
        // Disabled policy (0) never rotates.
        assert!(!tracker.should_rotate(
            id,
            SessionRole::Oversight,
            "ov",
            200_000,
            &RotationPolicy::default(),
            t0
        ));
        // Below threshold does not rotate.
        assert!(!tracker.should_rotate(id, SessionRole::Oversight, "ov", 99_999, &policy, t0));
        // At threshold rotates.
        assert!(tracker.should_rotate(id, SessionRole::Oversight, "ov", 100_000, &policy, t0));
        assert!(tracker.begin_rotation(id, "ov", t0));
        // Same session cannot begin twice.
        assert!(!tracker.begin_rotation(id, "ov", t0));
        // Cooldown blocks another session in the same lineage until min_interval passes.
        let id2 = Uuid::new_v4();
        assert!(!tracker.should_rotate(
            id2,
            SessionRole::Oversight,
            "ov",
            150_000,
            &policy,
            t0 + Duration::from_secs(60)
        ));
        assert!(tracker.should_rotate(
            id2,
            SessionRole::Oversight,
            "ov",
            150_000,
            &policy,
            t0 + Duration::from_secs(301)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rotate_oversight_session_creates_successor_and_retires_old() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut cfg = crate::agent_tasks::tests::test_config(tmp.path().to_path_buf());
        cfg.workspace_root = ws.clone();
        cfg.default_shell = "/bin/sh".into();
        let bus = EventBus::new(64);
        let registry = SessionRegistry::new(Arc::new(cfg), bus.clone(), None);

        let pred = registry
            .create(SessionSpec {
                name: "oversight-main".into(),
                command: Some(vec!["/bin/sleep".into(), "2".into()]),
                cwd: Some(ws.display().to_string()),
                role: SessionRole::Oversight,
                wake_on: vec!["done".into(), "blocked".into()],
                ..Default::default()
            })
            .unwrap();
        pred.set_keep_awake(true);

        let outcome = rotate_oversight_session(
            &registry,
            None,
            &bus,
            tmp.path(),
            &pred,
            210_000,
            200_000,
            OffsetDateTime::now_utc(),
        )
        .await
        .expect("rotation should succeed");

        assert_eq!(outcome.predecessor_id, pred.id);
        assert_ne!(outcome.successor_id, pred.id);
        assert!(!outcome.handoff_path.is_empty());
        assert!(std::path::Path::new(&outcome.handoff_path).exists());
        assert!(outcome.brief.contains("Rotated from: `oversight-main`"));

        let succ = registry
            .get(outcome.successor_id)
            .expect("successor should be live");
        assert_eq!(succ.role(), SessionRole::Oversight);
        assert!(succ.keep_awake());
        assert_eq!(succ.name(), "oversight-main-rot2");
        assert_eq!(
            succ.wake_on(),
            vec!["done".to_string(), "blocked".to_string()]
        );

        // Predecessor should be retired (unpinned and removed/hibernated).
        assert!(!pred.keep_awake());
        assert!(registry.get(pred.id).is_err());

        // Cleanup successor.
        let _ = registry.remove(succ.id);
    }

    /// WI-5027: a rotated successor runs on its predecessor's account, an
    /// agy account (`agy2`) or a Claude one alike, not the default.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rotation_successor_keeps_the_predecessor_account() {
        use std::os::unix::fs::PermissionsExt;
        for (agent, account) in [("agy", "agy2"), ("claude", "claude-work")] {
            let tmp = tempfile::tempdir().unwrap();
            let ws = tmp.path().join("ws");
            std::fs::create_dir_all(&ws).unwrap();
            // A stub named after the agent, so the account check accepts it.
            let stub = tmp.path().join(agent);
            std::fs::write(&stub, "#!/bin/sh\nsleep 2\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut cfg = crate::agent_tasks::tests::test_config(tmp.path().to_path_buf());
            cfg.agent_onboarding.agy_accounts = vec!["agy2".into()];
            let dir = tmp.path().join("claude-work");
            std::fs::create_dir_all(&dir).unwrap();
            cfg.agent_onboarding.accounts = vec![crate::claude_config::ClaudeAccount {
                name: "claude-work".into(),
                dir,
            }];
            cfg.workspace_root = ws.clone();
            cfg.default_shell = "/bin/sh".into();
            let bus = EventBus::new(64);
            let registry = SessionRegistry::new(Arc::new(cfg), bus.clone(), None);
            let pred = registry
                .create(SessionSpec {
                    name: "oversight-acct".into(),
                    command: Some(vec![stub.display().to_string()]),
                    cwd: Some(ws.display().to_string()),
                    role: SessionRole::Oversight,
                    ..Default::default()
                })
                .unwrap();
            pred.set_account(Some(account.to_string()));

            let outcome = rotate_oversight_session(
                &registry,
                None,
                &bus,
                tmp.path(),
                &pred,
                210_000,
                200_000,
                OffsetDateTime::now_utc(),
            )
            .await
            .expect("rotation should succeed");
            let succ = registry.get(outcome.successor_id).unwrap();
            assert_eq!(succ.account().as_deref(), Some(account), "{account}");
            let _ = registry.remove(succ.id);
        }
    }
}
