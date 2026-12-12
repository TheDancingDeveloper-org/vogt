//! Vogt HTTP client (`ureq`) and in-memory mock/demo backend.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use thiserror::Error;

use crate::config::{sanitize_base_url, ConnectionConfig};
use crate::models::{
    AgentTaskStorageStatus, ApprovalOption, ApprovalPrompt, AuthBrokerStatus, AuthCheck,
    AuthIdentity, BlockedReport, CoreStatus, CoverageEntry, CoverageResult, DecisionAnswer,
    DecisionListResult, DecisionOption, DecisionView, DiskStatus, HistoryStatus, InboxAction,
    InboxEntry, InboxListResult, InboxSourceCoverage, OperationalStatus, PlaceMetrics,
    ScreenCursor, ServerEvent, ServerStorageStatus, SessionResources, SessionRunningInfo,
    SessionScreen, SessionSweepResult, SessionSweepRow, SweepSession, WorkComment, WorkDetail,
    WorkItem, WorkItemGitStory, WorkItemPullRequest, WorkListResult,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Typed client errors preserving Vogt's honest outage, busy, and auth states.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum VogtError {
    /// No server URL or bearer token has been configured yet.
    #[error(
        "No Vogt server configured. Enter a server URL and bearer token in Connection & Settings."
    )]
    NotConfigured,

    /// Server refused the bearer token (`401`).
    #[error("Unauthorized (HTTP 401): {0}")]
    Unauthorized(String),

    /// Credential is valid but lacks the required capability/scope (`403`).
    #[error("Forbidden (HTTP 403): {0}")]
    Forbidden(String),

    /// Front door shed the request under load (`503` with `error.code == "front_door_busy"`).
    #[error("Vogt front door is busy: {message}")]
    Busy {
        message: String,
        retry_after_secs: Option<u64>,
    },

    /// Front door or vogt-core is unavailable (`502` / `503` / `504`).
    #[error("Vogt unavailable (HTTP {status}): {message}")]
    Unavailable { status: u16, message: String },

    /// Any other non-success HTTP status.
    #[error("Request failed (HTTP {status}): {message}")]
    Http { status: u16, message: String },

    /// Transport-level failure (DNS, refused connection, TLS, timeout).
    #[error("Network error: {0}")]
    Network(String),

    /// Response body was not valid JSON or did not match the expected schema.
    #[error("Response decode error: {0}")]
    Decode(String),

    /// Client-side precondition failed (for example, an empty audited write reason).
    #[error("{0}")]
    Validation(String),
}

impl VogtError {
    /// Whether this error represents a temporary/recoverable outage rather than a bad credential.
    pub fn is_outage(&self) -> bool {
        matches!(
            self,
            VogtError::Busy { .. } | VogtError::Unavailable { .. } | VogtError::Network(_)
        )
    }
}

/// Validates that a caller-provided audit reason is non-empty before issuing any core mutation.
pub fn validate_reason(reason: &str) -> Result<String, VogtError> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(VogtError::Validation(
            "An audited write requires a non-empty reason.".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Parse one line from the `/api/events` SSE stream (`data: <json>`).
pub fn parse_sse_data_line(line: &str) -> Option<ServerEvent> {
    let payload = line.strip_prefix("data:")?.trim();
    if payload.is_empty() {
        return None;
    }
    serde_json::from_str::<ServerEvent>(payload).ok()
}

/// Transport-neutral trait for Vogt API reads and audited writes.
pub trait VogtApi: Send + Sync {
    /// `GET /api/auth/check` — validate token and discover identity/capabilities.
    fn auth_check(&self) -> Result<AuthCheck, VogtError>;

    /// `GET /api/status` — engine operational telemetry.
    fn operational_status(&self) -> Result<OperationalStatus, VogtError>;

    /// `GET /api/vogt/status` — core status, schema versions, and store counts.
    fn core_status(&self) -> Result<CoreStatus, VogtError>;

    /// `GET /api/vogt/place/metrics` — top-level counts for navigation badges.
    fn place_metrics(&self) -> Result<PlaceMetrics, VogtError>;

    /// `GET /api/vogt/coverage` — collector freshness and unswept projects.
    fn coverage(&self) -> Result<CoverageResult, VogtError>;

    /// `GET /api/vogt/sessions/sweep?mode=full&screen_lines=24` — attention-ordered sessions.
    fn sweep_sessions(&self) -> Result<SessionSweepResult, VogtError>;

    /// `GET /api/sessions/{id}/screen?scrollback_lines={scrollback_lines}`.
    fn session_screen(
        &self,
        engine_session_id: &str,
        scrollback_lines: usize,
    ) -> Result<SessionScreen, VogtError>;

    /// `POST /api/sessions/{id}/input` — send text/keystrokes to a live session.
    fn session_input(
        &self,
        engine_session_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), VogtError>;

    /// `POST /api/vogt/sessions/answer` — answer a permission dialog option.
    fn answer_session(
        &self,
        session_id: &str,
        option: usize,
        expect_question: &str,
        reason: &str,
    ) -> Result<(), VogtError>;

    /// `POST /api/vogt/sessions/hibernate` — hibernate a session (audited).
    fn hibernate_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError>;

    /// `POST /api/vogt/sessions/wake` — wake a hibernated session (audited).
    fn wake_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError>;

    /// `POST /api/vogt/sessions/stop` — stop a running session (audited).
    fn stop_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError>;

    /// `GET /api/vogt/work?mode=full` — list declared work items.
    fn list_work(&self) -> Result<WorkListResult, VogtError>;

    /// `GET /api/vogt/work/get?ref={work_ref}&mode=full&include=all` — full item detail.
    fn get_work(&self, work_ref: &str) -> Result<WorkDetail, VogtError>;

    /// `POST /api/vogt/work/transition` — transition a work item state (audited).
    fn transition_work(
        &self,
        work_ref: &str,
        to_state: &str,
        reason: &str,
    ) -> Result<WorkDetail, VogtError>;

    /// `POST /api/vogt/work/comment` — post a comment on a work item (audited).
    fn comment_work(&self, work_ref: &str, body: &str, reason: &str) -> Result<(), VogtError>;

    /// `GET /api/vogt/inbox` — canonical server-owned inbox with per-source coverage.
    fn list_inbox(&self) -> Result<InboxListResult, VogtError>;

    /// `POST /api/vogt/inbox/archive` — archive an inbox entry (audited).
    fn archive_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError>;

    /// `POST /api/vogt/inbox/restore` — restore an archived/snoozed inbox entry (audited).
    fn restore_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError>;

    /// `POST /api/vogt/drift/resolve` — accept or reject a drift proposal (audited).
    fn resolve_drift(
        &self,
        drift_id: &str,
        resolution: &str,
        reason: &str,
    ) -> Result<(), VogtError>;

    /// `POST /api/vogt/sessions/grants/decide` — approve or deny a session grant (audited).
    fn decide_grant(&self, grant_id: &str, decision: &str, reason: &str) -> Result<(), VogtError>;

    /// `GET /api/vogt/decisions` — list decisions newest first.
    fn list_decisions(&self) -> Result<DecisionListResult, VogtError>;

    /// `POST /api/vogt/decisions/answer` — answer a pending decision (audited).
    fn answer_decision(
        &self,
        decision_id: &str,
        label: &str,
        note: &str,
        reason: &str,
    ) -> Result<(), VogtError>;

    /// `POST /api/vogt/decisions/withdraw` — withdraw a pending decision (audited).
    fn withdraw_decision(&self, decision_id: &str, reason: &str) -> Result<(), VogtError>;
}

/// Live HTTP client talking to a Vogt front door via `ureq`.
pub struct HttpVogtClient {
    base_url: String,
    token: String,
    agent: ureq::Agent,
}

impl HttpVogtClient {
    /// Construct a new HTTP client from a [`ConnectionConfig`].
    pub fn from_config(config: &ConnectionConfig) -> Result<Self, VogtError> {
        let base_url = sanitize_base_url(&config.base_url).ok_or_else(|| {
            VogtError::Validation(format!(
                "Invalid server URL {:?}: expected bare http(s) origin.",
                config.base_url
            ))
        })?;
        let token = config.token.trim().to_string();
        if token.is_empty() {
            return Err(VogtError::NotConfigured);
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .new_agent();
        Ok(Self {
            base_url,
            token,
            agent,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, VogtError> {
        let url = self.url(path);
        let response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Accept", "application/json")
            .call()
            .map_err(|err| VogtError::Network(err.to_string()))?;
        decode_response(response)
    }

    fn post_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, VogtError> {
        let url = self.url(path);
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Accept", "application/json")
            .send_json(body)
            .map_err(|err| VogtError::Network(err.to_string()))?;
        decode_response(response)
    }

    fn post_ok(&self, path: &str, body: &Value) -> Result<(), VogtError> {
        let _ignored: Value = self.post_json(path, body)?;
        Ok(())
    }
}

fn decode_response<T: DeserializeOwned>(
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<T, VogtError> {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|err| VogtError::Network(err.to_string()))?;

    if !(200..300).contains(&status) {
        return Err(classify_http_error(status, &text, retry_after));
    }
    if text.trim().is_empty() {
        return serde_json::from_str::<T>("null")
            .map_err(|err| VogtError::Decode(format!("Empty response body: {err}")));
    }
    serde_json::from_str::<T>(&text)
        .map_err(|err| VogtError::Decode(format!("{err} (body: {})", truncate_body(&text))))
}

/// Map an HTTP error response into Vogt's honest typed error taxonomy.
pub fn classify_http_error(status: u16, body: &str, retry_after_secs: Option<u64>) -> VogtError {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let nested_error = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_object);
    let code = nested_error
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(Value::as_str)
        });
    let message = nested_error
        .and_then(|e| e.get("diagnosis").or_else(|| e.get("message")))
        .and_then(Value::as_str)
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|v| v.get("diagnosis").or_else(|| v.get("message")))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| truncate_body(body));

    match status {
        401 => VogtError::Unauthorized(message),
        403 => VogtError::Forbidden(message),
        503 if code == Some("front_door_busy") => VogtError::Busy {
            message,
            retry_after_secs,
        },
        502..=504 => VogtError::Unavailable { status, message },
        _ => VogtError::Http { status, message },
    }
}

fn truncate_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty response".to_string();
    }
    const LIMIT: usize = 240;
    if trimmed.chars().count() <= LIMIT {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(LIMIT).collect();
        out.push('…');
        out
    }
}

fn encode_query_component(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

impl VogtApi for HttpVogtClient {
    fn auth_check(&self) -> Result<AuthCheck, VogtError> {
        self.get_json("/api/auth/check")
    }

    fn operational_status(&self) -> Result<OperationalStatus, VogtError> {
        self.get_json("/api/status")
    }

    fn core_status(&self) -> Result<CoreStatus, VogtError> {
        self.get_json("/api/vogt/status")
    }

    fn place_metrics(&self) -> Result<PlaceMetrics, VogtError> {
        self.get_json("/api/vogt/place/metrics")
    }

    fn coverage(&self) -> Result<CoverageResult, VogtError> {
        self.get_json("/api/vogt/coverage")
    }

    fn sweep_sessions(&self) -> Result<SessionSweepResult, VogtError> {
        self.get_json("/api/vogt/sessions/sweep?mode=full&screen_lines=24")
    }

    fn session_screen(
        &self,
        engine_session_id: &str,
        scrollback_lines: usize,
    ) -> Result<SessionScreen, VogtError> {
        let id = encode_query_component(engine_session_id);
        let lines = scrollback_lines.min(2000);
        self.get_json(&format!(
            "/api/sessions/{id}/screen?scrollback_lines={lines}"
        ))
    }

    fn session_input(
        &self,
        engine_session_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), VogtError> {
        let id = encode_query_component(engine_session_id);
        self.post_ok(
            &format!("/api/sessions/{id}/input"),
            &json!({ "text": text, "submit": submit }),
        )
    }

    fn answer_session(
        &self,
        session_id: &str,
        option: usize,
        expect_question: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/sessions/answer",
            &json!({
                "id": session_id,
                "option": option,
                "expect_question": expect_question,
                "reason": reason,
            }),
        )
    }

    fn hibernate_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/sessions/hibernate",
            &json!({ "id": session_id, "reason": reason }),
        )
    }

    fn wake_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/sessions/wake",
            &json!({ "id": session_id, "reason": reason }),
        )
    }

    fn stop_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/sessions/stop",
            &json!({ "id": session_id, "reason": reason }),
        )
    }

    fn list_work(&self) -> Result<WorkListResult, VogtError> {
        self.get_json("/api/vogt/work?mode=full&limit=200")
    }

    fn get_work(&self, work_ref: &str) -> Result<WorkDetail, VogtError> {
        let encoded = encode_query_component(work_ref);
        self.get_json(&format!(
            "/api/vogt/work/get?ref={encoded}&mode=full&include=all"
        ))
    }

    fn transition_work(
        &self,
        work_ref: &str,
        to_state: &str,
        reason: &str,
    ) -> Result<WorkDetail, VogtError> {
        let reason = validate_reason(reason)?;
        self.post_json(
            "/api/vogt/work/transition",
            &json!({ "ref": work_ref, "to_state": to_state, "reason": reason }),
        )
    }

    fn comment_work(&self, work_ref: &str, body: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        if body.trim().is_empty() {
            return Err(VogtError::Validation(
                "Comment body cannot be empty.".to_string(),
            ));
        }
        self.post_ok(
            "/api/vogt/work/comment",
            &json!({ "ref": work_ref, "body": body.trim(), "reason": reason }),
        )
    }

    fn list_inbox(&self) -> Result<InboxListResult, VogtError> {
        self.get_json("/api/vogt/inbox")
    }

    fn archive_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/inbox/archive",
            &json!({ "entry_key": entry_key, "reason": reason }),
        )
    }

    fn restore_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/inbox/restore",
            &json!({ "entry_key": entry_key, "reason": reason }),
        )
    }

    fn resolve_drift(
        &self,
        drift_id: &str,
        resolution: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/drift/resolve",
            &json!({ "id": drift_id, "resolution": resolution, "reason": reason }),
        )
    }

    fn decide_grant(&self, grant_id: &str, decision: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/sessions/grants/decide",
            &json!({ "id": grant_id, "decision": decision, "reason": reason }),
        )
    }

    fn list_decisions(&self) -> Result<DecisionListResult, VogtError> {
        self.get_json("/api/vogt/decisions")
    }

    fn answer_decision(
        &self,
        decision_id: &str,
        label: &str,
        note: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/decisions/answer",
            &json!({
                "id": decision_id,
                "label": label,
                "note": note.trim(),
                "reason": reason,
            }),
        )
    }

    fn withdraw_decision(&self, decision_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        self.post_ok(
            "/api/vogt/decisions/withdraw",
            &json!({ "id": decision_id, "reason": reason }),
        )
    }
}

// ---------------------------------------------------------------------------
// In-memory Mock / Demo backend
// ---------------------------------------------------------------------------

struct MockStore {
    sessions: Vec<SessionSweepRow>,
    screens: BTreeMap<String, SessionScreen>,
    work_items: Vec<WorkItem>,
    comments: BTreeMap<String, Vec<WorkComment>>,
    inbox: InboxListResult,
    decisions: Vec<DecisionView>,
    forced_error: Option<VogtError>,
}

/// Deterministic in-memory [`VogtApi`] used by `--demo` preview mode and headless tests.
pub struct MockVogtClient {
    store: Mutex<MockStore>,
}

impl Default for MockVogtClient {
    fn default() -> Self {
        Self::demo()
    }
}

impl MockVogtClient {
    /// Create a richly populated demo workspace matching real Vogt data shapes.
    pub fn demo() -> Self {
        let sessions = vec![
            SessionSweepRow {
                attention: "approval".to_string(),
                attention_reason: "Agent is waiting for approval on a tool command".to_string(),
                session: SweepSession {
                    id: "ses_01DEMO_APPROVAL".to_string(),
                    engine_session_id: "11111111-2222-3333-4444-555555555551".to_string(),
                    name: Some("wi-5529-desktop-builder".to_string()),
                    project: Some("vogt".to_string()),
                    work_item: Some("WI-5529".to_string()),
                    work_item_title: Some(
                        "Implement Vogt desktop app using fluent-gpui".to_string(),
                    ),
                    work_item_state: Some("in_progress".to_string()),
                    linked: Some(true),
                    actor: "agent:session:ses_01DEMO_APPROVAL".to_string(),
                    cwd: "/home/vogt/Working/session".to_string(),
                    template: Some("agy".to_string()),
                    model: Some("gemini-pro".to_string()),
                    effort: Some("high".to_string()),
                    reason: "Build native Fluent 2 desktop client".to_string(),
                    started_at: "2026-12-12T19:45:00Z".to_string(),
                    activity: Some("awaiting-approval".to_string()),
                    alive: Some(true),
                    role: Some("worker".to_string()),
                    running: Some(SessionRunningInfo {
                        agent: Some("agy".to_string()),
                        model: Some("gemini-pro".to_string()),
                        effort: Some("high".to_string()),
                    }),
                    approval: Some(ApprovalPrompt {
                        question: "Run `cargo test` in desktop/?".to_string(),
                        command_excerpt: "cd desktop && cargo test --all-targets".to_string(),
                        kind: Some("approval".to_string()),
                        options: vec![
                            ApprovalOption {
                                number: 1,
                                label: "Yes, run once".to_string(),
                                selected: true,
                            },
                            ApprovalOption {
                                number: 2,
                                label: "No, deny".to_string(),
                                selected: false,
                            },
                        ],
                    }),
                    resources: Some(SessionResources {
                        rss_bytes: 512 * 1024 * 1024,
                        cpu_pct: 14.5,
                        processes: 4,
                        over_threshold: false,
                        memory_current: Some(760 * 1024 * 1024),
                        memory_max: Some(6 * 1024 * 1024 * 1024),
                        memory_warning: false,
                    }),
                    ..SweepSession::default()
                },
                screen_tail: vec![
                    "   Compiling vogt-desktop v0.1.0 (/home/vogt/Working/session/desktop)"
                        .to_string(),
                    "    Finished `dev` profile in 4.82s".to_string(),
                    "? Run `cargo test` in desktop/? [1: Yes / 2: No]".to_string(),
                ],
                ready: Some(false),
            },
            SessionSweepRow {
                attention: "blocked".to_string(),
                attention_reason: "Session reported it needs operator confirmation".to_string(),
                session: SweepSession {
                    id: "ses_01DEMO_BLOCKED".to_string(),
                    engine_session_id: "11111111-2222-3333-4444-555555555552".to_string(),
                    name: Some("wi-5410-migration-audit".to_string()),
                    project: Some("vogt".to_string()),
                    work_item: Some("WI-5410".to_string()),
                    work_item_title: Some("Verify SQLite schema migration parity".to_string()),
                    work_item_state: Some("blocked".to_string()),
                    linked: Some(true),
                    actor: "agent:session:ses_01DEMO_BLOCKED".to_string(),
                    cwd: "/home/vogt/Working/session".to_string(),
                    template: Some("claude".to_string()),
                    activity: Some("waiting-for-input".to_string()),
                    alive: Some(true),
                    role: Some("worker".to_string()),
                    blocked: Some(BlockedReport {
                        reason: "Waiting on decision dec_01DEMO_THEME before modifying defaults."
                            .to_string(),
                        items: vec!["WI-5410".to_string()],
                        since: "2026-12-12T19:52:00Z".to_string(),
                    }),
                    resources: Some(SessionResources {
                        rss_bytes: 290 * 1024 * 1024,
                        cpu_pct: 1.2,
                        processes: 2,
                        ..SessionResources::default()
                    }),
                    ..SweepSession::default()
                },
                screen_tail: vec![
                    "Reported blocked: waiting for operator decision dec_01DEMO_THEME.".to_string(),
                    "> ".to_string(),
                ],
                ready: Some(true),
            },
            SessionSweepRow {
                attention: "running".to_string(),
                attention_reason: "Oversight session actively supervising rust-2".to_string(),
                session: SweepSession {
                    id: "ses_01DEMO_OVERSIGHT".to_string(),
                    engine_session_id: "11111111-2222-3333-4444-555555555553".to_string(),
                    name: Some("oversight-rust-2".to_string()),
                    project: Some("vogt".to_string()),
                    work_item: Some("WI-5501".to_string()),
                    work_item_title: Some("Batch rust-2 lands and verify CI parity".to_string()),
                    work_item_state: Some("in_progress".to_string()),
                    linked: Some(true),
                    actor: "agent:session:ses_01DEMO_OVERSIGHT".to_string(),
                    cwd: "/home/vogt/Working/oversight".to_string(),
                    template: Some("codex".to_string()),
                    activity: Some("running".to_string()),
                    alive: Some(true),
                    role: Some("oversight".to_string()),
                    resources: Some(SessionResources {
                        rss_bytes: 410 * 1024 * 1024,
                        cpu_pct: 22.8,
                        processes: 3,
                        ..SessionResources::default()
                    }),
                    ..SweepSession::default()
                },
                screen_tail: vec![
                    "[oversight] Watching line rust-2 (3 active workers)".to_string(),
                    "[oversight] Next batch check in 120s".to_string(),
                ],
                ready: Some(false),
            },
            SessionSweepRow {
                attention: "hibernated".to_string(),
                attention_reason: "Hibernated after idle timeout (resumable)".to_string(),
                session: SweepSession {
                    id: "ses_01DEMO_HIBERNATED".to_string(),
                    engine_session_id: "11111111-2222-3333-4444-555555555554".to_string(),
                    name: Some("wi-5388-docs-pass".to_string()),
                    project: Some("vogt".to_string()),
                    work_item: Some("WI-5388".to_string()),
                    work_item_title: Some("Update ENGINE.md wire contract docs".to_string()),
                    work_item_state: Some("open".to_string()),
                    linked: Some(true),
                    actor: "agent:session:ses_01DEMO_HIBERNATED".to_string(),
                    cwd: "/home/vogt/Working/docs".to_string(),
                    template: Some("claude".to_string()),
                    activity: Some("hibernated".to_string()),
                    alive: Some(false),
                    role: Some("worker".to_string()),
                    ..SweepSession::default()
                },
                screen_tail: vec!["[hibernated] Session checkpoint saved cleanly.".to_string()],
                ready: Some(false),
            },
        ];

        let mut screens = BTreeMap::new();
        screens.insert(
            "11111111-2222-3333-4444-555555555551".to_string(),
            SessionScreen {
                id: "11111111-2222-3333-4444-555555555551".to_string(),
                cols: 100,
                rows: 24,
                scrollback: vec![
                    "$ g status".to_string(),
                    "line rust-2".to_string(),
                    "base c71f19f780e96".to_string(),
                    "$ cd desktop && cargo clippy --all-targets -- -D warnings".to_string(),
                ],
                lines: vec![
                    "   Compiling fluent-core v4.0.0".to_string(),
                    "   Compiling fluent-primitives v4.0.0".to_string(),
                    "   Compiling fluent-layout v4.0.0".to_string(),
                    "   Compiling vogt-desktop v0.1.0 (/home/vogt/Working/session/desktop)"
                        .to_string(),
                    "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.82s"
                        .to_string(),
                    "".to_string(),
                    "Permission requested: Run `cargo test` in desktop/?".to_string(),
                    "  [1] Yes, run once".to_string(),
                    "  [2] No, deny".to_string(),
                    "> ".to_string(),
                ],
                cursor: ScreenCursor {
                    row: 9,
                    col: 2,
                    visible: true,
                },
                title: Some("wi-5529-desktop-builder".to_string()),
                activity: "awaiting-approval".to_string(),
                alive: true,
                ready: false,
                approval: sessions[0].session.approval.clone(),
                blocked: None,
            },
        );
        screens.insert(
            "11111111-2222-3333-4444-555555555552".to_string(),
            SessionScreen {
                id: "11111111-2222-3333-4444-555555555552".to_string(),
                cols: 100,
                rows: 24,
                scrollback: vec!["$ uv run pytest tests/test_migration_parity.py".to_string()],
                lines: vec![
                    "tests/test_migration_parity.py ....                                      [100%]"
                        .to_string(),
                    "4 passed in 0.42s".to_string(),
                    "Blocked on dec_01DEMO_THEME — waiting for operator answer.".to_string(),
                    "$ ".to_string(),
                ],
                cursor: ScreenCursor {
                    row: 3,
                    col: 2,
                    visible: true,
                },
                title: Some("wi-5410-migration-audit".to_string()),
                activity: "waiting-for-input".to_string(),
                alive: true,
                ready: true,
                approval: None,
                blocked: sessions[1].session.blocked.clone(),
            },
        );
        screens.insert(
            "11111111-2222-3333-4444-555555555553".to_string(),
            SessionScreen {
                id: "11111111-2222-3333-4444-555555555553".to_string(),
                cols: 100,
                rows: 24,
                scrollback: vec![],
                lines: vec![
                    "[oversight] Supervising rust-2".to_string(),
                    "[oversight] 1 approval pending, 1 blocked worker, 1 running".to_string(),
                    "[oversight] Ready for batch PR when WI-5529 lands.".to_string(),
                ],
                cursor: ScreenCursor {
                    row: 2,
                    col: 52,
                    visible: true,
                },
                title: Some("oversight-rust-2".to_string()),
                activity: "running".to_string(),
                alive: true,
                ready: false,
                approval: None,
                blocked: None,
            },
        );

        let work_items = vec![
            WorkItem {
                id: "wrk_01M9NXZHV24KMVZBFS66A5SR7K".to_string(),
                r#ref: "WI-5529".to_string(),
                kind: "feature".to_string(),
                title: "Implement Vogt desktop app using fluent-gpui".to_string(),
                body: Some(
                    "Build a native Windows/Linux desktop client for Vogt using fluent-gpui, surfacing sessions, work items, inbox/decisions, and live terminal views."
                        .to_string(),
                ),
                state: "in_progress".to_string(),
                priority: "p2".to_string(),
                project_slug: Some("vogt".to_string()),
                origin: Some("created".to_string()),
                trust_state: Some("verified".to_string()),
                labels: vec!["desktop".to_string(), "fluent-gpui".to_string()],
                created_at: "2026-12-12T18:00:00Z".to_string(),
                updated_at: "2026-12-12T20:05:00Z".to_string(),
                ..WorkItem::default()
            },
            WorkItem {
                id: "wrk_01DEMO_5410".to_string(),
                r#ref: "WI-5410".to_string(),
                kind: "task".to_string(),
                title: "Verify SQLite schema migration parity across Python and Rust cores"
                    .to_string(),
                body: Some(
                    "Confirm fresh DB and upgraded DB produce identical schema versions and indexes."
                        .to_string(),
                ),
                state: "blocked".to_string(),
                priority: "p1".to_string(),
                project_slug: Some("vogt".to_string()),
                origin: Some("created".to_string()),
                trust_state: Some("unverified".to_string()),
                labels: vec!["storage".to_string(), "parity".to_string()],
                created_at: "2026-12-11T14:20:00Z".to_string(),
                updated_at: "2026-12-12T19:50:00Z".to_string(),
                ..WorkItem::default()
            },
            WorkItem {
                id: "wrk_01DEMO_5501".to_string(),
                r#ref: "WI-5501".to_string(),
                kind: "task".to_string(),
                title: "Batch rust-2 changes into main release candidate".to_string(),
                body: Some(
                    "Cut graft-mirror pr-batch once active desktop and parity tasks land."
                        .to_string(),
                ),
                state: "open".to_string(),
                priority: "p1".to_string(),
                project_slug: Some("vogt".to_string()),
                origin: Some("created".to_string()),
                trust_state: Some("verified".to_string()),
                labels: vec!["release".to_string()],
                created_at: "2026-12-10T09:15:00Z".to_string(),
                updated_at: "2026-12-12T17:30:00Z".to_string(),
                ..WorkItem::default()
            },
            WorkItem {
                id: "wrk_01DEMO_5388".to_string(),
                r#ref: "WI-5388".to_string(),
                kind: "bug".to_string(),
                title: "Fix stale SSE indicator after network resume".to_string(),
                body: Some(
                    "Reconnect backoff should surface honest reconnecting status while stream is down."
                        .to_string(),
                ),
                state: "done".to_string(),
                priority: "p2".to_string(),
                project_slug: Some("vogt".to_string()),
                origin: Some("created".to_string()),
                trust_state: Some("verified".to_string()),
                labels: vec!["reliability".to_string()],
                created_at: "2026-12-09T11:00:00Z".to_string(),
                updated_at: "2026-12-12T12:10:00Z".to_string(),
                ..WorkItem::default()
            },
        ];

        let mut comments = BTreeMap::new();
        comments.insert(
            "WI-5529".to_string(),
            vec![WorkComment {
                id: "cmt_01DEMO_1".to_string(),
                kind: Some("note".to_string()),
                author_identity_ref: Some("person:operator".to_string()),
                body: "Pin fluent-gpui to rev a7ba5ddd84aa128a0b88b728f37a4d52767f1f21 and include headless GPUI tests."
                    .to_string(),
                created_at: "2026-12-12T19:00:00Z".to_string(),
            }],
        );

        let mut coverage = BTreeMap::new();
        coverage.insert(
            "agent".to_string(),
            InboxSourceCoverage {
                status: "current".to_string(),
                count: 2,
                observed_at: Some("2026-12-12T20:08:00Z".to_string()),
                detail: None,
            },
        );
        coverage.insert(
            "drift".to_string(),
            InboxSourceCoverage {
                status: "current".to_string(),
                count: 1,
                observed_at: Some("2026-12-12T20:05:00Z".to_string()),
                detail: None,
            },
        );
        coverage.insert(
            "github".to_string(),
            InboxSourceCoverage {
                status: "unconfigured".to_string(),
                count: 0,
                observed_at: None,
                detail: Some("No GitHub account linked (demo mode)".to_string()),
            },
        );

        let inbox = InboxListResult {
            entries: vec![
                InboxEntry {
                    entry_key: "agent:decision:dec_01DEMO_THEME".to_string(),
                    source: "agent".to_string(),
                    kind: "decision_pending".to_string(),
                    occurred_at: Some("2026-12-12T19:52:00Z".to_string()),
                    title: "Decision requested: Default desktop theme mode".to_string(),
                    summary: Some(
                        "Agent ses_01DEMO_BLOCKED asked whether to default to Dark or System theme."
                            .to_string(),
                    ),
                    project_slug: Some("vogt".to_string()),
                    work_item_ref: Some("WI-5529".to_string()),
                    session_id: Some("ses_01DEMO_BLOCKED".to_string()),
                    freshness: Some("live".to_string()),
                    triage_state: Some("active".to_string()),
                    action: Some(InboxAction {
                        kind: Some("decision".to_string()),
                        decision_id: Some("dec_01DEMO_THEME".to_string()),
                        ..InboxAction::default()
                    }),
                    ..InboxEntry::default()
                },
                InboxEntry {
                    entry_key: "agent:grant:grt_01DEMO_MCP".to_string(),
                    source: "agent".to_string(),
                    kind: "grant_requested".to_string(),
                    occurred_at: Some("2026-12-12T19:58:00Z".to_string()),
                    title: "Session grant requested: cadastre MCP access".to_string(),
                    summary: Some(
                        "Worker wi-5529-desktop-builder requested read-only cadastre MCP."
                            .to_string(),
                    ),
                    project_slug: Some("vogt".to_string()),
                    work_item_ref: Some("WI-5529".to_string()),
                    session_id: Some("ses_01DEMO_APPROVAL".to_string()),
                    freshness: Some("live".to_string()),
                    triage_state: Some("active".to_string()),
                    action: Some(InboxAction {
                        kind: Some("grant".to_string()),
                        grant_id: Some("grt_01DEMO_MCP".to_string()),
                        approvable: Some(true),
                        ..InboxAction::default()
                    }),
                    ..InboxEntry::default()
                },
                InboxEntry {
                    entry_key: "drift:drf_01DEMO_BRANCH".to_string(),
                    source: "drift".to_string(),
                    kind: "branch_mismatch".to_string(),
                    occurred_at: Some("2026-12-12T19:40:00Z".to_string()),
                    title: "Drift: WI-5410 declared branch differs from observed HEAD".to_string(),
                    summary: Some(
                        "Observed branch wi-5410-sqlite-parity while declared branch is wi-5410."
                            .to_string(),
                    ),
                    project_slug: Some("vogt".to_string()),
                    work_item_ref: Some("WI-5410".to_string()),
                    freshness: Some("current".to_string()),
                    triage_state: Some("active".to_string()),
                    action: Some(InboxAction {
                        kind: Some("drift".to_string()),
                        drift_id: Some("drf_01DEMO_BRANCH".to_string()),
                        ..InboxAction::default()
                    }),
                    ..InboxEntry::default()
                },
            ],
            snapshot_at: "2026-12-12T20:09:00Z".to_string(),
            coverage,
            counts: BTreeMap::from([("active".to_string(), 3)]),
            engine_status: Some("available".to_string()),
            engine_detail: None,
        };

        let decisions = vec![
            DecisionView {
                id: "dec_01DEMO_THEME".to_string(),
                asker: "agent:session:ses_01DEMO_BLOCKED".to_string(),
                asker_session: Some("11111111-2222-3333-4444-555555555552".to_string()),
                work_item: Some("WI-5529".to_string()),
                question: "Which default theme should vogt-desktop launch with?".to_string(),
                options: vec![
                    DecisionOption {
                        label: "Dark Fluent 2".to_string(),
                        description: "Matches FluentApp default and Vogt PWA dark chrome."
                            .to_string(),
                        recommended: true,
                    },
                    DecisionOption {
                        label: "Follow OS Theme".to_string(),
                        description: "Automatically switch between light and dark with OS settings."
                            .to_string(),
                        recommended: false,
                    },
                ],
                context: "Users can still toggle Dark/Light live in the top command bar or pass --light / --system-theme.".to_string(),
                state: "pending".to_string(),
                answer: None,
                answered_by: None,
                created_at: "2026-12-12T19:52:00Z".to_string(),
                answered_at: None,
                expires_at: "2026-12-13T19:52:00Z".to_string(),
                reason: "Align desktop visual defaults with operator preference".to_string(),
            },
            DecisionView {
                id: "dec_01DEMO_DONE".to_string(),
                asker: "agent:session:ses_01DEMO_OVERSIGHT".to_string(),
                asker_session: Some("11111111-2222-3333-4444-555555555553".to_string()),
                work_item: Some("WI-5501".to_string()),
                question: "Keep desktop workspace separate from engine/Cargo.toml?".to_string(),
                options: vec![
                    DecisionOption {
                        label: "Separate desktop/ workspace".to_string(),
                        description: "Keeps engine cargo-deny and Docker builds unaffected."
                            .to_string(),
                        recommended: true,
                    },
                    DecisionOption {
                        label: "Member of engine/".to_string(),
                        description: "Shares engine lockfile (conflicts with deny.toml git policy)."
                            .to_string(),
                        recommended: false,
                    },
                ],
                context: "engine/ uses deny.toml with unknown-git = deny.".to_string(),
                state: "answered".to_string(),
                answer: Some(DecisionAnswer {
                    label: "Separate desktop/ workspace".to_string(),
                    note: "Matches voice/ layout at repo root.".to_string(),
                }),
                answered_by: Some("person:operator".to_string()),
                created_at: "2026-12-12T18:30:00Z".to_string(),
                answered_at: Some("2026-12-12T18:45:00Z".to_string()),
                expires_at: "2026-12-13T18:30:00Z".to_string(),
                reason: "Workspace architecture check".to_string(),
            },
        ];

        Self {
            store: Mutex::new(MockStore {
                sessions,
                screens,
                work_items,
                comments,
                inbox,
                decisions,
                forced_error: None,
            }),
        }
    }

    /// Force subsequent calls to fail with `err` (useful for testing honest outage UI).
    pub fn set_forced_error(&self, err: Option<VogtError>) {
        if let Ok(mut guard) = self.store.lock() {
            guard.forced_error = err;
        }
    }

    fn check_error(store: &MockStore) -> Result<(), VogtError> {
        if let Some(err) = &store.forced_error {
            return Err(err.clone());
        }
        Ok(())
    }
}

impl VogtApi for MockVogtClient {
    fn auth_check(&self) -> Result<AuthCheck, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(AuthCheck {
            ok: true,
            version: "0.14.0-demo".to_string(),
            product_version: "0.14.0-demo".to_string(),
            storage: ServerStorageStatus {
                state_dir: "/var/lib/vogt-engine".to_string(),
                workspace_root: "/home/vogt/Working".to_string(),
            },
            identity: AuthIdentity {
                name: "person:demo-operator".to_string(),
                scopes: vec!["admin".to_string()],
                capabilities: vec![
                    "sessions".to_string(),
                    "vogt-write".to_string(),
                    "history".to_string(),
                ],
            },
        })
    }

    fn operational_status(&self) -> Result<OperationalStatus, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(OperationalStatus {
            version: "0.14.0-demo".to_string(),
            rustc_version: "1.100.0".to_string(),
            product_version: "0.14.0-demo".to_string(),
            source_ref: "rust-2".to_string(),
            git_sha: "c71f19f780e96".to_string(),
            session_count: store.sessions.len(),
            push_subscription_count: 1,
            gui_process_count: 0,
            history: HistoryStatus {
                enabled: true,
                archived_session_count: Some(42),
                log_file_count: Some(42),
                log_bytes: Some(18 * 1024 * 1024),
            },
            agent_tasks: AgentTaskStorageStatus {
                task_count: 3,
                prompt_file_count: 12,
                prompt_bytes: 96 * 1024,
            },
            auth_broker: AuthBrokerStatus {
                auto_agent_auth: true,
                helper: "vogt-agent-auth".to_string(),
                degraded_session_count: 0,
            },
            storage: ServerStorageStatus {
                state_dir: "/var/lib/vogt-engine".to_string(),
                workspace_root: "/home/vogt/Working".to_string(),
            },
            disk: DiskStatus {
                path: "/home/vogt/Working".to_string(),
                total_bytes: 200 * 1024 * 1024 * 1024,
                free_bytes: 124 * 1024 * 1024 * 1024,
                used_percent: 38,
                threshold_percent: 85,
                needs_attention: false,
            },
            event_lag: BTreeMap::new(),
        })
    }

    fn core_status(&self) -> Result<CoreStatus, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let mut counts = BTreeMap::new();
        counts.insert("projects".to_string(), json!(4));
        counts.insert("work_items".to_string(), json!(store.work_items.len()));
        counts.insert("sessions".to_string(), json!(store.sessions.len()));
        counts.insert("decisions".to_string(), json!(store.decisions.len()));
        Ok(CoreStatus {
            vogt_version: "0.14.0-demo".to_string(),
            instance_id: "inst_01DEMO_LOCAL".to_string(),
            data_dir: "/var/lib/vogt-core".to_string(),
            principal: "person:demo-operator".to_string(),
            revision: 1284,
            declared_schema_version: 29,
            observed_schema_version: 14,
            counts,
        })
    }

    fn place_metrics(&self) -> Result<PlaceMetrics, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let active_inbox = store
            .inbox
            .entries
            .iter()
            .filter(|e| e.triage_state.as_deref().unwrap_or("active") == "active")
            .count() as u64;
        Ok(PlaceMetrics {
            inbox_active: Some(active_inbox),
            inbox_active_unfiltered: Some(active_inbox),
            projects_total: Some(4),
            work_total: Some(store.work_items.len() as u64),
            backlog_total_considered: Some(store.work_items.len() as u64),
            drift_present: Some(true),
            revision: Some(1284),
            generated_at: Some("2026-12-12T20:09:00Z".to_string()),
        })
    }

    fn coverage(&self) -> Result<CoverageResult, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(CoverageResult {
            collectors: vec![
                CoverageEntry {
                    collector: "git_local".to_string(),
                    status: "current".to_string(),
                    last_swept_at: Some("2026-12-12T20:05:00Z".to_string()),
                    age_seconds: Some(240.0),
                    projects: 4,
                },
                CoverageEntry {
                    collector: "github".to_string(),
                    status: "unconfigured".to_string(),
                    last_swept_at: None,
                    age_seconds: None,
                    projects: 0,
                },
            ],
            swept_project_ids: vec!["prj_vogt".to_string()],
            unswept_project_ids: vec![],
        })
    }

    fn sweep_sessions(&self) -> Result<SessionSweepResult, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let mut counts = BTreeMap::new();
        for row in &store.sessions {
            *counts.entry(row.attention.clone()).or_insert(0) += 1;
        }
        Ok(SessionSweepResult {
            rows: store.sessions.clone(),
            counts,
            swept_at: "2026-12-12T20:09:30Z".to_string(),
            engine: Some("available".to_string()),
        })
    }

    fn session_screen(
        &self,
        engine_session_id: &str,
        _scrollback_lines: usize,
    ) -> Result<SessionScreen, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        store
            .screens
            .get(engine_session_id)
            .cloned()
            .ok_or_else(|| VogtError::Http {
                status: 404,
                message: format!("No screen available for session {engine_session_id}"),
            })
    }

    fn session_input(
        &self,
        engine_session_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), VogtError> {
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let screen = store
            .screens
            .get_mut(engine_session_id)
            .ok_or_else(|| VogtError::Http {
                status: 404,
                message: format!("Session {engine_session_id} not found"),
            })?;
        let line = if submit {
            format!("> {text}")
        } else {
            text.to_string()
        };
        screen.lines.push(line);
        screen.cursor.row = screen.lines.len().saturating_sub(1) as u16;
        screen.cursor.col = 0;
        Ok(())
    }

    fn answer_session(
        &self,
        session_id: &str,
        option: usize,
        _expect_question: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let mut engine_id = None;
        for row in &mut store.sessions {
            if row.session.core_id() == session_id || row.session.engine_id() == session_id {
                row.attention = "running".to_string();
                row.attention_reason = format!("Answered option {option}");
                row.session.activity = Some("running".to_string());
                row.session.approval = None;
                engine_id = Some(row.session.engine_id().to_string());
            }
        }
        if let Some(eid) = engine_id {
            if let Some(screen) = store.screens.get_mut(&eid) {
                screen.activity = "running".to_string();
                screen.approval = None;
                screen
                    .lines
                    .push(format!("[operator answered option {option}]"));
            }
        }
        Ok(())
    }

    fn hibernate_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for row in &mut store.sessions {
            if row.session.core_id() == session_id || row.session.engine_id() == session_id {
                row.attention = "hibernated".to_string();
                row.attention_reason = format!("Hibernated: {reason}");
                row.session.activity = Some("hibernated".to_string());
                row.session.alive = Some(false);
            }
        }
        Ok(())
    }

    fn wake_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for row in &mut store.sessions {
            if row.session.core_id() == session_id || row.session.engine_id() == session_id {
                row.attention = "running".to_string();
                row.attention_reason = format!("Woken: {reason}");
                row.session.activity = Some("running".to_string());
                row.session.alive = Some(true);
            }
        }
        Ok(())
    }

    fn stop_session(&self, session_id: &str, reason: &str) -> Result<(), VogtError> {
        let reason = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for row in &mut store.sessions {
            if row.session.core_id() == session_id || row.session.engine_id() == session_id {
                row.attention = "exited".to_string();
                row.attention_reason = format!("Stopped: {reason}");
                row.session.activity = Some("stopped".to_string());
                row.session.alive = Some(false);
            }
        }
        Ok(())
    }

    fn list_work(&self) -> Result<WorkListResult, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(WorkListResult {
            total: Some(store.work_items.len()),
            items: store.work_items.clone(),
            next_offset: None,
        })
    }

    fn get_work(&self, work_ref: &str) -> Result<WorkDetail, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let item = store
            .work_items
            .iter()
            .find(|w| w.r#ref == work_ref)
            .cloned()
            .ok_or_else(|| VogtError::Http {
                status: 404,
                message: format!("Work item {work_ref} not found"),
            })?;
        let comments = store.comments.get(work_ref).cloned().unwrap_or_default();
        let sessions = store
            .sessions
            .iter()
            .filter(|row| row.session.work_item.as_deref() == Some(work_ref))
            .map(|row| row.session.clone())
            .collect();
        let git = Some(WorkItemGitStory {
            phase: "branch_active".to_string(),
            workflow_state: item.state.clone(),
            pull_request: (work_ref == "WI-5501").then(|| WorkItemPullRequest {
                number: 412,
                state: "open".to_string(),
                title: Some("Batch rust-2 changes".to_string()),
                url: None,
                checks: Some("green".to_string()),
            }),
        });
        Ok(WorkDetail {
            item,
            comments,
            sessions,
            git,
        })
    }

    fn transition_work(
        &self,
        work_ref: &str,
        to_state: &str,
        reason: &str,
    ) -> Result<WorkDetail, VogtError> {
        let _ = validate_reason(reason)?;
        {
            let mut store = self.store.lock().expect("mock lock");
            Self::check_error(&store)?;
            let item = store
                .work_items
                .iter_mut()
                .find(|w| w.r#ref == work_ref)
                .ok_or_else(|| VogtError::Http {
                    status: 404,
                    message: format!("Work item {work_ref} not found"),
                })?;
            item.state = to_state.to_string();
        }
        self.get_work(work_ref)
    }

    fn comment_work(&self, work_ref: &str, body: &str, reason: &str) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        if body.trim().is_empty() {
            return Err(VogtError::Validation(
                "Comment body cannot be empty.".to_string(),
            ));
        }
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let list = store.comments.entry(work_ref.to_string()).or_default();
        list.push(WorkComment {
            id: format!("cmt_demo_{}", list.len() + 1),
            kind: Some("note".to_string()),
            author_identity_ref: Some("person:demo-operator".to_string()),
            body: body.trim().to_string(),
            created_at: "2026-12-12T20:10:00Z".to_string(),
        });
        Ok(())
    }

    fn list_inbox(&self) -> Result<InboxListResult, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(store.inbox.clone())
    }

    fn archive_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for entry in &mut store.inbox.entries {
            if entry.entry_key == entry_key {
                entry.triage_state = Some("archived".to_string());
            }
        }
        Ok(())
    }

    fn restore_inbox(&self, entry_key: &str, reason: &str) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for entry in &mut store.inbox.entries {
            if entry.entry_key == entry_key {
                entry.triage_state = Some("active".to_string());
            }
        }
        Ok(())
    }

    fn resolve_drift(
        &self,
        drift_id: &str,
        _resolution: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for entry in &mut store.inbox.entries {
            if entry.action.as_ref().and_then(|a| a.drift_id.as_deref()) == Some(drift_id) {
                entry.triage_state = Some("archived".to_string());
            }
        }
        Ok(())
    }

    fn decide_grant(&self, grant_id: &str, _decision: &str, reason: &str) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        for entry in &mut store.inbox.entries {
            if entry.action.as_ref().and_then(|a| a.grant_id.as_deref()) == Some(grant_id) {
                entry.triage_state = Some("archived".to_string());
            }
        }
        Ok(())
    }

    fn list_decisions(&self) -> Result<DecisionListResult, VogtError> {
        let store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        Ok(DecisionListResult {
            decisions: store.decisions.clone(),
        })
    }

    fn answer_decision(
        &self,
        decision_id: &str,
        label: &str,
        note: &str,
        reason: &str,
    ) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let decision = store
            .decisions
            .iter_mut()
            .find(|d| d.id == decision_id)
            .ok_or_else(|| VogtError::Http {
                status: 404,
                message: format!("Decision {decision_id} not found"),
            })?;
        decision.state = "answered".to_string();
        decision.answer = Some(DecisionAnswer {
            label: label.to_string(),
            note: note.trim().to_string(),
        });
        decision.answered_by = Some("person:demo-operator".to_string());
        decision.answered_at = Some("2026-12-12T20:10:00Z".to_string());
        Ok(())
    }

    fn withdraw_decision(&self, decision_id: &str, reason: &str) -> Result<(), VogtError> {
        let _ = validate_reason(reason)?;
        let mut store = self.store.lock().expect("mock lock");
        Self::check_error(&store)?;
        let decision = store
            .decisions
            .iter_mut()
            .find(|d| d.id == decision_id)
            .ok_or_else(|| VogtError::Http {
                status: 404,
                message: format!("Decision {decision_id} not found"),
            })?;
        decision.state = "withdrawn".to_string();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_http_errors_honestly() {
        assert_eq!(
            classify_http_error(
                401,
                r#"{"error":{"code":"unauthorized","diagnosis":"Token revoked"}}"#,
                None,
            ),
            VogtError::Unauthorized("Token revoked".to_string())
        );

        assert_eq!(
            classify_http_error(
                503,
                r#"{"error":{"code":"front_door_busy","message":"Too many in-flight core calls"}}"#,
                Some(3),
            ),
            VogtError::Busy {
                message: "Too many in-flight core calls".to_string(),
                retry_after_secs: Some(3),
            }
        );

        assert_eq!(
            classify_http_error(
                503,
                r#"{"error":{"message":"vogt-core unreachable"}}"#,
                None
            ),
            VogtError::Unavailable {
                status: 503,
                message: "vogt-core unreachable".to_string(),
            }
        );

        assert_eq!(
            classify_http_error(403, r#"{"error":{"message":"person_required"}}"#, None),
            VogtError::Forbidden("person_required".to_string())
        );
    }

    #[test]
    fn audited_writes_require_non_empty_reason() {
        let mock = MockVogtClient::demo();
        assert!(matches!(
            mock.transition_work("WI-5529", "done", "   "),
            Err(VogtError::Validation(_))
        ));
        assert!(matches!(
            mock.answer_decision("dec_01DEMO_THEME", "Dark Fluent 2", "", ""),
            Err(VogtError::Validation(_))
        ));
        assert!(matches!(
            mock.archive_inbox("agent:decision:dec_01DEMO_THEME", ""),
            Err(VogtError::Validation(_))
        ));
    }

    #[test]
    fn mock_mutations_update_state_consistently() {
        let mock = MockVogtClient::demo();

        let updated = mock
            .transition_work("WI-5529", "done", "All desktop tests pass")
            .expect("transition succeeds");
        assert_eq!(updated.item.state, "done");

        mock.comment_work("WI-5529", "Verified locally", "Add handoff note")
            .expect("comment succeeds");
        let detail = mock.get_work("WI-5529").expect("detail");
        assert_eq!(detail.comments.len(), 2);

        mock.answer_decision(
            "dec_01DEMO_THEME",
            "Dark Fluent 2",
            "Agreed",
            "Operator decision",
        )
        .expect("decision answer succeeds");
        let list = mock.list_decisions().expect("decisions");
        let answered = list
            .decisions
            .iter()
            .find(|d| d.id == "dec_01DEMO_THEME")
            .expect("found");
        assert_eq!(answered.state, "answered");
        assert_eq!(
            answered.answer.as_ref().map(|a| a.label.as_str()),
            Some("Dark Fluent 2")
        );

        mock.session_input("11111111-2222-3333-4444-555555555552", "ls -la", true)
            .expect("input succeeds");
        let screen = mock
            .session_screen("11111111-2222-3333-4444-555555555552", 100)
            .expect("screen");
        assert_eq!(screen.lines.last().map(String::as_str), Some("> ls -la"));
    }

    #[test]
    fn parses_sse_data_lines() {
        assert_eq!(parse_sse_data_line(": heartbeat"), None);
        assert_eq!(parse_sse_data_line("event: message"), None);
        assert_eq!(
            parse_sse_data_line(
                r#"data: {"type":"vogt-changed","kind":"work.updated","entity_kind":"work_item","entity_id":"wrk_1","seq":9}"#
            ),
            Some(ServerEvent::VogtChanged {
                kind: "work.updated".to_string(),
                entity_kind: "work_item".to_string(),
                entity_id: "wrk_1".to_string(),
                seq: 9,
            })
        );
    }
}
