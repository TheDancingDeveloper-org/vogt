//! The error taxonomy. Ports `src/vogt/errors.py`.
//!
//! Adapters translate these into exit codes, HTTP statuses and MCP payloads.
//! The HTTP body is `{"error": {"code", "message"}}` (`adapters/http/app.py`);
//! `code` and `http_status` are what that handler reads. A subclass keeps its
//! parent's status unless it sets its own, which is how `InvalidParams` is 422
//! while every other `InvalidRequest` is 400.

use std::fmt;

/// One deliberate failure. The string is the message, `str(exc)` in Python.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "AlreadyInitialized, ImportParityRefused and MigrationLocked keep the Python error table; nothing constructs them yet"
    )
)]
pub enum VogtError {
    NotInitialized(String),
    AlreadyInitialized(String),
    NotFound(String),
    Conflict(String),
    BypassRefused(String),
    RoleRefused(String),
    GrantRefused(String),
    /// An agent asked to force a workspace removal (WI-1325).
    CleanRefused(String),
    /// A verdict or verification from someone not allowed to post it (WI-1319).
    CommentRefused(String),
    /// A `work.land` the landing rule does not allow (WI-1328).
    LandRefused(String),
    /// A session tried to post a report as another session (WI-2039).
    ReportRefused(String),
    /// An engine session names no person, and one is required (WI-983).
    PersonRequired(String),
    /// The same refusal as `PersonRequired`, handed back as an escalation
    /// (WI-996): the prompt is in the Inbox for a person. `details` carries the
    /// facts beside the message (`outcome`, the escalation and Inbox keys, the
    /// recommendation) and is `code` `person_required` on the wire.
    Escalated {
        message: String,
        details: Box<serde_json::Value>,
    },
    EngineOnly(String),
    InvalidRequest(String),
    /// A parameter-validation failure (`invalid_request`, 400) that carries the
    /// structured report beside its text, so the transports read the report off
    /// the error itself rather than from ambient state (WI-4620).
    InvalidArguments(Box<ValidationReport>),
    InstallClosed(String),
    LoginThrottled(String),
    InvalidCursor(String),
    ForgeAccountsNotConfigured(String),
    ImportParityRefused(String),
    ImportWorkingTreeDirty(String),
    ImportBranchDiverged(String),
    PublishRefused(String),
    PublishSourceInvalid(String),
    PublishWorkingTreeDirty(String),
    PublishNonFastForward(String),
    RemoteRepoExists(String),
    NotLinked(String),
    LinkRefused(String),
    UpstreamWriteRefused(String),
    UpstreamWriteFailed(String),
    InboxEntryNotFound(String),
    InvalidTriageState(String),
    PreferenceVersionConflict(String),
    CharterVersionConflict(String),
    InvalidPreference(String),
    InvalidSnooze(String),
    MissingReason(String),
    InvalidParams(String),
    /// A start's model is one the project or the template will not run (WI-1590).
    PolicyRefused(String),
    MigrationError(String),
    MigrationLocked(String),
    /// SQLite reported the database busy or locked past its busy timeout.
    /// Transient: 503 with `Retry-After`.
    StorageBusy(String),
    /// The session engine did not answer or refused the credential
    /// (`adapters/engine/client.py`). Optional by design: callers degrade, they
    /// do not crash. 502, the same status as every other upstream adapter.
    EngineUnavailable(String),
    /// `git` is missing, failed, or could not reach the remote
    /// (`adapters/git/clone.py`).
    GitUnavailable(String),
    /// git ran and exited non-zero. A subclass of `GitUnavailable` that keeps
    /// its parent's code and status, because "git said no" and "git could not
    /// be run" mean opposite things to a caller reading a checkout.
    GitCommandFailed(String),
    /// GitHub did not answer or refused the credential (`adapters/github/client.py`).
    GitHubUnavailable(String),
    GitHubRateLimited(String),
    /// A peer instance could not be reached, refused, or answered nonsense
    /// (`adapters/peer.py`). `status` is `unreachable`, `refused` or
    /// `invalid_response`.
    PeerUnavailable {
        status: String,
        message: String,
    },
    /// The Forgejo instance did not answer or refused the credential
    /// (`adapters/forgejo/client.py`).
    ForgejoUnavailable(String),
    /// `TransitionRejected` in `core/workflow.py`. The message already starts
    /// with the rule, and `rule` is the field the workflow tests read.
    TransitionRejected {
        rule: String,
        message: String,
    },
    /// No usable credential was presented (`services/auth.py`).
    Unauthenticated(String),
    /// A presented bearer was refused, with its diagnosis beside the message
    /// (WI-5135): `reason_code`, and for a token whose hash matched a row,
    /// when it was revoked or expired. `code` `unauthenticated`, 401, exactly
    /// as `Unauthenticated`; the details are flattened into the envelope.
    TokenRejected {
        message: String,
        details: Box<serde_json::Value>,
    },
    /// A valid principal that does not hold the required scope.
    Forbidden(String),
    /// A collector raised rather than returning findings (`collectors/base.py`).
    CollectorFailed(String),
    /// An operation the Rust build does not serve. Same code as
    /// `InvalidRequest` (`invalid_request`); the status is 501, which the HTTP
    /// adapter used to sniff out of the message text.
    NotImplemented(String),
    /// A forge write was refused with this HTTP status. The message stays the
    /// sentence the client already reports, so callers that still read it see
    /// the same text. `create_repo` matches the status, not the digits.
    ForgeHttpStatus {
        status: u16,
        /// Which forge refused. `create_repo` maps a status that is not the
        /// "already exists" one (409/422) to that forge's own unavailable
        /// error, the way Python re-raises `GitHubUnavailable` or
        /// `ForgejoUnavailable`. A status with no forge stays
        /// `upstream_write_failed`.
        forge: Option<Forge>,
        message: String,
    },
}

/// Which forge a `ForgeHttpStatus` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forge {
    GitHub,
    Forgejo,
}

impl VogtError {
    /// The structured facts beside the message (WI-996: an escalated refusal's
    /// keys), `None` for every other error.
    pub fn details(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Escalated { details, .. } | Self::TokenRejected { details, .. } => {
                Some(&**details)
            }
            _ => None,
        }
    }

    /// The `error` object a transport returns: `code` and `message`, then the
    /// details flattened beside them, as Python's transports write them.
    pub fn error_object(&self, code: &str, message: &str) -> serde_json::Value {
        let mut object = serde_json::json!({"code": code, "message": message});
        if let (Some(target), Some(details)) = (
            object.as_object_mut(),
            self.details().and_then(serde_json::Value::as_object),
        ) {
            for (key, value) in details {
                target.insert(key.clone(), value.clone());
            }
        }
        object
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Escalated { message, .. } | Self::TokenRejected { message, .. } => message,
            Self::InvalidArguments(report) => &report.text,
            Self::NotInitialized(m)
            | Self::AlreadyInitialized(m)
            | Self::NotFound(m)
            | Self::Conflict(m)
            | Self::BypassRefused(m)
            | Self::RoleRefused(m)
            | Self::GrantRefused(m)
            | Self::CleanRefused(m)
            | Self::CommentRefused(m)
            | Self::LandRefused(m)
            | Self::ReportRefused(m)
            | Self::PersonRequired(m)
            | Self::EngineOnly(m)
            | Self::InvalidRequest(m)
            | Self::InstallClosed(m)
            | Self::LoginThrottled(m)
            | Self::InvalidCursor(m)
            | Self::ForgeAccountsNotConfigured(m)
            | Self::ImportParityRefused(m)
            | Self::ImportWorkingTreeDirty(m)
            | Self::ImportBranchDiverged(m)
            | Self::PublishRefused(m)
            | Self::PublishSourceInvalid(m)
            | Self::PublishWorkingTreeDirty(m)
            | Self::PublishNonFastForward(m)
            | Self::RemoteRepoExists(m)
            | Self::NotLinked(m)
            | Self::LinkRefused(m)
            | Self::UpstreamWriteRefused(m)
            | Self::UpstreamWriteFailed(m)
            | Self::InboxEntryNotFound(m)
            | Self::InvalidTriageState(m)
            | Self::PreferenceVersionConflict(m)
            | Self::CharterVersionConflict(m)
            | Self::InvalidPreference(m)
            | Self::InvalidSnooze(m)
            | Self::MissingReason(m)
            | Self::InvalidParams(m)
            | Self::PolicyRefused(m)
            | Self::MigrationError(m)
            | Self::NotImplemented(m)
            | Self::MigrationLocked(m)
            | Self::StorageBusy(m)
            | Self::EngineUnavailable(m)
            | Self::GitUnavailable(m)
            | Self::GitCommandFailed(m)
            | Self::GitHubRateLimited(m)
            | Self::GitHubUnavailable(m)
            | Self::ForgejoUnavailable(m) => m,
            Self::PeerUnavailable { message, .. }
            | Self::TransitionRejected { message, .. }
            | Self::ForgeHttpStatus { message, .. }
            | Self::Unauthenticated(message)
            | Self::Forbidden(message)
            | Self::CollectorFailed(message) => message,
        }
    }

    /// Stable machine-readable code, the `code` class attribute in Python.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInitialized(_) => "not_initialized",
            Self::AlreadyInitialized(_) => "already_initialized",
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::BypassRefused(_) => "bypass_refused",
            Self::RoleRefused(_) => "role_refused",
            Self::GrantRefused(_) => "grant_refused",
            Self::CleanRefused(_) => "clean_refused",
            Self::CommentRefused(_) => "comment_refused",
            Self::LandRefused(_) => "land_refused",
            Self::ReportRefused(_) => "report_refused",
            Self::PersonRequired(_) | Self::Escalated { .. } => "person_required",
            Self::EngineOnly(_) => "engine_only",
            Self::InvalidRequest(_) | Self::InvalidArguments(_) => "invalid_request",
            Self::InstallClosed(_) => "install_closed",
            Self::LoginThrottled(_) => "login_throttled",
            Self::InvalidCursor(_) => "invalid_cursor",
            Self::ForgeAccountsNotConfigured(_) => "forge_accounts_not_configured",
            Self::ImportParityRefused(_) => "import_parity_refused",
            Self::ImportWorkingTreeDirty(_) => "import_working_tree_dirty",
            Self::ImportBranchDiverged(_) => "import_branch_diverged",
            Self::PublishRefused(_) => "forge_publish_refused",
            Self::PublishSourceInvalid(_) => "publish_source_invalid",
            Self::PublishWorkingTreeDirty(_) => "publish_working_tree_dirty",
            Self::PublishNonFastForward(_) => "publish_non_fast_forward",
            Self::RemoteRepoExists(_) => "remote_repo_exists",
            Self::NotLinked(_) => "project_not_linked",
            Self::LinkRefused(_) => "forge_link_refused",
            Self::UpstreamWriteRefused(_) => "upstream_write_refused",
            Self::UpstreamWriteFailed(_) => "upstream_write_failed",
            Self::InboxEntryNotFound(_) => "inbox_entry_not_found",
            Self::InvalidTriageState(_) => "invalid_triage_state",
            Self::PreferenceVersionConflict(_) => "preference_version_conflict",
            Self::CharterVersionConflict(_) => "charter_version_conflict",
            Self::InvalidPreference(_) => "invalid_preference",
            Self::InvalidSnooze(_) => "invalid_snooze",
            Self::MissingReason(_) => "missing_reason",
            Self::InvalidParams(_) => "invalid_params",
            Self::PolicyRefused(_) => "policy_refused",
            Self::MigrationError(_) => "migration_error",
            Self::MigrationLocked(_) => "migration_locked",
            Self::StorageBusy(_) => "storage_busy",
            Self::EngineUnavailable(_) => "engine_unavailable",
            Self::GitUnavailable(_) | Self::GitCommandFailed(_) => "git_unavailable",
            Self::GitHubUnavailable(_) => "github_unavailable",
            Self::GitHubRateLimited(_) => "github_rate_limited",
            Self::PeerUnavailable { .. } => "peer_unavailable",
            Self::ForgejoUnavailable(_) => "forgejo_unavailable",
            Self::TransitionRejected { .. } => "transition_rejected",
            Self::Unauthenticated(_) | Self::TokenRejected { .. } => "unauthenticated",
            Self::Forbidden(_) => "forbidden",
            Self::CollectorFailed(_) => "collector_failed",
            Self::NotImplemented(_) => "invalid_request",
            Self::ForgeHttpStatus {
                forge: Some(Forge::GitHub),
                ..
            } => "github_unavailable",
            Self::ForgeHttpStatus {
                forge: Some(Forge::Forgejo),
                ..
            } => "forgejo_unavailable",
            Self::ForgeHttpStatus { forge: None, .. } => "upstream_write_failed",
        }
    }

    /// HTTP status the REST adapter uses. Inherited statuses match the Python
    /// class hierarchy: a subclass that does not set `http_status` keeps its
    /// parent's.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::NotInitialized(_) | Self::AlreadyInitialized(_) | Self::Conflict(_) => 409,
            Self::InstallClosed(_)
            | Self::ImportParityRefused(_)
            | Self::ImportWorkingTreeDirty(_)
            | Self::ImportBranchDiverged(_)
            | Self::PublishRefused(_)
            | Self::PublishSourceInvalid(_)
            | Self::PublishWorkingTreeDirty(_)
            | Self::PublishNonFastForward(_)
            | Self::RemoteRepoExists(_)
            | Self::NotLinked(_)
            | Self::UpstreamWriteRefused(_)
            | Self::InvalidTriageState(_)
            | Self::PreferenceVersionConflict(_)
            | Self::CharterVersionConflict(_) => 409,
            Self::NotFound(_) | Self::InboxEntryNotFound(_) => 404,
            Self::BypassRefused(_)
            | Self::RoleRefused(_)
            | Self::GrantRefused(_)
            | Self::CleanRefused(_)
            | Self::CommentRefused(_)
            | Self::LandRefused(_)
            | Self::ReportRefused(_)
            | Self::PersonRequired(_)
            | Self::Escalated { .. }
            | Self::EngineOnly(_) => 403,
            Self::InvalidRequest(_)
            | Self::InvalidArguments(_)
            | Self::InvalidCursor(_)
            | Self::ForgeAccountsNotConfigured(_)
            | Self::LinkRefused(_)
            | Self::InvalidPreference(_)
            | Self::InvalidSnooze(_)
            | Self::MissingReason(_) => 400,
            Self::LoginThrottled(_) => 429,
            Self::UpstreamWriteFailed(_)
            | Self::EngineUnavailable(_)
            | Self::GitUnavailable(_)
            | Self::GitCommandFailed(_)
            | Self::GitHubUnavailable(_)
            | Self::PeerUnavailable { .. }
            | Self::ForgejoUnavailable(_) => 502,
            Self::InvalidParams(_) | Self::PolicyRefused(_) => 422,
            Self::MigrationError(_) => 500,
            Self::MigrationLocked(_) | Self::StorageBusy(_) | Self::GitHubRateLimited(_) => 503,
            Self::TransitionRejected { .. } => 409,
            Self::Unauthenticated(_) | Self::TokenRejected { .. } => 401,
            Self::Forbidden(_) => 403,
            Self::CollectorFailed(_) => 500,
            Self::NotImplemented(_) => 501,
            Self::ForgeHttpStatus { .. } => 502,
        }
    }

    /// The body `adapters/http/app.py` writes for a `VogtError`.
    #[cfg(test)]
    pub fn http_body(&self) -> String {
        serde_json::json!({
            "error": {"code": self.code(), "message": self.message()}
        })
        .to_string()
    }
}

impl fmt::Display for VogtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for VogtError {}

/// One step of a pydantic location. A field is a string and a list position is
/// an integer: `["sources", 0]`, `["cells", 2, "lane_key"]`. FastAPI's 422
/// `detail[].loc` keeps that distinction, so a string `"0"` would not match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loc {
    Field(String),
    Index(usize),
}

impl Loc {
    /// The dotted spelling the CLI message uses, where an index is just text.
    pub fn as_text(&self) -> String {
        match self {
            Self::Field(name) => name.clone(),
            Self::Index(index) => index.to_string(),
        }
    }
}

/// One rejected field, in the shape pydantic's `error` dict carries and
/// FastAPI's 422 `detail` repeats: where, the error code, the message, and the
/// value that was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub loc: Vec<Loc>,
    pub error_type: String,
    /// The complaint without the tail, which is what `detail.msg` carries.
    pub msg: String,
    pub input: serde_json::Value,
    /// The complaint as the CLI prints it, tail included.
    pub text: String,
}

impl FieldError {
    /// A complaint that carries no structured half yet. `finish` fills it in.
    pub fn bare(text: &str) -> Self {
        Self::at(&[], text)
    }

    /// A complaint that already knows where it failed, before `finish` fills in
    /// the structured half. The steps are kept rather than recovered from the
    /// text, which cannot tell a key named `x.0` from a field and an index.
    pub fn at(loc: &[Loc], text: &str) -> Self {
        Self {
            loc: loc.to_vec(),
            error_type: String::new(),
            msg: String::new(),
            input: serde_json::Value::Null,
            text: text.to_string(),
        }
    }
}

/// A validation failure as data. `text` is the CLI message, unchanged. `errors`
/// is what the HTTP and MCP renderers read, so neither has to parse that text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationReport {
    pub text: String,
    pub errors: Vec<FieldError>,
}

impl VogtError {
    /// The structured report a validation failure carries, if this is one. It
    /// travels in the error, so it cannot be mistaken for another request's.
    pub fn validation_report(&self) -> Option<&ValidationReport> {
        match self {
            Self::InvalidArguments(report) => Some(report),
            _ => None,
        }
    }
}

/// Every `(code, http_status)` pair, in the order `errors.py` declares them.
/// The base `VogtError` (`error`, 500) is never raised on its own.
#[cfg(test)]
pub fn error_table() -> &'static [(&'static str, u16)] {
    &[
        ("not_initialized", 409),
        ("already_initialized", 409),
        ("not_found", 404),
        ("conflict", 409),
        ("bypass_refused", 403),
        ("role_refused", 403),
        ("grant_refused", 403),
        ("clean_refused", 403),
        ("comment_refused", 403),
        ("land_refused", 403),
        ("report_refused", 403),
        ("person_required", 403),
        ("engine_only", 403),
        ("invalid_request", 400),
        ("install_closed", 409),
        ("login_throttled", 429),
        ("invalid_cursor", 400),
        ("forge_accounts_not_configured", 400),
        ("import_parity_refused", 409),
        ("import_working_tree_dirty", 409),
        ("import_branch_diverged", 409),
        ("forge_publish_refused", 409),
        ("publish_source_invalid", 409),
        ("publish_working_tree_dirty", 409),
        ("publish_non_fast_forward", 409),
        ("remote_repo_exists", 409),
        ("project_not_linked", 409),
        ("forge_link_refused", 400),
        ("upstream_write_refused", 409),
        ("upstream_write_failed", 502),
        ("inbox_entry_not_found", 404),
        ("invalid_triage_state", 409),
        ("preference_version_conflict", 409),
        ("charter_version_conflict", 409),
        ("invalid_preference", 400),
        ("invalid_snooze", 400),
        ("missing_reason", 400),
        ("invalid_params", 422),
        ("policy_refused", 422),
        ("migration_error", 500),
        ("migration_locked", 503),
        ("engine_unavailable", 502),
        ("git_unavailable", 502),
        ("github_unavailable", 502),
        ("peer_unavailable", 502),
        ("forgejo_unavailable", 502),
        ("transition_rejected", 409),
        ("unauthenticated", 401),
        ("forbidden", 403),
        ("collector_failed", 500),
    ]
}

/// Seconds a client should wait before retrying a busy store.
pub const STORAGE_BUSY_RETRY_AFTER_SECS: u64 = 1;

impl VogtError {
    /// Map a SQLite error to a client-facing error. Busy and locked become a
    /// retryable 503, constraint violations 409, a missing row 404, and the
    /// rest 500. The message never carries SQL or driver text; that goes to
    /// the log with the SQLite code.
    pub fn from_sqlite(err: &rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        let code = match err {
            rusqlite::Error::SqliteFailure(e, _) => Some(e.code),
            _ => None,
        };
        match (err, code) {
            (_, Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)) => {
                tracing::warn!(error = %err, "storage busy");
                Self::StorageBusy("storage is busy, retry shortly".to_string())
            }
            (_, Some(ErrorCode::ConstraintViolation)) => {
                tracing::warn!(error = %err, "storage constraint violation");
                Self::Conflict("the request conflicts with existing data".to_string())
            }
            (rusqlite::Error::QueryReturnedNoRows, _) => Self::NotFound("not found".to_string()),
            _ => {
                tracing::error!(error = %err, "storage query failed");
                Self::MigrationError("Internal Server Error".to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(code: &str) -> VogtError {
        let message = format!("sample {code}");
        match code {
            "not_initialized" => VogtError::NotInitialized(message),
            "already_initialized" => VogtError::AlreadyInitialized(message),
            "not_found" => VogtError::NotFound(message),
            "conflict" => VogtError::Conflict(message),
            "bypass_refused" => VogtError::BypassRefused(message),
            "role_refused" => VogtError::RoleRefused(message),
            "grant_refused" => VogtError::GrantRefused(message),
            "clean_refused" => VogtError::CleanRefused(message),
            "comment_refused" => VogtError::CommentRefused(message),
            "land_refused" => VogtError::LandRefused(message),
            "report_refused" => VogtError::ReportRefused(message),
            "person_required" => VogtError::PersonRequired(message),
            "engine_only" => VogtError::EngineOnly(message),
            "invalid_request" => VogtError::InvalidRequest(message),
            "install_closed" => VogtError::InstallClosed(message),
            "login_throttled" => VogtError::LoginThrottled(message),
            "invalid_cursor" => VogtError::InvalidCursor(message),
            "forge_accounts_not_configured" => VogtError::ForgeAccountsNotConfigured(message),
            "import_parity_refused" => VogtError::ImportParityRefused(message),
            "import_working_tree_dirty" => VogtError::ImportWorkingTreeDirty(message),
            "import_branch_diverged" => VogtError::ImportBranchDiverged(message),
            "forge_publish_refused" => VogtError::PublishRefused(message),
            "publish_source_invalid" => VogtError::PublishSourceInvalid(message),
            "publish_working_tree_dirty" => VogtError::PublishWorkingTreeDirty(message),
            "publish_non_fast_forward" => VogtError::PublishNonFastForward(message),
            "remote_repo_exists" => VogtError::RemoteRepoExists(message),
            "project_not_linked" => VogtError::NotLinked(message),
            "forge_link_refused" => VogtError::LinkRefused(message),
            "upstream_write_refused" => VogtError::UpstreamWriteRefused(message),
            "upstream_write_failed" => VogtError::UpstreamWriteFailed(message),
            "inbox_entry_not_found" => VogtError::InboxEntryNotFound(message),
            "invalid_triage_state" => VogtError::InvalidTriageState(message),
            "preference_version_conflict" => VogtError::PreferenceVersionConflict(message),
            "charter_version_conflict" => VogtError::CharterVersionConflict(message),
            "invalid_preference" => VogtError::InvalidPreference(message),
            "invalid_snooze" => VogtError::InvalidSnooze(message),
            "missing_reason" => VogtError::MissingReason(message),
            "invalid_params" => VogtError::InvalidParams(message),
            "policy_refused" => VogtError::PolicyRefused(message),
            "migration_error" => VogtError::MigrationError(message),
            "migration_locked" => VogtError::MigrationLocked(message),
            "engine_unavailable" => VogtError::EngineUnavailable(message),
            "git_unavailable" => VogtError::GitUnavailable(message),
            "github_unavailable" => VogtError::GitHubUnavailable(message),
            "github_rate_limited" => VogtError::GitHubRateLimited(message),
            "peer_unavailable" => VogtError::PeerUnavailable {
                status: "refused".to_string(),
                message,
            },
            "forgejo_unavailable" => VogtError::ForgejoUnavailable(message),
            "transition_rejected" => VogtError::TransitionRejected {
                rule: "transition.not_allowed".to_string(),
                message,
            },
            "unauthenticated" => VogtError::Unauthenticated(message),
            "forbidden" => VogtError::Forbidden(message),
            "collector_failed" => VogtError::CollectorFailed(message),
            other => panic!("unmapped code {other}"),
        }
    }

    fn sqlite_failure(code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some("SELECT secret FROM t".into()),
        )
    }

    #[test]
    fn sqlite_busy_and_locked_are_503() {
        for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
            let e = VogtError::from_sqlite(&sqlite_failure(code));
            assert_eq!(e.http_status(), 503);
            assert_eq!(e.code(), "storage_busy");
            assert!(!e.message().contains("SELECT"));
        }
    }

    #[test]
    fn sqlite_constraint_is_409_without_sql() {
        let e = VogtError::from_sqlite(&sqlite_failure(rusqlite::ffi::SQLITE_CONSTRAINT));
        assert_eq!(e.http_status(), 409);
        assert!(!e.message().contains("SELECT"));
    }

    #[test]
    fn sqlite_no_rows_is_404_and_other_is_500_without_leak() {
        let missing = VogtError::from_sqlite(&rusqlite::Error::QueryReturnedNoRows);
        assert_eq!(missing.http_status(), 404);
        let e = VogtError::from_sqlite(&sqlite_failure(rusqlite::ffi::SQLITE_IOERR));
        assert_eq!(e.http_status(), 500);
        assert!(!e.message().contains("SELECT"));
    }

    #[test]
    fn an_unported_operation_is_501_without_a_new_code() {
        let error = VogtError::NotImplemented(
            "status.ping is not available in this build: its service has not been ported yet"
                .to_string(),
        );
        assert_eq!(error.code(), "invalid_request");
        assert_eq!(error.http_status(), 501);
        assert!(!error.message().contains("501"));
    }

    #[test]
    fn a_forge_status_is_matched_without_reading_the_message() {
        // The message deliberately has no status digits. Classification uses
        // the variant, so a 409 in some other sentence cannot become a refusal.
        let refused = VogtError::ForgeHttpStatus {
            status: 409,
            forge: None,
            message: "name already taken".to_string(),
        };
        assert!(matches!(
            refused,
            VogtError::ForgeHttpStatus {
                status: 409 | 422,
                ..
            }
        ));
        let other = VogtError::UpstreamWriteFailed("room 409 is full".to_string());
        assert!(!matches!(
            other,
            VogtError::ForgeHttpStatus {
                status: 409 | 422,
                ..
            }
        ));
        assert_eq!(refused.code(), "upstream_write_failed");
    }

    #[test]
    fn the_codes_match_pythons_error_table() {
        let raw = include_str!("../tests/error_table.json");
        let python: Vec<(String, u16)> = serde_json::from_str(raw).unwrap();
        let mut rust: Vec<(String, u16)> = error_table()
            .iter()
            .map(|(code, status)| ((*code).to_string(), *status))
            .collect();
        rust.sort();
        assert_eq!(rust.len(), python.len());
        for (left, right) in rust.iter().zip(&python) {
            assert_eq!(left, right);
        }
    }

    #[test]
    fn every_code_round_trips_with_its_status() {
        assert_eq!(error_table().len(), 50);
        let mut seen = std::collections::BTreeSet::new();
        for (code, status) in error_table() {
            assert!(seen.insert(*code), "duplicate code {code}");
            let error = sample(code);
            assert_eq!(error.code(), *code);
            assert_eq!(error.http_status(), *status);
            let body: serde_json::Value = serde_json::from_str(&error.http_body()).unwrap();
            assert_eq!(body["error"]["code"], *code);
            assert_eq!(body["error"]["message"], format!("sample {code}"));
        }
    }
}
