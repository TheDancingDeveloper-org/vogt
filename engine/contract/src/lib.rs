use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::salvage::SalvageReport;
use uuid::Uuid;

pub mod chat;
pub mod salvage;
pub mod source;
pub mod workspace_path;
pub use chat::*;

/// What a session's terminal is doing.
///
/// `idle`, `running`, `waiting-for-input` and `awaiting-approval` are the live
/// states and are only ever reported while the child process is alive.
/// `exited` (exit code 0) and `errored` (any other exit code) are terminal:
/// once a session's child has exited its activity is one of these two and
/// never goes back, whatever late output the PTY reader still drains
/// afterwards.
///
/// `hibernated` is neither: the session's process tree was stopped to free
/// its memory, and the engine keeps what it needs to start it again by
/// resuming the same agent conversation under the same id
/// (`POST /api/sessions/{id}/wake`). Not alive, and not finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityState {
    Idle,
    Running,
    WaitingForInput,
    /// An agent CLI is showing a permission dialog (Claude Code's "Do you
    /// want to proceed?", Codex's "Would you like to run the following
    /// command?"): it is waiting for a yes or no, often on a countdown after
    /// which it denies by itself. The session's `approval` says what it asks.
    AwaitingApproval,
    Errored,
    /// The child exited with code 0. Not alive.
    Exited,
    /// Stopped to free memory and kept to be woken (see the enum's doc).
    Hibernated,
    /// The child exited because someone asked it to stop
    /// (`POST /api/sessions/{id}/kill`, vogt's `session.stop`), whatever its
    /// exit code (WI-913). Terminal, like `exited`; `errored` is kept for a
    /// non-zero exit nobody asked for, so a crash stands out from routine
    /// reaping. The summary's `stop` says who and why.
    Stopped,
}

impl ActivityState {
    pub fn badge(self) -> &'static str {
        match self {
            ActivityState::Idle => "○",
            ActivityState::Running => "●",
            ActivityState::WaitingForInput => "⏵",
            ActivityState::AwaitingApproval => "⚠",
            ActivityState::Errored => "✗",
            ActivityState::Exited => "■",
            ActivityState::Hibernated => "◌",
            ActivityState::Stopped => "□",
        }
    }

    /// Whether this state is one only an exited session reports.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ActivityState::Exited | ActivityState::Errored | ActivityState::Stopped
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// A session template to expand into `command` (and env), by name or by
    /// tag, resolved against the engine's configured `session_templates`.
    /// The engine owns the mapping because the command a template runs — a
    /// `vogt-agent-auth run -- claude` wrapper, say — is that deployment's
    /// configuration, not the caller's to spell out. Ignored when `command`
    /// is given; an unknown name is refused. vogt-core sends the name it was
    /// asked for (`claude`) and lets the engine turn it into the protected
    /// command the deployment configured for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Where to run the session. `host` selects the local PTY backend and
    /// `pod` selects the configured pod backend. Omitted preserves the
    /// template/deployment default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
    /// Where on the cluster a pod-backed session runs and what it gets
    /// (WI-5002): a node from the operator's allowlist, a resource profile or
    /// explicit sizes within the operator's caps, and opt-in capabilities.
    /// Absent keeps today's default pod. Only a person or an oversight
    /// session may ask for anything but the default. Kept in the record, so a
    /// wake keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_placement: Option<PodPlacementRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<(String, String)>>,
    /// The brief the session's agent should start from. The engine writes it
    /// to a prompt file under its own `state_dir` and hands the child the
    /// path; callers that have no brief omit the field entirely. It exists
    /// because the caller (vogt-core) is a separate process and cannot write
    /// a file the engine owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The standing guide written beside the brief (WI-1243): how to record
    /// findings, report being blocked, and drive another session. The brief
    /// names the file; the engine writes this text next to it. Omitted when
    /// there is no brief.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion: Option<String>,
    /// The scope's charters (WI-2038): standing instructions for the
    /// workspace, project and initiative, broadest first. They are already in
    /// the brief; the engine also appends them to the standing instructions
    /// of an agent CLI that keeps those apart from its first prompt (Codex
    /// `developer_instructions`), so they outlive a compacted conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<String>,
    /// Which model the agent CLI in `command` should run, and how hard it
    /// should think. The engine turns these into that CLI's own
    /// flags or environment; a command it has no mapping for is refused by
    /// name rather than started without them, because a session that
    /// silently ran the default model is the failure this field exists
    /// against — it works, it answers, and it is not what was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// A previous conversation of the agent CLI in `command` to continue —
    /// its own conversation id, which the engine turns into `claude --resume
    /// <id>`, `codex resume <id>` or `opencode --session <id>`. Refused, like
    /// `model`, for a command the engine cannot tell, and validated before it
    /// becomes argv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// The agent's permission posture (WI-926): `default` (absent) keeps the
    /// CLI's own mode with the deployment's driven-session policy;
    /// `accept-edits` auto-accepts file edits; `bypass` skips every
    /// permission check. Claude Code only; refused for anything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Which MCP servers the agent starts with (WI-2740): `full` (absent)
    /// keeps the user's own registrations; `worker` keeps vogt, on its worker
    /// tool profile, and cadastre. Claude Code and Codex only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_set: Option<String>,
    /// MCP servers added on top of the `worker` set (WI-2746): the
    /// project's `mcp_extra`. Add-only; a name the host does not register
    /// is warned about and skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_extra: Option<Vec<String>>,
    /// Which Claude Code subscription account to run under: a name from the
    /// deployment's `ENGINE_AGENT_CLAUDE_ACCOUNTS`, which the engine maps to
    /// that account's `CLAUDE_CONFIG_DIR`. Absent runs the engine's default
    /// account. Claude Code only; an unknown name, or a command that is not
    /// Claude Code, is refused rather than started on the wrong login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Keep the agent working through its backlog unattended (WI-949): the
    /// idle policy leaves the session alone, and when the agent stops at its
    /// prompt without reporting itself blocked, the engine tells it to carry
    /// on — until it prints `AUTOPILOT: DONE` or the deployment's nudge cap
    /// is reached. vogt-core sets it from `session.start`'s `autopilot`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autopilot: bool,
    /// The project's agent policy (WI-1243), enforced by the session's
    /// PreToolUse hook through `POST /api/agent-auth/policy-check`. Absent
    /// when the project states none, which is the common case and must stay
    /// off the wire: a create request that omits it is byte-identical to one
    /// from before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<SessionPolicy>,
    /// What the session is for (WI-957): an ordinary `worker`, or an
    /// `oversight` session that supervises others. An oversight session is
    /// pinned awake from the start, so a redeploy brings it back by itself,
    /// and the PWA lists it first. Kept in the session's record, so a wake
    /// keeps it.
    #[serde(default, skip_serializing_if = "SessionRole::is_worker")]
    pub role: SessionRole,
    /// The work item the session serves (WI-998), e.g. `WI-7`: a label the
    /// engine keeps with the record and reports on the summary, never
    /// interpreted. vogt-core sets it from `session.start`'s item and
    /// re-declares it with `session.bind_work`; for a session vogt-core
    /// started, the core's row is the truth and this is its copy. Kept in
    /// the record, so a wake keeps it, and in history, so a resume can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    /// The session that started this one (WI-1521): an engine session id.
    /// vogt-core sets it when `session.start` is called by an oversight or
    /// worker session. Kept in the record, so a wake keeps it; the engine
    /// uses it to wake that overseer when this session changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<Uuid>,
    /// The session whose agent made this start (WI-4489): an engine session
    /// id, set by vogt-core for every start an agent session makes, oversight
    /// or not. Unlike `supervisor` it wakes nobody; the engine holds the new
    /// session to its parent's standing with it: under a parent that is not
    /// oversight, no `oversight` role and no `full` MCP set, and an unnamed
    /// set is the worker set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<Uuid>,
    /// For an oversight session (WI-1521): the change kinds of a supervised
    /// session that make the engine type one wake line into this one while it
    /// rests at its prompt. Empty (the default) never types anything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_on: Vec<String>,
    /// The core's own id for the session (e.g. `ses_01M...`), when the start
    /// came from vogt-core. It is not the engine's session id: the core keeps
    /// its identifier, and provider credentials that are bound to a session
    /// use this one so the agent's brief, its commits and its token all name
    /// the same thing. Absent for a caller that has no core id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    /// Start the session in a git worktree of its own (WI-1298). When set,
    /// the engine creates the worktree under `cwd` — which must be the
    /// checkout the worktree is cut from — on branch `worktree.branch` off
    /// `worktree.base_ref`, and the session's working directory becomes that
    /// worktree rather than `cwd`. Absent means the session opens in `cwd`,
    /// byte-identical to a request from before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSpec>,
    /// The project's source (WI-3369): which repository and ref a pod-backed
    /// session checks out, and which provider mints its credential. Absent
    /// means the deployment's default source, so a request from before the
    /// field existed starts as it did. Kept in the record, so a wake keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<source::SourceDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_bytes: Option<usize>,
    /// Limits the engine enforces on this session (WI-1245 / C7): turns,
    /// context tokens, and a per-turn wall-clock cap. Absent means no budget.
    /// An empty budget (every field absent) is also no budget — vogt-core
    /// sends that to refuse the default it would otherwise apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SessionBudget>,
}

/// A deployment session template, safe to show to API callers without
/// exposing its command or environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTemplateSummary {
    pub name: String,
    pub agent: Option<String>,
    pub placements: Vec<String>,
    pub default_placement: String,
}

/// Where a session's own git worktree comes from (WI-1298).
///
/// `branch` is the new branch, created by `git worktree add -b`. `base_ref`
/// is what it is cut from — a branch, a tag, or a commit the checkout already
/// has. Both are ref names the engine passes to git as arguments, never
/// through a shell, so a name with spaces or shell metacharacters is a git
/// error rather than a command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeSpec {
    pub branch: String,
    pub base_ref: String,
    /// The worktree is a default a dispatch profile filled in, not something
    /// the caller asked for (WI-4707). A placement that cannot cut one, a
    /// pod that checks out the source itself, drops it instead of refusing
    /// the start. Absent or false is a worktree the caller asked for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub if_supported: bool,
}

/// The part of a project's agent policy the engine enforces (WI-1243).
///
/// vogt-core copies it from the project onto the session at start, and the
/// engine keeps it for the session's life, including a wake. The hook asks
/// `POST /api/agent-auth/policy-check` before a shell command runs; the
/// engine answers from this. Every field defaults, so a policy that states
/// only one rule deserialises, and a record written before the field existed
/// wakes without one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionPolicy {
    /// Regular expressions. A shell command is refused when any of them
    /// matches the command line, the body of a `git commit -F` message file,
    /// or — for a push or a pull-request create — the current branch name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_text: Vec<String>,
    /// A merge into production is a deploy (the estate's release rule), so
    /// refuse `gh pr merge` outright and refuse `git push` when it would
    /// move a branch in `main_branches`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge_deploys_prod: bool,
    /// The branches `merge_deploys_prod` protects. Empty means `main`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub main_branches: Vec<String>,
    /// The checkouts a worktree session must not write to (WI-1326): the
    /// root of every registered project. vogt-core fills it. Only a session
    /// whose `workspace_kind` is `worktree` is held to it, and never for its
    /// own `workspace_path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_checkouts: Vec<String>,
    /// Repo-relative paths that already had uncommitted changes when the
    /// session started (WI-1326). A git command that would discard one is
    /// refused. The engine fills it at spawn; empty for a fresh worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discard_baseline: Vec<String>,
    /// `worktree` or `checkout` (WI-1326): the kind of directory the session
    /// works in. The engine fills it at spawn; absent outside a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_kind: Option<String>,
    /// The toplevel of the session's own work tree (WI-1326). Engine-filled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    /// The session has no work tree of its own: its cwd was in no git
    /// repository when its first command was checked (WI-4056). A git
    /// command that would discard changes is then judged by its repo's
    /// uncommitted changes at the moment it runs, all of which count as
    /// someone else's. Engine-filled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discard_live_changes: bool,
    /// The regex a worker's pushed branch must match, with `{n}` already the
    /// work item's number (WI-1327). Absent when the project states no
    /// landing rule or the session has no work item, which leaves the
    /// branch rules off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_pattern: Option<String>,
    /// Whether a worker may open a pull request (`gh pr create`). Absent
    /// leaves it unjudged; `Some(false)` refuses it (WI-1327).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_pr_allowed: Option<bool>,
    /// What the session is for, as the wire spells it (`worker` or
    /// `oversight`). The branch rules apply only to a `worker`. The engine
    /// overwrites it from the live session on each check, so a `set_role`
    /// takes effect without a fresh start (WI-1327).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_role: Option<String>,
    /// The long-lived branches a worker may never push to: the landing base
    /// plus the project's main branches (WI-1327).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landing_mains: Vec<String>,
}

/// How strictly a lane's policy hook judges shell commands (WI-5755), set per
/// deployment by `ENGINE_PERMISSION_POSTURE`.
///
/// The hard invariants hold in every posture: the environment guard, the
/// project's forbidden text, the production-deploy gate on protected
/// branches, the worker push allowlist, and audit logging. `Relaxed` drops
/// only the heuristic workspace guards (the live-changes discard guard and
/// the protected-checkout rule) that refuse commands on unrelated paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPosture {
    Relaxed,
    #[default]
    Standard,
    Strict,
}

impl PermissionPosture {
    /// Parse a posture name, case-insensitively. An unknown name is an error
    /// rather than a silent fallback, so a typo cannot loosen a lane.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "relaxed" => Ok(Self::Relaxed),
            "standard" | "" => Ok(Self::Standard),
            "strict" => Ok(Self::Strict),
            other => Err(format!(
                "unknown permission posture {other:?}; expected relaxed, standard or strict"
            )),
        }
    }

    /// The posture `ENGINE_PERMISSION_POSTURE` names. Unset or unparsable is
    /// `Standard` (fail closed).
    pub fn from_env() -> Self {
        match std::env::var("ENGINE_PERMISSION_POSTURE") {
            Ok(v) => Self::parse(&v).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relaxed => "relaxed",
            Self::Standard => "standard",
            Self::Strict => "strict",
        }
    }
}

#[cfg(test)]
mod posture_tests {
    use super::PermissionPosture;

    #[test]
    fn parses_names_and_rejects_typos() {
        assert_eq!(
            PermissionPosture::parse("Relaxed"),
            Ok(PermissionPosture::Relaxed)
        );
        assert_eq!(
            PermissionPosture::parse(" strict "),
            Ok(PermissionPosture::Strict)
        );
        assert_eq!(
            PermissionPosture::parse(""),
            Ok(PermissionPosture::Standard)
        );
        assert!(PermissionPosture::parse("lax").is_err());
        assert_eq!(PermissionPosture::default(), PermissionPosture::Standard);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: Uuid,
    pub name: String,
    pub activity: ActivityState,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Whether the session's child process is still running. False exactly
    /// when `exit_code` is set. An exited session stays in the engine's list
    /// (its scrollback is still readable) until it is deleted, so a caller
    /// that wants only running sessions filters on this, not on presence.
    /// Defaults to true when read from an engine that predates the field.
    #[serde(default = "default_true")]
    pub alive: bool,
    #[serde(default)]
    pub scrollback_bytes: u64,
    #[serde(default)]
    pub cwd: String,
    /// Explicit command the session was created with, if any (None for
    /// default-shell sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub created_at: String,
    /// Wall-clock instant when the current activity state began. This keeps
    /// live attention occurrence keys stable across reads.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub activity_changed_at: String,
    /// When the current (or last) turn began: the last time the session went
    /// `running` from `idle` or `waiting-for-input` (or was spawned). A
    /// permission dialog in the middle of a turn does not restart it. With
    /// `last_output_at` it tells a long turn (output still arriving) from a
    /// hung one (none for a long time). RFC 3339; absent from older engines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<String>,
    /// When the PTY last produced output. RFC 3339; absent until the first
    /// byte, and from older engines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<String>,
    /// When the agent declared itself done under autopilot (the
    /// `AUTOPILOT: DONE` marker, WI-1518). RFC 3339. Set once per turn, cleared
    /// when the next turn starts, and kept across a hibernation and a wake.
    /// Absent when it has not declared itself done this turn, and from older
    /// engines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
    /// The latest of the clocks the list sorts and hides by (WI-1289):
    /// activity change, last output, last person input, a blocked or
    /// approval change, and an exit or hibernation. RFC 3339. The engine
    /// computes it; clients sort by it and do not recompute it. Absent from
    /// an engine that predates the field, which a client treats as never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<String>,
    /// When a person last typed into this session: a WebSocket keystroke, or
    /// `POST /input` from a caller the person gate counts as a person.
    /// Agent `session.input` and an agent's `/input` do not move it, so a
    /// session an agent keeps typing into still ages out of the default
    /// list (WI-1289). RFC 3339; absent until a person types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_person_input_at: Option<String>,
    /// The permission dialog the session shows, while its activity is
    /// `awaiting-approval`; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalPrompt>,
    /// What the session's agent said it is blocked on — a person must act
    /// before it can go on — from `POST /api/sessions/{id}/blocked`; absent
    /// when it is not blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedReport>,
    /// What the program says its own state is, from its last OSC 7501 report
    /// (WI-4321). Untrusted: anything in the PTY can emit it. Absent until a
    /// report arrives, after `state=clear`, and once the process has exited.
    /// Nothing reads it for activity yet (WI-4322).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_status: Option<ReportedStatus>,
    /// The latest bell or desktop-notification sequence (OSC 9 / 99 / 777)
    /// the program emitted: a "needs you" hint. Cleared when a person types
    /// or the program reports `working`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_hint: Option<AttentionHint>,
    /// The agent conversation this session runs, when the engine knows its
    /// id: the one it was resumed from, or the engine's own id pinned on a
    /// fresh Claude Code launch. What a wake resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<AgentConversation>,
    /// Set while the session is hibernated: when, why, and by what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernation: Option<Hibernation>,
    /// The archive the engine made of the pod's uncommitted work before it
    /// deleted the pod (WI-4132). Absent on a host session, when the stop
    /// found nothing to save, and from an engine that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub salvage: Option<SalvageReport>,
    /// Pinned awake: never hibernated by policy, and woken at boot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_awake: bool,
    /// On autopilot (WI-949, see `SessionSpec::autopilot`): exempt from the
    /// idle policy and re-prompted when it stops with work left. Cleared by
    /// the engine when the agent says it is done or the nudge cap is reached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autopilot: bool,
    /// How many times the engine has told this session to carry on.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub autopilot_nudges: u32,
    /// Set while the agent's provider refuses turns for a quota or usage
    /// limit (WI-5057): autopilot leaves the session alone and the engine
    /// wakes it at `resumes_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_paused: Option<QuotaPause>,
    /// `oversight` for a session nominated to supervise others (WI-957, see
    /// `SessionSpec::role`); absent for an ordinary worker.
    #[serde(default, skip_serializing_if = "SessionRole::is_worker")]
    pub role: SessionRole,
    /// The estate-admin tier this session was granted, when it was
    /// (WI-4814): `estate_admin` for a person-started oversight session on a
    /// lane that sets `ENGINE_ESTATE_ADMIN_TIER`. Never inherited by a
    /// session it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// The work item the session serves (WI-998, see
    /// `SessionSpec::work_item`); absent when it is bound to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    /// The session that started this one (WI-1521, see
    /// `SessionSpec::supervisor`); absent when a person did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<Uuid>,
    /// Change kinds that wake this overseer (WI-1521, see
    /// `SessionSpec::wake_on`); absent when it is never woken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_on: Vec<String>,
    /// The git tree the session runs in, when its cwd is inside one
    /// (WI-1324): what kind, where, and what was already dirty before it
    /// started. Absent for a session outside any repo.
    #[serde(default)]
    pub workspace: Option<Workspace>,
    /// Set when someone asked the session to stop: who, when and why. The
    /// exit that follows reads `stopped`, not `errored` (WI-913).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopRequest>,
    /// The permission posture it was started with, when not the default
    /// (`accept-edits`, `bypass`) (WI-926).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The pod placement it was started with, when not the default
    /// (WI-5002): node, resources and capabilities as the engine applied
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_placement: Option<EffectivePodPlacement>,
    /// The session showed bypass before it was hibernated, and was woken
    /// without it (WI-2252): a person granted bypass after the start (Shift+Tab
    /// in the TUI, or a hand-typed `claude --dangerously-skip-permissions`),
    /// and a wake only replays the posture a person gave at the start. The
    /// operator re-grants it in the session's terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub posture_lost_on_resume: bool,
    /// The Claude Code account it was started under, when one was named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The MCP set it was started with (`full` or `worker`, WI-4489), as
    /// resolved at start; absent for a session from before the record kept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_set: Option<String>,
    /// The session template it was started from, by the name the caller
    /// gave (`claude`, `Codex (protected)`), when one was named (WI-919).
    /// Absent for a session started with an explicit command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// What the session's process tree holds, as last sampled (WI-916).
    /// Absent until the first sample, for a hibernated or exited session,
    /// and off Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<SessionResources>,
    /// What the session's transcript has cost so far (WI-1245 / C16), as last
    /// read by the economics tailer. Absent until the first reading, and for
    /// a session whose conversation the engine does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub economics: Option<SessionEconomics>,
    /// The budget the session was started with (WI-1245 / C7); absent when
    /// none was set. The engine reads `economics` against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SessionBudget>,
}

/// `GET /api/sessions` (WI-1289). `sessions` is the visible set unless the
/// caller passed `?include=hidden`; `hidden_count` is how many the default
/// list left out, so a client can offer to show them without a second read.
/// Pagination counts the visible set; `hidden_count` is separate from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
    #[serde(default)]
    pub hidden_count: u64,
}

/// Limits the engine enforces on one session (WI-1245 / C7). Every field is
/// optional and independent: a session may be capped on turns and not on
/// context. Zero is not a limit — the engine treats a missing field and a
/// zero the same, as no limit on that dimension.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Minutes one turn may run before the engine treats it as the looping
    /// signature and hibernates at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_clock_minutes: Option<u32>,
    /// Minutes of running the whole session may accumulate across all its
    /// turns (WI-1281). Separate from `wall_clock_minutes`, which is per turn;
    /// unset by default, so only a session or project that names it is capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_wall_clock_minutes: Option<u32>,
}

/// Wall-clock gaps between consecutive assistant turns, in milliseconds.
/// Empty (`count` 0) when fewer than two turns carried a timestamp.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTiming {
    pub count: i64,
    pub max_ms: i64,
    pub mean_ms: i64,
}

/// The economics of one session's transcript. The same numbers
/// `vogt.core.session_economics.meter` returns: every field is present even
/// when the transcript said nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEconomics {
    pub turns: i64,
    pub context_tokens: i64,
    pub peak_context_tokens: i64,
    pub compactions: i64,
    /// Tool name to the bytes of result the model was shown.
    pub tool_result_bytes: BTreeMap<String, i64>,
    pub reads_repeated: i64,
    pub wall_clock: TurnTiming,
    pub output_tokens: i64,
    /// True when context came from recorded usage, false when it was estimated.
    pub usage_measured: bool,
    /// The model's context window when the agent records it (Codex's
    /// `model_context_window`); 0 when unknown.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub context_window_tokens: i64,
    /// Fresh (uncached) input tokens summed over every turn (WI-5056). Only
    /// meaningful when `usage_measured`; readers report `unknown`, never zero,
    /// otherwise.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub input_tokens: i64,
    /// Input tokens served from the prompt cache, summed over every turn.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub cache_read_tokens: i64,
    /// Input tokens written to the prompt cache, summed over every turn.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub cache_creation_tokens: i64,
    /// The model the latest recorded turn named, when the transcript names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

/// One sample of a session's process tree: the PTY child and every process
/// below it, read from `/proc`. Visibility, not a limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResources {
    /// Resident memory summed over the tree. Shared pages are counted once
    /// per process, so this over-states a tree that shares a lot; it is the
    /// figure `ps` and the OOM killer's per-process view add up to.
    pub rss_bytes: u64,
    /// CPU over the last sampling interval, in percent of one core (a busy
    /// tree on four cores reads up to 400).
    pub cpu_pct: f32,
    /// Processes in the tree. A real measurement always counts at least its
    /// root process, so `0` means "not measured" (a pod session sampled for
    /// memory only, with `rss_bytes` and `cpu_pct` also 0), never a real
    /// zero. Readers treat it as no sample.
    pub processes: u32,
    /// RFC 3339.
    pub sampled_at: String,
    /// `rss_bytes` is at or over the deployment's `ENGINE_SESSION_RSS_WARN`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub over_threshold: bool,
    /// The pod's cgroup memory in use, from the pod agent's latest heartbeat
    /// that carried it (WI-4752). The four memory fields are absent for a
    /// host session and for an agent that does not report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_current: Option<u64>,
    /// The pod's memory limit; absent when unlimited (`max`) or unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak: Option<u64>,
    /// Processes the kernel's OOM killer has killed in the pod's cgroup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oom_kill: Option<u64>,
    /// RFC 3339: when the engine received that memory reading. Compare it with
    /// `sampled_at`: a heartbeat without memory keeps the last reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// Pod memory reached 80% of `memory_max` and has not dropped below 70%
    /// since: the engine has told the agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub memory_warning: bool,
}

/// One session's entry in a `session-resources` event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResourcesSample {
    pub id: Uuid,
    pub resources: SessionResources,
}

/// How a session's git tree came to be (WI-1324).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceKind {
    /// A linked worktree (`git worktree add`), the engine's own or not.
    Worktree,
    /// A repository's main checkout.
    Checkout,
}

impl WorkspaceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkspaceKind::Worktree => "worktree",
            WorkspaceKind::Checkout => "checkout",
        }
    }
}

/// The engine's record of a session's git tree (WI-1324), captured once at
/// the first start and kept across hibernation, so the baseline is what was
/// dirty before the session, not what it has since touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub kind: WorkspaceKind,
    /// The tree's top level (`git rev-parse --show-toplevel`).
    pub path: String,
    /// The main checkout: the one a worktree was cut from, or `path` itself.
    pub repo_root: String,
    /// The branch checked out, or `detached`.
    pub branch: String,
    /// The ref an engine-cut worktree was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    /// What `base_ref` resolved to when the worktree was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    pub created_at: String,
    /// Repo-relative paths dirty before the session started
    /// (`git status --porcelain=v1`, rename sources included).
    #[serde(default)]
    pub baseline_dirty: Vec<String>,
    /// The build-output directory names a worktree cleanup removes.
    #[serde(default)]
    pub build_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleaned_at: Option<String>,
}

/// A request to stop a session: `POST /api/sessions/{id}/kill`'s optional
/// body, and what the summary carries afterwards.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRequest {
    /// Who asked (vogt-core sends the caller's identity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// RFC 3339; set by the engine.
    #[serde(default)]
    pub at: String,
}

/// An agent CLI and its own id for a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConversation {
    /// `claude`, `codex` or `opencode`.
    pub agent: String,
    pub id: String,
}

/// What stopped a session to free its memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HibernateTrigger {
    /// Asked for (`POST /api/sessions/{id}/hibernate`).
    Manual,
    /// The idle policy.
    Idle,
    /// Memory pressure.
    Memory,
    /// The engine was shutting down.
    Shutdown,
    /// Found at boot without a process: the engine stopped without the
    /// chance to hibernate it (a SIGKILL, a crash).
    Recovered,
    /// A budget reached its hard limit (WI-1245 / C7).
    Budget,
    /// The agent declared itself done and had no input since
    /// (`ENGINE_HIBERNATE_DONE_AFTER`, WI-1523).
    Done,
}

/// What an agent's done declaration came from (WI-1518).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoneSource {
    /// The `AUTOPILOT: DONE` line among the last lines of its screen.
    Marker,
    /// A done declaration made through the engine's own report route. Named
    /// here so the wire shape is settled; nothing emits it yet.
    Report,
}

/// A hibernated session's record of when and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hibernation {
    /// RFC 3339.
    pub at: String,
    pub trigger: HibernateTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether a wake resumes the agent conversation (`true`) or starts a
    /// fresh shell in the same directory (`false`, a shell hibernated on
    /// request).
    pub resumable: bool,
    /// The session this one's work was handed to (WI-1251). While set, a wake
    /// is refused so the successor is not joined by the session it replaced;
    /// `WakeRequest::force` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// `POST /api/sessions/{id}/hibernate`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HibernateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Hibernate a session with no agent conversation to resume (a shell).
    /// It wakes as a fresh process in the same directory, with the last
    /// screen kept for reading. Off unless asked for.
    #[serde(default)]
    pub allow_shell: bool,
    /// Permit hibernating a pod whose agent is not currently attached.
    #[serde(default)]
    pub force: bool,
    /// The session this one's work was handed to (WI-1251): an engine session
    /// id the engine already knows, other than this one. A wake is then
    /// refused until `WakeRequest::force`. Setting it on a session that is
    /// already hibernated records it without touching the stopped process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// `POST /api/sessions/{id}/wake`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WakeRequest {
    /// Variables to set on top of the ones recorded at hibernation. The
    /// record never holds a secret, so this is how a caller hands a woken
    /// session its credentials again (vogt-core: `VOGT_HTTP_TOKEN`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<(String, String)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// Wake even though the session was superseded, or another live session
    /// is already working on the same work item in the same directory
    /// (WI-1251). Off unless asked for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// Cold-wake compaction (WI-2037): instead of resuming the recorded
    /// conversation, start a fresh one whose first prompt is this summary,
    /// followed by the session directory's git facts and the original
    /// brief. vogt-core decides when; the engine only carries it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_prompt: Option<String>,
}

/// What a session is for (WI-957). Absent on the wire means `worker`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionRole {
    /// An ordinary session: an agent working on something, or a shell.
    #[default]
    Worker,
    /// A session nominated to supervise others: it drives rollouts, checks
    /// on and revives worker sessions. Pinned awake, listed first.
    Oversight,
}

impl SessionRole {
    pub fn is_worker(&self) -> bool {
        *self == SessionRole::Worker
    }

    /// The role as the wire spells it.
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionRole::Worker => "worker",
            SessionRole::Oversight => "oversight",
        }
    }
}

/// `POST /api/sessions/{id}/role`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRoleRequest {
    pub role: SessionRole,
    /// Optional event-driven wake kinds to set when promoting or updating an
    /// oversight session (WI-5058). Omitted leaves an existing non-empty list
    /// intact or applies the deployment's default wake kinds on promotion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_on: Option<Vec<String>>,
}

/// `POST /api/sessions/{id}/work-item` (WI-998): label the session with the
/// work item it serves, or clear the label with `null`. The longest label
/// the engine keeps; a longer one is refused rather than cut.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWorkItemRequest {
    pub work_item: Option<String>,
}

/// The longest `work_item` label the engine accepts (a ref or an upstream
/// subject key, `owner/repo#123`-shaped, fits well inside it).
pub const WORK_ITEM_LABEL_MAX: usize = 200;

/// A `work_item` label as the engine keeps it: trimmed, `None` when blank,
/// `Err` when longer than [`WORK_ITEM_LABEL_MAX`] or holding a control
/// character. The engine never interprets the label beyond this.
pub fn normalize_work_item(label: Option<&str>) -> Result<Option<String>, String> {
    let Some(label) = label.map(str::trim).filter(|l| !l.is_empty()) else {
        return Ok(None);
    };
    if label.chars().count() > WORK_ITEM_LABEL_MAX {
        return Err(format!(
            "work_item is longer than {WORK_ITEM_LABEL_MAX} characters"
        ));
    }
    if label.chars().any(char::is_control) {
        return Err("work_item holds a control character".to_string());
    }
    Ok(Some(label.to_string()))
}

/// `POST /api/sessions/{id}/conversation`, and the same body on the
/// broker-token route `/api/agent-auth/conversation`: an agent CLI running
/// inside the session reports the conversation it is in (WI-962). Claude
/// Code's `SessionStart` hook sends it, so a `claude` typed by hand into a
/// plain shell is linked to its session; its `SessionEnd` hook sends the same
/// body with `ended`, which unlinks the conversation if it is still the
/// session's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationReport {
    /// `claude`, `codex` or `opencode`.
    pub agent: String,
    pub id: String,
    /// The conversation ended: the CLI exited, or `/clear` left it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
}

/// How many times a session may use a grant (WI-973).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantUses {
    /// The first successful fetch consumes it.
    #[default]
    Once,
    /// Any number of fetches until it expires.
    Ttl,
}

/// `POST /api/sessions/{id}/grants`: a person-approved grant of one named
/// credential to one live session (WI-973). Accepted only from vogt-core's
/// own identity (the stack secret), which sends it once a person approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGrant {
    /// vogt-core's id for the grant (`grt_…`), named in every audit line.
    pub grant_id: String,
    /// The name the session fetches it under (`vogt-agent-auth fetch VAR`).
    pub var: String,
    /// The secrets-manager project that holds it.
    pub project_id: String,
    /// The secret's name in that project.
    pub secret_name: String,
    #[serde(default)]
    pub uses: GrantUses,
    /// RFC 3339; never honoured after this.
    pub expires_at: String,
    /// Why it was asked for, as the requester wrote it and the approver read
    /// it: untrusted text, carried so the session (and the permission
    /// classifier reading `vogt-agent-auth grants`) sees the purpose the
    /// person approved. Never a value.
    #[serde(default)]
    pub reason: String,
    /// `read` (the default, and every grant before WI-5134) lets the session
    /// fetch the secret; `write` lets it store a value there instead. Neither
    /// ever authorizes the other.
    #[serde(default)]
    pub mode: GrantMode,
}

/// What a credential grant lets a session do with the secret (WI-5134).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantMode {
    /// `vogt-agent-auth fetch VAR`.
    #[default]
    Read,
    /// `vogt-agent-auth store VAR`.
    Write,
}

/// `POST /api/sessions/{id}/keep-awake`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeepAwakeRequest {
    pub keep_awake: bool,
}

/// The state a program reports with OSC 7501 `state=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportedState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// A program's own report of its state (OSC 7501). Text is untrusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedStatus {
    pub state: ReportedState,
    /// With `blocked`: `permission`, `question` or `auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// The program's message, decoded (at most 2048 bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// When the engine received it (RFC 3339).
    pub set_at: String,
}

/// A "needs you" hint from the bell or a desktop-notification sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionHint {
    /// `bell`, `osc9`, `osc99` or `osc777`.
    pub source: String,
    /// When the engine saw it (RFC 3339).
    pub at: String,
}

/// Who can resolve an escalation (WI-996): a person, the session's overseer,
/// or either. An untyped blocked report needs a person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationNeeds {
    #[default]
    Person,
    Overseer,
    Either,
}

/// What kind of boundary a session hit (WI-996). An untyped blocked report is
/// `other`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationBoundary {
    /// A permission dialog the agent cannot answer itself.
    PermissionPrompt,
    /// An action the harness or a guard refused.
    DeniedAction,
    /// A credential the session does not hold.
    Credential,
    /// A choice that belongs to someone else.
    Decision,
    #[default]
    Other,
}

impl EscalationBoundary {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PermissionPrompt => "permission_prompt",
            Self::DeniedAction => "denied_action",
            Self::Credential => "credential",
            Self::Decision => "decision",
            Self::Other => "other",
        }
    }
}

/// An agent's own report that it cannot go on without a person.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedReport {
    /// Why, in the agent's words. Untrusted text.
    pub reason: String,
    /// What the person has to do, one entry per item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
    /// When it was reported (RFC 3339).
    pub since: String,
    /// Who can resolve it (WI-996).
    #[serde(default)]
    pub needs: EscalationNeeds,
    /// What kind of boundary it is (WI-996).
    #[serde(default)]
    pub boundary: EscalationBoundary,
    /// `session:boundary:hash(reason)`, set by the engine: the same ask
    /// reported again keeps its key, so the Inbox and push dedupe on content,
    /// not on `since`. Empty only on a report from an older engine.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
}

/// A session paused on its provider's quota or usage limit (WI-5057).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaPause {
    /// The provider's message, as the screen showed it. Untrusted text.
    pub message: String,
    /// The quota pool that is spent: the agent, plus its tier when named.
    pub pool: String,
    /// When the provider says the limit lifts (RFC 3339).
    pub resumes_at: String,
    /// When the pause was noted (RFC 3339).
    pub since: String,
}

/// `POST /api/sessions/{id}/blocked`: set (`blocked: true`, with a reason) or
/// clear (`blocked: false`) a session's blocked report.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetBlocked {
    pub blocked: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub items: Vec<String>,
    /// Who can resolve it; a person when absent.
    #[serde(default)]
    pub needs: EscalationNeeds,
    /// What kind of boundary it is; `other` when absent.
    #[serde(default)]
    pub boundary: EscalationBoundary,
}

/// What `GET /api/sessions/{id}/wait` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitUntil {
    /// The program is at its prompt (`SessionScreen::ready`) — or needs a
    /// person (a permission dialog, a blocked report) or has exited, which
    /// end the wait too because no amount of waiting makes it ready.
    Ready,
    /// The child has exited.
    Exited,
    /// Any change of activity, blocked state or liveness.
    AnyChange,
}

/// The answer to `GET /api/sessions/{id}/wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWait {
    /// Why the wait ended: `ready`, `awaiting-approval`, `blocked`,
    /// `exited`, `changed` or `timeout`.
    pub outcome: String,
    /// True when the outcome is what was asked for (`ready` for `ready`,
    /// `exited` for `exited`, any change for `any-change`).
    pub matched: bool,
    pub waited_ms: u64,
    /// The session's screen at the moment the wait ended.
    pub screen: SessionScreen,
}

/// One change an overseer waits on (WI-1246), derived from a sequenced bus
/// event about a session. `kind` is one of `ready`, `approval`, `exited`,
/// `errored`, `blocked`, `unblocked`, `hibernated`, `woken`. `reply`,
/// `commit` and `budget` are reserved for later slices and are not emitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChange {
    pub seq: u64,
    /// When the bus published it (RFC 3339).
    pub at: String,
    pub session: Uuid,
    pub kind: String,
    /// At most 120 characters.
    pub summary: String,
    /// Set when the change is an ask that someone else must resolve: a
    /// blocked report, a permission dialog or a grant request (WI-996 E1).
    /// `until=escalated` waits for any change that carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<ChangeEscalation>,
}

/// The escalation a session change carries (WI-996 E1): who can resolve it,
/// what kind of boundary it is, the ask and its content key, and the ways it
/// can be resolved (`answer`, `grant`, `do`, `lift_hold`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeEscalation {
    pub needs: EscalationNeeds,
    pub boundary: EscalationBoundary,
    /// The ask, at most 120 characters. Untrusted text.
    pub ask: String,
    /// `session:boundary:hash`, the same key the Inbox and push dedupe on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve: Vec<String>,
}

/// The answer to `GET /api/sessions/changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChanges {
    pub changes: Vec<SessionChange>,
    /// The last sequence returned, or the bus head when nothing matched, so a
    /// caller advances its cursor either way.
    pub next_cursor: u64,
    /// True when `since` is older than the ring: events were dropped and the
    /// caller cannot reconstruct them from this answer.
    pub truncated: bool,
}

/// The answer to `GET /api/sessions/wait-any`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWaitAny {
    /// `changed` or `timeout`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<SessionChange>,
    pub next_cursor: u64,
}

/// A permission dialog an agent CLI is showing, read off the rendered screen
/// (and the scrollback above it, where a long command scrolled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    /// The dialog's question line, e.g. "Do you want to proceed?".
    pub question: String,
    /// What it asks about — the command, edit or tool call — as shown, with
    /// box borders stripped. Terminal output: untrusted data.
    pub command_excerpt: String,
    /// Seconds left before the CLI denies the request by itself, when it
    /// shows a countdown; computed at the time of the read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_seconds: Option<u32>,
    /// When that countdown runs out (RFC 3339), from the first sighting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<String>,
    /// When the engine first saw this dialog (RFC 3339).
    pub detected_at: String,
    /// `permission` (a tool call), `folder-trust`, `external-imports` or
    /// `read-outside-cwd` (WI-917). `permission` from older engines.
    #[serde(default = "default_permission")]
    pub kind: String,
    /// The menu, in order, with the highlighted option marked. Answer one by
    /// number with `POST /api/sessions/{id}/answer`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ApprovalOption>,
    /// The dialog's escalation key, `session:permission_prompt:hash(question)`
    /// (WI-996). The engine computes it in one place; callers use it rather
    /// than hashing the question themselves. Empty from an older engine.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
}

fn default_permission() -> String {
    "permission".to_string()
}

/// One numbered choice in a dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOption {
    pub number: u32,
    /// As shown. Terminal output: untrusted.
    pub label: String,
    /// Highlighted: Enter alone would choose it.
    #[serde(default)]
    pub selected: bool,
}

/// `POST /api/sessions/{id}/answer`: choose one option of the dialog on
/// screen, by number or by (case-insensitive, unique) label text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnswerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Refuse unless the dialog on screen still asks this question, so an
    /// answer meant for one dialog never lands on the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_question: Option<String>,
    /// Whether the principal behind this answer is a person (WI-983). Read
    /// only from the two credentials that relay for someone else — vogt-core
    /// (absent means no) and the break-glass token (absent means yes); every
    /// other caller is a person or not by its own actor's kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<bool>,
    /// The engine id of the oversight session vogt-core is relaying, when
    /// the answer comes from one (WI-1831, WI-2028). Read only from
    /// vogt-core's own credential. The engine checks the role itself and lets
    /// that session answer a `permission` prompt (`oversight_answer`); other
    /// kinds stay a person's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overseer: Option<String>,
}

/// What `POST /api/sessions/{id}/answer` did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerResult {
    pub question: String,
    pub kind: String,
    pub chosen: ApprovalOption,
    /// The dialog was gone from the screen afterwards. False when it was
    /// still showing when the engine stopped looking (a slow redraw, or a
    /// follow-up dialog with the same question).
    pub dismissed: bool,
}

/// A session's current terminal screen, rendered: what a person looking at
/// the terminal would see right now. `GET /api/sessions/{id}/screen`.
///
/// For a program driving a session (an agent typing into another agent's
/// TUI) this is the readable alternative to the raw byte stream, which is
/// full of redraws, cursor moves and spinner frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionScreen {
    pub id: Uuid,
    pub cols: u16,
    pub rows: u16,
    /// The visible rows, top to bottom, each with trailing spaces trimmed.
    /// Always exactly `rows` entries.
    pub lines: Vec<String>,
    pub cursor: ScreenCursor,
    /// The last window title the program set (OSC 0/2), if any.
    pub title: Option<String>,
    pub activity: ActivityState,
    pub alive: bool,
    /// True when the program is at a prompt waiting for input: the session
    /// is alive and either its activity is `waiting-for-input`, or it is
    /// `idle` and one of the lowest ten non-blank lines starts with a prompt
    /// glyph (`screen::shows_prompt`). False while `awaiting-approval`: what
    /// is typed there answers the dialog.
    pub ready: bool,
    /// Lines that scrolled off the top of the screen, oldest first, when
    /// `?scrollback_lines=N` asked for them (at most 2000). Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scrollback: Vec<String>,
    /// As on [`SessionSummary`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedReport>,
    /// What the agent's input box holds, and whether it is a real draft
    /// (WI-5311). Only for agents whose box the engine reads from cell
    /// styling (Claude Code); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<ScreenInput>,
}

/// The text in an agent's input box and what kind it is (WI-5311).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenInput {
    /// The box's text as rendered, trimmed.
    pub text: String,
    pub kind: InputKind,
}

/// What an input box holds: nothing; a greyed suggestion or placeholder
/// (dim/faint cells, which Enter does not send as typed text); a draft
/// someone typed; or a box the engine found but cannot classify.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    Empty,
    Suggestion,
    Draft,
    Unknown,
}

/// One row of `GET /api/sessions/sweep`: a session's summary and the last
/// lines of its screen, for a driver overseeing every session at once
/// (WI-915) instead of reading one screen at a time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSweepEntry {
    pub summary: SessionSummary,
    /// The last non-blank lines of the rendered screen, top to bottom — the
    /// kept screen for a hibernated session. Terminal output: untrusted.
    #[serde(default)]
    pub screen_tail: Vec<String>,
    /// As on [`SessionScreen::ready`].
    #[serde(default)]
    pub ready: bool,
}

/// Zero-based cursor position on a [`SessionScreen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCursor {
    pub row: u16,
    pub col: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    #[serde(default)]
    pub scrollback_pos: u64,
    #[serde(default)]
    pub scrollback_base64: String,
}

/// A pending assistant effect awaiting the single on-screen approval gate.
///
/// This is deliberately shared by every client surface. It is ephemeral and
/// carries the exact effector payload that the engine holds in memory; it is
/// not an approval ledger or a history record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingAction {
    /// Exact text, and whether the engine will append Enter, for one PTY.
    SendInput(SendInputAction),
    /// Exact registry arguments, pretty printed for human review.
    VogtWrite(VogtWriteAction),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendInputAction {
    pub id: Uuid,
    pub session_id: Uuid,
    pub session_name: String,
    pub text: String,
    pub submit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VogtWriteAction {
    pub id: Uuid,
    pub operation: String,
    pub target: String,
    pub reason: String,
    pub payload: String,
}

impl PendingAction {
    pub fn id(&self) -> Uuid {
        match self {
            Self::SendInput(action) => action.id,
            Self::VogtWrite(action) => action.id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantTranscriptEntry {
    pub role: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_trace: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_refs: Vec<AssistantSessionRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<AssistantTranscriptAction>,
    /// The reply was cut off by the listener speaking over it in a call.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantSessionRef {
    pub id: Uuid,
    pub name: String,
    pub activity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantTranscriptAction {
    pub kind: String,
    pub session_id: Uuid,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantReply {
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_action: Option<PendingAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_trace: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_refs: Vec<AssistantSessionRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<AssistantTranscriptAction>,
    /// The turn was cut short; `reply` is what had been said by then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantHistory {
    pub transcript: Vec<AssistantTranscriptEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_action: Option<PendingAction>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerEvent {
    SessionCreated {
        id: Uuid,
        name: String,
    },
    SessionRenamed {
        id: Uuid,
        name: String,
    },
    SessionKilled {
        id: Uuid,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    Activity {
        id: Uuid,
        state: ActivityState,
        /// Wall-clock instant at which this activity state began. Optional on
        /// the wire for compatibility with older engine clients.
        #[serde(default)]
        activity_changed_at: String,
        /// The permission dialog, when `state` is `awaiting-approval`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<ApprovalPrompt>,
        /// When the current turn began (see `SessionSummary`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_started_at: Option<String>,
    },
    /// A session came to rest at a prompt a driver can type into (WI-1519).
    ///
    /// `idle` itself is not a change an overseer reads — a session that went
    /// quiet mid-turn is not ready — so readiness is its own event, published
    /// once per turn when the screen render says the prompt is waiting.
    SessionReady {
        id: Uuid,
    },
    /// An autopilot session's agent declared itself done (WI-1518): its
    /// autopilot went off on the `AUTOPILOT: DONE` marker. Published once per
    /// turn, so a re-render of the same screen announces nothing new.
    SessionDone {
        id: Uuid,
        /// When it was declared. RFC 3339.
        at: String,
        source: DoneSource,
    },
    /// A session was hibernated: its process tree is gone, the session is
    /// still listed (`activity: hibernated`) and can be woken.
    SessionHibernated {
        id: Uuid,
        trigger: HibernateTrigger,
    },
    /// A hibernated session was started again under the same id.
    SessionWoken {
        id: Uuid,
    },
    /// An estate-admin tier was granted to a tier spawn (WI-4814): the
    /// session, the person who started it, the lane, and the Infisical
    /// identity names granted. Values are never included.
    #[serde(rename = "agent_auth.tier_granted")]
    AgentAuthTierGranted {
        session: Uuid,
        person: String,
        lane: String,
        names: Vec<String>,
    },
    /// A new resource sample for every live session, once per sampling
    /// interval (WI-916). Carries only the sessions it measured.
    SessionResources {
        samples: Vec<SessionResourcesSample>,
    },
    /// A session's agent reported itself blocked on a person (`blocked`
    /// set), or cleared that report (`blocked` absent).
    SessionBlocked {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked: Option<BlockedReport>,
    },
    /// A session entered (`pause` set) or exited (`pause` absent) a provider
    /// quota pause (WI-5057, WI-5058).
    SessionQuotaPaused {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause: Option<QuotaPause>,
    },
    /// Something changed in vogt-core.
    ///
    /// Republished onto this stream by the front door so that a client with
    /// one event source has both halves of the product on it. The
    /// payload is deliberately thin — kind, what changed, and the core's own
    /// sequence number — because a client that wants the change reads it
    /// from Vogt; this says only that there is something to read, which is
    /// what stops a board from polling.
    VogtChanged {
        /// The core's event kind, verbatim — e.g. `work.transitioned`,
        /// `drift.raised`. Spelled here as `services/drift_service.py` spells
        /// it, because this comment is what someone writing a filter reads:
        /// it said `drift.opened`, which the core has never emitted, and a
        /// filter built on that would match nothing while looking right.
        kind: String,
        /// What the change was about, as the core names it.
        entity_kind: String,
        entity_id: String,
        /// The core's sequence number, so a client can tell order and gaps.
        seq: i64,
        /// The event's own `summary` dict, verbatim from the core feed — the
        /// per-kind payload (`{"ref","from","to"}` on a `work.transitioned`,
        /// `{"kind","summary"}` on a `drift.raised`, and so on). Carried so
        /// the agent-task trigger matcher can filter on what the change
        /// actually was — its destination state, its project — rather than
        /// only that *something* changed. Defaults to `null` for a bare change
        /// signal that carried no summary, and is omitted from the wire then.
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        summary: serde_json::Value,
    },
    /// An agent-task run held at a prompt boundary on a declared approval gate
    /// The PTY is paused at the question; a client renders the options
    /// and a phone push invites an answer. The gate is not resolved until a
    /// person (or the audited `--auto-approve` bypass) picks an option, or it
    /// fails closed to `blocked` — reported as `task.gate.answered` either way.
    ///
    /// The tag is spelled explicitly rather than left to the container's
    /// kebab-case rule so it reads `task.gate.opened`, the dotted name the PWA
    /// and phone filter on.
    /// A quick chat (WI-1097) changed: a message, a state, an approval, its
    /// title or archive flag. Thin like `VogtChanged`: a client showing that
    /// chat reads it, or follows `/api/chats/{id}/events`.
    ChatChanged {
        id: Uuid,
    },
    #[serde(rename = "task.gate.opened")]
    TaskGateOpened {
        task_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        gate_id: Uuid,
        question: String,
        /// The option labels, in the order they were declared.
        options: Vec<String>,
    },
    /// A gate reached a terminal state. `outcome` is `approved` when a
    /// person or the audited bypass chose an option, and `blocked` when the
    /// gate was interrupted, timed out, or its session died — the fail-closed
    /// half of the guarantee, where `interrupted != approved`. `actor` names
    /// who resolved it (`auto-approve` for the bypass, a reason string for a
    /// fail-closed block).
    #[serde(rename = "task.gate.answered")]
    TaskGateAnswered {
        task_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        gate_id: Uuid,
        /// The chosen option's label, present only for an `approved` outcome.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<String>,
        /// `approved` or `blocked`.
        outcome: String,
        actor: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Mid-run steering was delivered to an agent-task run's PTY at a prompt
    /// boundary. `interrupt` records whether the CLI's cancel was sent
    /// first. `actor` and `reason` are the audit trail — who steered and why.
    #[serde(rename = "task.steered")]
    TaskSteered {
        task_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        actor: String,
        interrupt: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// An agent-task run was started by a trigger — a core-state event, or an
    /// explicit API fire. Emitted the moment the run's session is
    /// spawned, and it is the audit line on the stream: `trigger_kind` names
    /// which trigger fired (`work-transition`, `observation-new`,
    /// `drift-proposed`, `forge-pr-checks`, or `api`), and `event_kind` /
    /// `event_id` / `event_seq` name the core event that caused it, so a `why`
    /// reading this can say "task ran because WI-7 entered ready at seq 4102".
    /// Absent for a manual or scheduled run — those carry no originating event.
    ///
    /// Spelled `task.run.triggered` explicitly, the dotted name clients filter
    /// on, matching the other `task.*` events.
    #[serde(rename = "task.run.triggered")]
    TaskRunTriggered {
        task_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        /// Which trigger fired, kebab-case: `work-transition`,
        /// `observation-new`, `drift-proposed`, `forge-pr-checks`, or `api`.
        trigger_kind: String,
        /// The core event kind that caused it, when a core event did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_kind: Option<String>,
        /// The core entity the event was about, when there was one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        /// The core event's sequence number, when there was one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_seq: Option<i64>,
    },
    /// An agent-task run reached a terminal state and its conclusion was
    /// recorded. `outcome` is the typed verdict — `succeeded`, `failed`,
    /// `partially-succeeded`, `skipped`, or `blocked` (a run stopped at an
    /// approval gate). The remaining fields are the durable conclusion a client renders
    /// without re-reading the whole run: how long it ran, what it exited with,
    /// how many schema re-prompts it took, the final sha of the bound branch
    /// and what it changed there, and the parsed cost when the CLI reported
    /// usage. Additive to the stream — a client that does not know this event
    /// still reads `session.killed` for the same run.
    ///
    /// Spelled `task.run.concluded` explicitly, the dotted name clients filter
    /// on, matching the other `task.*` events above.
    #[serde(rename = "task.run.concluded")]
    TaskRunConcluded {
        task_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        /// `succeeded` | `failed` | `partially-succeeded` | `skipped` | `blocked`.
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        duration_ms: u64,
        /// Schema re-prompts spent before the findings validated (or the run
        /// was given up on); 0 when no `output_schema` was set.
        #[serde(default)]
        retries: u32,
        /// The bound branch the run worked on, when its workspace is a repo.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// Tip sha of the bound branch at the moment the run finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        files_changed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        insertions: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deletions: Option<u64>,
        /// Parsed cost in USD when the CLI reported usage, else absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// A session's budget crossed a threshold (WI-1245 / C7). `level` is
    /// `soft` (the engine typed one hand-off line and the session is still
    /// working) or `hard` (the engine is about to hibernate it with
    /// `trigger=budget`). `summary` says which limit and the numbers.
    SessionBudget {
        id: Uuid,
        level: String,
        summary: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeNode {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(default)]
    pub children: Option<Vec<TreeNode>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRead {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub content_base64: Option<String>,
    #[serde(default)]
    pub is_binary: bool,
    /// On-disk modification time, milliseconds since the Unix epoch. Lets a
    /// client detect that a file changed underneath it since it last read.
    #[serde(default)]
    pub mtime: u64,
    /// SHA-256 of the file's bytes, hex-encoded. The robust, content-based
    /// half of optimistic concurrency: pass it back as `WriteReq::if_match`.
    #[serde(default)]
    pub hash: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WriteReq {
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    #[serde(default)]
    pub create_parents: bool,
    /// Optimistic-concurrency guard: the SHA-256 hex the client last read for
    /// this file. When present and the on-disk hash no longer matches, the
    /// write is refused with 409 Conflict rather than clobbering newer content.
    /// Absent (`None`) preserves the original last-writer-wins behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_match: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    pub line: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSearchResult {
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StatusKind {
    Untracked,
    Modified,
    Staged,
    Conflicted,
    Renamed,
    Deleted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusEntry {
    pub path: String,
    pub index: String,
    pub worktree: String,
    pub kind: StatusKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitStatus {
    pub repo: String,
    #[serde(default = "default_true")]
    pub is_repo: bool,
    pub branch: String,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub entries: Vec<StatusEntry>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResp {
    pub path: String,
    pub current: String,
    pub head: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub hash: String,
    pub short: String,
    pub author: String,
    pub date: String,
    pub subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchInfo {
    pub current: String,
    pub all: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClientControl {
    Auth {
        token: String,
        /// Absolute PTY output position already rendered by the client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_from: Option<u64>,
        /// Cold-attach only: bound the initial full snapshot to at most this
        /// many trailing bytes. A fresh browser with no cache sends no
        /// `resume_from`; without a cap the server ships the entire scrollback
        /// ring (up to `DEFAULT_SCROLLBACK_BYTES`), which the client then
        /// replays uncapped, making first-open slow. When present and
        /// `resume_from` is absent the server trims the snapshot to this tail.
        /// Ignored on a warm reattach (`resume_from` present), whose delta stays
        /// byte-for-byte unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_tail_bytes: Option<u64>,
        /// Ask for a `stamp` control frame (the engine's send time) ahead of
        /// each live output frame, so a client trace can separate network
        /// delay from client delay (WI-4950). Off unless asked.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stamps: bool,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Liveness probe. `id` is echoed by the server so a client can reject a
    /// delayed answer from a socket that has already been recycled.
    Ping {
        #[serde(default)]
        id: u64,
    },
}

impl ClientControl {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ClientControl serializes")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerControl {
    SnapshotStart {
        #[serde(default)]
        session_id: Option<Uuid>,
        #[serde(default)]
        scrollback_bytes: u64,
        #[serde(default)]
        scrollback_pos: u64,
        /// Whether the client must discard its current terminal buffer before
        /// applying this snapshot. False means the payload is a resume delta.
        #[serde(default = "default_true")]
        reset: bool,
        /// The PTY size the payload is drawn at. The client sizes its
        /// terminal to this before applying the payload: a frame replayed at
        /// any other width wraps, and a diff-painting TUI's relative
        /// cursor moves then land on the wrong rows (WI-1089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
    },
    SnapshotDone,
    /// The engine's wall-clock send time (ms since the epoch) for the binary
    /// frame that follows. Sent only to a client that asked with `stamps`.
    Stamp {
        at: u64,
    },
    /// The PTY was resized — by any attached client. Every attached client
    /// renders the stream at this size, whatever size its own pane fits, so a
    /// second viewer never draws a narrower or wider screen than the program
    /// paints for (WI-1089).
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Response to a client liveness probe. `pos` is the server's absolute
    /// scrollback position, allowing the client to notice output it missed
    /// even when the WebSocket still answers.
    Pong {
        id: u64,
        pos: u64,
    },
    Lag {
        #[serde(default)]
        note: String,
    },
    /// Sent after the snapshot when the session is hibernated: the snapshot
    /// was its last screen, nothing live follows, and the server closes.
    /// The client offers to wake it.
    Hibernated,
    /// Input this socket sent was dropped, not typed: a permission prompt
    /// was showing and only a person answers one (WI-983). The socket stays
    /// open; input once the prompt is gone is typed as usual.
    InputRefused {
        #[serde(default)]
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

impl OkResponse {
    pub const fn new(ok: bool) -> Self {
        Self { ok }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteFileResponse {
    pub ok: bool,
    pub bytes: usize,
    /// SHA-256 hex of the bytes just written — the client adopts this as its
    /// new `if_match` baseline without needing to re-read the file.
    #[serde(default)]
    pub hash: String,
    /// On-disk mtime after the write, milliseconds since the Unix epoch.
    #[serde(default)]
    pub mtime: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_kebab_roundtrips() {
        let j = serde_json::to_string(&ActivityState::WaitingForInput).unwrap();
        assert_eq!(j, "\"waiting-for-input\"");
        let back: ActivityState = serde_json::from_str(&j).unwrap();
        assert_eq!(back, ActivityState::WaitingForInput);
        assert_eq!(
            serde_json::to_string(&ActivityState::Exited).unwrap(),
            "\"exited\""
        );
        assert!(ActivityState::Exited.is_terminal());
        assert!(ActivityState::Errored.is_terminal());
        assert!(!ActivityState::Idle.is_terminal());
    }

    #[test]
    fn a_summary_from_an_older_engine_reads_as_alive() {
        let s: SessionSummary = serde_json::from_str(
            r#"{"id":"00000000-0000-0000-0000-000000000000","name":"x","activity":"idle"}"#,
        )
        .unwrap();
        assert!(s.alive);
    }

    #[test]
    fn auth_control_frame_shape() {
        let f = ClientControl::Auth {
            token: "secret".into(),
            resume_from: None,
            snapshot_tail_bytes: None,
            stamps: false,
        };
        assert_eq!(f.to_json(), r#"{"type":"auth","token":"secret"}"#);
    }

    #[test]
    fn auth_cold_attach_carries_a_snapshot_tail_hint() {
        // A cold attach (no resume_from) may bound the initial snapshot.
        let cold = ClientControl::Auth {
            token: "secret".into(),
            resume_from: None,
            snapshot_tail_bytes: Some(1_048_576),
            stamps: false,
        };
        assert_eq!(
            cold.to_json(),
            r#"{"type":"auth","token":"secret","snapshot_tail_bytes":1048576}"#
        );

        let parsed: ClientControl = serde_json::from_str(&cold.to_json()).unwrap();
        match parsed {
            ClientControl::Auth {
                resume_from,
                snapshot_tail_bytes,
                ..
            } => {
                assert_eq!(resume_from, None);
                assert_eq!(snapshot_tail_bytes, Some(1_048_576));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn resize_control_frame_shape() {
        let f = ClientControl::Resize {
            cols: 120,
            rows: 40,
        };
        assert_eq!(f.to_json(), r#"{"type":"resize","cols":120,"rows":40}"#);
    }

    #[test]
    fn ping_control_is_backward_compatible_and_pong_carries_position() {
        let legacy: ClientControl = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
        assert!(matches!(legacy, ClientControl::Ping { id: 0 }));

        let ping = ClientControl::Ping { id: 7 };
        assert_eq!(ping.to_json(), r#"{"type":"ping","id":7}"#);

        let pong = serde_json::to_value(ServerControl::Pong { id: 7, pos: 42 }).unwrap();
        assert_eq!(
            pong,
            serde_json::json!({"type": "pong", "id": 7, "pos": 42})
        );
    }

    #[test]
    fn parses_server_snapshot_start() {
        let raw = r#"{"type":"snapshot-start","session_id":"00000000-0000-0000-0000-000000000000","scrollback_bytes":10,"scrollback_pos":42}"#;
        match serde_json::from_str::<ServerControl>(raw).unwrap() {
            ServerControl::SnapshotStart {
                scrollback_pos,
                reset,
                ..
            } => {
                assert_eq!(scrollback_pos, 42);
                assert!(reset);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn gate_and_steer_events_carry_dotted_type_tags() {
        // The PWA and phone filter on the dotted names; the container's
        // kebab-case rule would otherwise spell them `task-gate-opened`.
        let opened = ServerEvent::TaskGateOpened {
            task_id: Uuid::nil(),
            run_id: Uuid::nil(),
            session_id: Uuid::nil(),
            gate_id: Uuid::nil(),
            question: "Deploy to prod?".into(),
            options: vec!["Approve".into(), "Hold".into()],
        };
        let json = serde_json::to_value(&opened).unwrap();
        assert_eq!(json["type"], "task.gate.opened");
        assert_eq!(json["question"], "Deploy to prod?");
        assert_eq!(json["options"][0], "Approve");

        let answered = ServerEvent::TaskGateAnswered {
            task_id: Uuid::nil(),
            run_id: Uuid::nil(),
            session_id: Uuid::nil(),
            gate_id: Uuid::nil(),
            option: None,
            outcome: "blocked".into(),
            actor: "timed out".into(),
            reason: Some("no answer within deadline".into()),
        };
        let json = serde_json::to_value(&answered).unwrap();
        assert_eq!(json["type"], "task.gate.answered");
        assert_eq!(json["outcome"], "blocked");
        // A blocked outcome names no option.
        assert!(json.get("option").is_none());

        let steered = ServerEvent::TaskSteered {
            task_id: Uuid::nil(),
            run_id: Uuid::nil(),
            session_id: Uuid::nil(),
            actor: "operator".into(),
            interrupt: true,
            reason: None,
        };
        assert_eq!(
            serde_json::to_value(&steered).unwrap()["type"],
            "task.steered"
        );
    }

    #[test]
    fn tier_granted_event_carries_the_dotted_type_tag() {
        let granted = ServerEvent::AgentAuthTierGranted {
            session: Uuid::nil(),
            person: "human:ada".into(),
            lane: "vogt-dev".into(),
            names: vec![
                "INFISICAL_CLIENT_ID".into(),
                "INFISICAL_CLIENT_SECRET".into(),
            ],
        };
        let json = serde_json::to_value(&granted).unwrap();
        assert_eq!(json["type"], "agent_auth.tier_granted");
        assert_eq!(json["person"], "human:ada");
        assert_eq!(json["lane"], "vogt-dev");
        assert_eq!(json["names"][0], "INFISICAL_CLIENT_ID");
        assert_eq!(json["names"][1], "INFISICAL_CLIENT_SECRET");
    }

    #[test]
    fn parses_server_event_activity() {
        let raw = r#"{"type":"activity","id":"00000000-0000-0000-0000-000000000000","state":"running","activity_changed_at":"2026-08-30T00:00:00Z"}"#;
        match serde_json::from_str::<ServerEvent>(raw).unwrap() {
            ServerEvent::Activity { state, .. } => assert_eq!(state, ActivityState::Running),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn session_spec_omits_none_fields() {
        let spec = SessionSpec {
            name: "term".into(),
            ..Default::default()
        };
        assert_eq!(serde_json::to_string(&spec).unwrap(), r#"{"name":"term"}"#);
    }

    #[test]
    fn session_spec_reads_a_prompt_from_the_wire() {
        // vogt-core codes against this exact field name.
        let spec: SessionSpec =
            serde_json::from_str(r#"{"name":"term","prompt":"Fix the flaky test."}"#).unwrap();
        assert_eq!(spec.prompt.as_deref(), Some("Fix the flaky test."));
    }

    #[test]
    fn session_spec_reads_a_companion_from_the_wire() {
        // vogt-core codes against this exact field name (WI-1243).
        let spec: SessionSpec =
            serde_json::from_str(r##"{"name":"term","companion":"# guide"}"##).unwrap();
        assert_eq!(spec.companion.as_deref(), Some("# guide"));
    }

    #[test]
    fn session_spec_reads_model_selection_from_the_wire() {
        // vogt-core is a separate Python process. This pins the actual JSON
        // field names at that language boundary, rather than only testing a
        // Rust value built in this crate.
        let spec: SessionSpec = serde_json::from_str(
            r#"{"name":"term","command":["codex"],"model":"gpt-5.6","effort":"medium"}"#,
        )
        .unwrap();
        assert_eq!(spec.model.as_deref(), Some("gpt-5.6"));
        assert_eq!(spec.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn old_assistant_shapes_default_new_display_metadata() {
        let entry: AssistantTranscriptEntry = serde_json::from_str(
            r#"{"role":"assistant","text":"hello","tool_trace":["listed sessions"]}"#,
        )
        .unwrap();
        assert!(entry.created_at.is_none());
        assert!(entry.session_refs.is_empty());
        assert!(entry.actions.is_empty());

        let reply: AssistantReply = serde_json::from_str(r#"{"reply":"hello"}"#).unwrap();
        assert!(reply.pending_action.is_none());
        assert!(reply.created_at.is_none());
        assert!(reply.session_refs.is_empty());
        assert!(reply.actions.is_empty());
    }

    #[test]
    fn a_work_item_label_is_trimmed_bounded_and_blank_means_none() {
        assert_eq!(normalize_work_item(None), Ok(None));
        assert_eq!(normalize_work_item(Some("  ")), Ok(None));
        assert_eq!(
            normalize_work_item(Some(" WI-7 ")),
            Ok(Some("WI-7".to_string()))
        );
        let long = "x".repeat(WORK_ITEM_LABEL_MAX + 1);
        assert!(normalize_work_item(Some(&long)).is_err());
        assert!(normalize_work_item(Some("WI-7\u{1b}[2J")).is_err());
        // Absent on the wire both ways.
        let spec: SessionSpec = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert_eq!(spec.work_item, None);
        assert!(serde_json::to_value(&spec)
            .unwrap()
            .get("work_item")
            .is_none());
    }
}

/// A request for a non-default pod placement (WI-5002). Every field is
/// optional; an empty request is the default pod.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PodPlacementRequest {
    /// A node hostname (`kubernetes.io/hostname`) from the operator's
    /// allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequest>,
    /// Opt-in capabilities: `gpu`, `docker`, `host_path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Node directories to mount read-only, each from the operator's
    /// hostPath allowlist. Needs the `host_path` capability.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_paths: Vec<String>,
}

impl PodPlacementRequest {
    /// Whether this asks for nothing beyond the default pod.
    pub fn is_default(&self) -> bool {
        self.node.is_none()
            && self
                .resources
                .as_ref()
                .is_none_or(ResourceRequest::is_empty)
            && self.capabilities.is_empty()
            && self.host_paths.is_empty()
    }
}

/// A resource profile (WI-5002): `micro`, `small`, `medium` (today's size,
/// the default), `large`, or `custom`. `custom` takes explicit `cpu`,
/// `memory` and `tmp` (Kubernetes quantities; `tmp` is the session-tmp
/// size), needs an explicit `node`, and carries the caller's `audit` of that
/// node's free capacity, which goes in the audit row. Sizes are refused with
/// any other profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<String>,
}

impl ResourceRequest {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none()
            && self.cpu.is_none()
            && self.memory.is_none()
            && self.tmp.is_none()
            && self.audit.is_none()
    }
}

/// The placement the engine applied to a session's pod (WI-5002), shown on
/// the session's summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePodPlacement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmp: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_paths: Vec<String>,
}
