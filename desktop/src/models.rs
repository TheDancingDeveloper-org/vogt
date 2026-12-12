//! Wire DTOs mirroring Vogt's engine (`/api/*`) and core (`/api/vogt/*`) HTTP contracts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Response from `GET /api/auth/check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthCheck {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub product_version: String,
    #[serde(default)]
    pub storage: ServerStorageStatus,
    #[serde(default)]
    pub identity: AuthIdentity,
}

/// Authenticated principal and granted engine capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthIdentity {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Storage paths reported by the engine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStorageStatus {
    #[serde(default)]
    pub state_dir: String,
    #[serde(default)]
    pub workspace_root: String,
}

/// Response from `GET /api/status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OperationalStatus {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub rustc_version: String,
    #[serde(default)]
    pub product_version: String,
    #[serde(default)]
    pub source_ref: String,
    #[serde(default)]
    pub git_sha: String,
    #[serde(default)]
    pub session_count: usize,
    #[serde(default)]
    pub push_subscription_count: usize,
    #[serde(default)]
    pub gui_process_count: usize,
    #[serde(default)]
    pub history: HistoryStatus,
    #[serde(default)]
    pub agent_tasks: AgentTaskStorageStatus,
    #[serde(default)]
    pub auth_broker: AuthBrokerStatus,
    #[serde(default)]
    pub storage: ServerStorageStatus,
    #[serde(default)]
    pub disk: DiskStatus,
    #[serde(default)]
    pub event_lag: BTreeMap<String, Value>,
}

/// History store statistics from `/api/status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryStatus {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub archived_session_count: Option<u64>,
    #[serde(default)]
    pub log_file_count: Option<u64>,
    #[serde(default)]
    pub log_bytes: Option<u64>,
}

/// Agent task storage counts from `/api/status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskStorageStatus {
    #[serde(default)]
    pub task_count: usize,
    #[serde(default)]
    pub prompt_file_count: u64,
    #[serde(default)]
    pub prompt_bytes: u64,
}

/// Credential broker health from `/api/status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthBrokerStatus {
    #[serde(default)]
    pub auto_agent_auth: bool,
    #[serde(default)]
    pub helper: String,
    #[serde(default)]
    pub degraded_session_count: usize,
}

/// Workspace volume usage from `/api/status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStatus {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub free_bytes: u64,
    #[serde(default)]
    pub used_percent: u8,
    #[serde(default)]
    pub threshold_percent: u8,
    #[serde(default)]
    pub needs_attention: bool,
}

/// Response from `GET /api/vogt/status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoreStatus {
    #[serde(default)]
    pub vogt_version: String,
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub data_dir: String,
    #[serde(default)]
    pub principal: String,
    #[serde(default)]
    pub revision: i64,
    #[serde(default)]
    pub declared_schema_version: i64,
    #[serde(default)]
    pub observed_schema_version: i64,
    #[serde(default)]
    pub counts: BTreeMap<String, Value>,
}

/// Response from `GET /api/vogt/place/metrics`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceMetrics {
    #[serde(default)]
    pub inbox_active: Option<u64>,
    #[serde(default)]
    pub inbox_active_unfiltered: Option<u64>,
    #[serde(default)]
    pub projects_total: Option<u64>,
    #[serde(default)]
    pub work_total: Option<u64>,
    #[serde(default)]
    pub backlog_total_considered: Option<u64>,
    #[serde(default)]
    pub drift_present: Option<bool>,
    #[serde(default)]
    pub revision: Option<i64>,
    #[serde(default)]
    pub generated_at: Option<String>,
}

/// One collector's coverage row from `GET /api/vogt/coverage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageEntry {
    pub collector: String,
    pub status: String,
    #[serde(default)]
    pub last_swept_at: Option<String>,
    #[serde(default)]
    pub age_seconds: Option<f64>,
    #[serde(default)]
    pub projects: usize,
}

/// Response from `GET /api/vogt/coverage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageResult {
    #[serde(default)]
    pub collectors: Vec<CoverageEntry>,
    #[serde(default)]
    pub swept_project_ids: Vec<String>,
    #[serde(default)]
    pub unswept_project_ids: Vec<String>,
}

/// Option inside a live permission prompt dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOption {
    #[serde(default)]
    pub number: usize,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub selected: bool,
}

/// Permission or picker dialog surfaced on a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub command_excerpt: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub options: Vec<ApprovalOption>,
}

/// Agent's self-reported blocked notice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedReport {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub items: Vec<String>,
    #[serde(default)]
    pub since: String,
}

/// Resource usage sample on a session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionResources {
    #[serde(default)]
    pub rss_bytes: u64,
    #[serde(default)]
    pub cpu_pct: f32,
    #[serde(default)]
    pub processes: u32,
    #[serde(default)]
    pub over_threshold: bool,
    #[serde(default)]
    pub memory_current: Option<u64>,
    #[serde(default)]
    pub memory_max: Option<u64>,
    #[serde(default)]
    pub memory_warning: bool,
}

/// Runtime model/agent metadata reported on a sweep row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRunningInfo {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

/// Session summary inside `session.sweep` (joins core link + engine state).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SweepSession {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub engine_session_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub work_item: Option<String>,
    #[serde(default)]
    pub work_item_title: Option<String>,
    #[serde(default)]
    pub work_item_state: Option<String>,
    #[serde(default)]
    pub linked: Option<bool>,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub stopped_at: Option<String>,
    #[serde(default)]
    pub activity: Option<String>,
    #[serde(default)]
    pub alive: Option<bool>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub last_output_at: Option<String>,
    #[serde(default)]
    pub turn_started_at: Option<String>,
    #[serde(default)]
    pub last_reply_excerpt: Option<String>,
    #[serde(default)]
    pub running: Option<SessionRunningInfo>,
    #[serde(default)]
    pub approval: Option<ApprovalPrompt>,
    #[serde(default)]
    pub blocked: Option<BlockedReport>,
    #[serde(default)]
    pub resources: Option<SessionResources>,
}

impl SweepSession {
    /// Identifier to pass to engine `/api/sessions/{id}/...` routes.
    pub fn engine_id(&self) -> &str {
        if !self.engine_session_id.is_empty() {
            &self.engine_session_id
        } else {
            &self.id
        }
    }

    /// Identifier to pass to core `/api/vogt/sessions/*` operations.
    pub fn core_id(&self) -> &str {
        if !self.id.is_empty() {
            &self.id
        } else {
            &self.engine_session_id
        }
    }

    /// Human-readable title for lists and headers.
    pub fn display_name(&self) -> String {
        if let Some(name) = self.name.as_deref().filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        if let Some(wi) = self.work_item.as_deref().filter(|s| !s.is_empty()) {
            return format!("{wi} ({})", self.template.as_deref().unwrap_or("session"));
        }
        self.core_id().to_string()
    }
}

/// One row of `GET /api/vogt/sessions/sweep?mode=full`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSweepRow {
    #[serde(default)]
    pub attention: String,
    #[serde(default)]
    pub attention_reason: String,
    #[serde(default)]
    pub session: SweepSession,
    #[serde(default)]
    pub screen_tail: Vec<String>,
    #[serde(default)]
    pub ready: Option<bool>,
}

/// Response from `GET /api/vogt/sessions/sweep`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSweepResult {
    #[serde(default)]
    pub rows: Vec<SessionSweepRow>,
    #[serde(default)]
    pub counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub swept_at: String,
    #[serde(default)]
    pub engine: Option<String>,
}

/// Cursor coordinates on `GET /api/sessions/{id}/screen`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCursor {
    #[serde(default)]
    pub row: u16,
    #[serde(default)]
    pub col: u16,
    #[serde(default = "default_true")]
    pub visible: bool,
}

fn default_true() -> bool {
    true
}

/// Response from `GET /api/sessions/{id}/screen`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionScreen {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub lines: Vec<String>,
    #[serde(default)]
    pub cursor: ScreenCursor,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub activity: String,
    #[serde(default)]
    pub alive: bool,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub scrollback: Vec<String>,
    #[serde(default)]
    pub approval: Option<ApprovalPrompt>,
    #[serde(default)]
    pub blocked: Option<BlockedReport>,
}

/// One declared work item from `GET /api/vogt/work`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub r#ref: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub priority: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub project_slug: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub trust_state: Option<String>,
    #[serde(default)]
    pub assignee_identity_ref: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Response from `GET /api/vogt/work`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkListResult {
    #[serde(default)]
    pub items: Vec<WorkItem>,
    #[serde(default)]
    pub total: Option<usize>,
    #[serde(default)]
    pub next_offset: Option<usize>,
}

/// Comment attached to a work item in `work.get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkComment {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub author_identity_ref: Option<String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
}

/// Derived git pull request summary on a work item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemPullRequest {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub checks: Option<String>,
}

/// Derived git story on `work.get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemGitStory {
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub workflow_state: String,
    #[serde(default)]
    pub pull_request: Option<WorkItemPullRequest>,
}

/// Response from `GET /api/vogt/work/get`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkDetail {
    pub item: WorkItem,
    #[serde(default)]
    pub comments: Vec<WorkComment>,
    #[serde(default)]
    pub sessions: Vec<SweepSession>,
    #[serde(default)]
    pub git: Option<WorkItemGitStory>,
}

/// Action descriptor inside an Inbox entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxAction {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub drift_id: Option<String>,
    #[serde(default)]
    pub subject_key: Option<String>,
    #[serde(default)]
    pub grant_id: Option<String>,
    #[serde(default)]
    pub decision_id: Option<String>,
    #[serde(default)]
    pub approvable: Option<bool>,
    #[serde(default)]
    pub refusal: Option<String>,
}

/// One normalized attention item from `GET /api/vogt/inbox`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InboxEntry {
    pub entry_key: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub occurred_at: Option<String>,
    #[serde(default)]
    pub observed_at: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub project_slug: Option<String>,
    #[serde(default)]
    pub work_item_ref: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub freshness: Option<String>,
    #[serde(default)]
    pub triage_state: Option<String>,
    #[serde(default)]
    pub action: Option<InboxAction>,
    #[serde(default)]
    pub actor_login: Option<String>,
}

/// Per-source coverage status inside `GET /api/vogt/inbox`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSourceCoverage {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub observed_at: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Response from `GET /api/vogt/inbox`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InboxListResult {
    #[serde(default)]
    pub entries: Vec<InboxEntry>,
    #[serde(default)]
    pub snapshot_at: String,
    #[serde(default)]
    pub coverage: BTreeMap<String, InboxSourceCoverage>,
    #[serde(default)]
    pub counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub engine_status: Option<String>,
    #[serde(default)]
    pub engine_detail: Option<String>,
}

/// One option offered in a pending Decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub recommended: bool,
}

/// Recorded answer on a Decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionAnswer {
    pub label: String,
    #[serde(default)]
    pub note: String,
}

/// One decision row from `GET /api/vogt/decisions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionView {
    pub id: String,
    #[serde(default)]
    pub asker: String,
    #[serde(default)]
    pub asker_session: Option<String>,
    #[serde(default)]
    pub work_item: Option<String>,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub options: Vec<DecisionOption>,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub answer: Option<DecisionAnswer>,
    #[serde(default)]
    pub answered_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub answered_at: Option<String>,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub reason: String,
}

/// Response from `GET /api/vogt/decisions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionListResult {
    #[serde(default)]
    pub decisions: Vec<DecisionView>,
}

/// Server-sent event parsed from `GET /api/events`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerEvent {
    SessionCreated {
        id: String,
        #[serde(default)]
        name: String,
    },
    SessionRenamed {
        id: String,
        #[serde(default)]
        name: String,
    },
    SessionKilled {
        id: String,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    Activity {
        id: String,
        state: String,
    },
    SessionBlocked {
        id: String,
    },
    SessionHibernated {
        id: String,
        #[serde(default)]
        trigger: String,
    },
    SessionWoken {
        id: String,
    },
    Lagged {
        #[serde(default)]
        skipped: u64,
    },
    VogtChanged {
        #[serde(default)]
        kind: String,
        #[serde(default)]
        entity_kind: String,
        #[serde(default)]
        entity_id: String,
        #[serde(default)]
        seq: i64,
    },
    #[serde(other)]
    Other,
}

/// Format byte sizes cleanly for UI badges and diagnostic cards.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_session_sweep_and_decision_wire_shapes() {
        let sweep_json = r#"{
            "rows": [{
                "attention": "approval",
                "attention_reason": "awaiting permission dialog",
                "session": {
                    "id": "ses_01ABC",
                    "engine_session_id": "d534780f-e735-4d9d-a963-84c0d1e695ff",
                    "name": "wi-5529-desktop",
                    "project": "vogt",
                    "work_item": "WI-5529",
                    "work_item_title": "Implement Vogt desktop app",
                    "actor": "agent:session:ses_01ABC",
                    "cwd": "/workspace",
                    "activity": "awaiting-approval",
                    "alive": true,
                    "role": "worker",
                    "approval": {
                        "question": "Run cargo test?",
                        "options": [
                            {"number": 1, "label": "Yes", "selected": true},
                            {"number": 2, "label": "No", "selected": false}
                        ]
                    }
                },
                "screen_tail": ["$ cargo test", "Allow?"],
                "ready": false
            }],
            "counts": {"approval": 1, "running": 2},
            "swept_at": "2026-12-12T20:00:00Z"
        }"#;
        let parsed: SessionSweepResult = serde_json::from_str(sweep_json).expect("valid sweep");
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].attention, "approval");
        assert_eq!(
            parsed.rows[0].session.engine_id(),
            "d534780f-e735-4d9d-a963-84c0d1e695ff"
        );
        assert_eq!(parsed.rows[0].session.display_name(), "wi-5529-desktop");

        let decision_json = r#"{
            "decisions": [{
                "id": "dec_01XYZ",
                "asker": "agent:session:ses_01ABC",
                "work_item": "WI-5529",
                "question": "Use dark theme by default?",
                "options": [
                    {"label": "Dark", "description": "Match Fluent 2 default", "recommended": true},
                    {"label": "Light", "description": "Use light mode", "recommended": false}
                ],
                "context": "FluentApp defaults to dark theme.",
                "state": "pending",
                "created_at": "2026-12-12T20:00:00Z",
                "expires_at": "2026-12-13T20:00:00Z",
                "reason": "Need UX choice"
            }]
        }"#;
        let decisions: DecisionListResult =
            serde_json::from_str(decision_json).expect("valid decisions");
        assert_eq!(decisions.decisions.len(), 1);
        assert!(decisions.decisions[0].options[0].recommended);
    }

    #[test]
    fn parses_sse_events_and_ignores_unknown_types() {
        let ev: ServerEvent =
            serde_json::from_str(r#"{"type":"activity","id":"abc","state":"waiting-for-input"}"#)
                .expect("activity event");
        assert_eq!(
            ev,
            ServerEvent::Activity {
                id: "abc".to_string(),
                state: "waiting-for-input".to_string(),
            }
        );

        let unknown: ServerEvent =
            serde_json::from_str(r#"{"type":"future-event","foo":1}"#).expect("unknown ok");
        assert_eq!(unknown, ServerEvent::Other);
    }

    #[test]
    fn formats_bytes_cleanly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
