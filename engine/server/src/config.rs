use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::error::{ApiError, Result};

const DEFAULT_SCROLLBACK_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MUTATING_REQUEST_LIMIT_PER_MINUTE: u32 = 600;

/// Voicemode's STT base-URL list, exactly (1:1 with `VOICEMODE_STT_BASE_URLS`):
/// a local Whisper.cpp first, OpenAI's transcription endpoint as the fallback.
/// Documented, not defaulted — see `DEFAULT_STT_BASE_URLS` for why.
#[cfg(test)]
const VOICEMODE_STT_BASE_URLS: &[&str] = &["http://127.0.0.1:2022/v1", "https://api.openai.com/v1"];
/// Voicemode's TTS base-URL list, exactly (1:1 with `VOICEMODE_TTS_BASE_URLS`):
/// a local Kokoro first, OpenAI's speech endpoint as the fallback.
#[cfg(test)]
const VOICEMODE_TTS_BASE_URLS: &[&str] = &["http://127.0.0.1:8880/v1", "https://api.openai.com/v1"];

/// **Server-side speech is off until a deployment says where it runs.**
///
/// These defaulted to voicemode's local-first list, and that made `/api/config`
/// lie: a half is "enabled" when its list is non-empty, so a deployment with
/// nothing listening on `127.0.0.1:2022` still advertised
/// `assistant_stt_enabled: true`. The client then offered a microphone whose
/// every request fell through the list to a 404 — working, by the fallback
/// rule, but advertised as a capability the deployment does not have. That is
/// the shape to forbid: absence must read as absence.
///
/// Empty is therefore the honest default, and it is the chat key's rule applied to the
/// other end of the same wire — a key with no stated destination is an error,
/// so a destination nobody stated is not a configuration. An operator running
/// voicemode's backends pastes its list (above, and in
/// `deploy/vogt-stack.env.example`) and gets exactly voicemode's behaviour.
const DEFAULT_STT_BASE_URLS: &[&str] = &[];
const DEFAULT_TTS_BASE_URLS: &[&str] = &[];

/// One named OpenAI-compatible backend the assistant may run a turn against
///
/// A profile is a *route*, not a vendor integration: `base_url`, a key, and
/// the model and effort to use when a request does not say. That is why
/// adding OpenRouter beside The Claw Bay is configuration rather than code,
/// and why a Claude subscription is not expressible here — it has no HTTP
/// API to point a `base_url` at, and is spent through the `claude` CLI
/// session template instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantProfile {
    /// How a request asks for this profile. Unique across the deployment.
    pub name: String,
    pub base_url: String,
    /// Server-side only. Never advertised — `/api/config` carries names and
    /// models so a client can offer a choice, and nothing that could spend it.
    #[serde(serialize_with = "crate::secret::serialize_exposed")]
    pub api_key: crate::secret::Secret<String>,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Per-profile, because the hang this refuses is a property of one
    /// proxy's routes and not of the deployment: a second profile whose proxy
    /// serves `claude-*` correctly may say so without speaking for the first.
    #[serde(default)]
    pub allow_claude_proxy: bool,
}

/// The name the flat `assistant_*` keys are exposed under, so a deployment
/// that never heard of profiles still has one and can be named by a request.
pub const IMPLICIT_PROFILE_NAME: &str = "default";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTemplate {
    pub name: String,
    pub description: String,
    pub command: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub default_name: Option<String>,
    #[serde(default)]
    pub match_repo_names: Vec<String>,
    #[serde(default)]
    pub match_path_prefixes: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Session execution backend. `local` is the existing PTY implementation.
    #[serde(default = "default_session_backend")]
    pub backend: String,
    /// Built-in templates retain host support when their default is moved to
    /// the pod backend. Custom templates remain constrained by `backend`.
    /// Configuration may set this for a custom template as well; built-in
    /// templates derive it when their default backend is moved to pods.
    #[serde(default)]
    pub host_capable: bool,
    /// The mirror of `host_capable`: a host-default template that may also
    /// run in a pod when a caller asks for `placement=pod`. Its default stays
    /// the host, so adding this changes no existing start.
    #[serde(default)]
    pub pod_capable: bool,
}

fn default_session_backend() -> String {
    "local".to_string()
}

/// The backend the built-in templates run on (WI-3169):
/// `ENGINE_SESSION_BACKEND`, else `VOGT_ENGINE_SESSION_BACKEND`, else `local`.
/// `pod` needs pod backends enabled, so a deployment cannot name a backend
/// that every session start would then refuse.
fn default_templates_backend(pod_backends_enabled: bool) -> Result<String> {
    let value = ["ENGINE_SESSION_BACKEND", "VOGT_ENGINE_SESSION_BACKEND"]
        .into_iter()
        .find_map(|name| engine_env(name).ok().map(|v| (name, v)))
        .map(|(name, v)| (name, v.trim().to_ascii_lowercase()))
        .filter(|(_, v)| !v.is_empty());
    match value {
        None => Ok(default_session_backend()),
        Some((_, v)) if v == "local" => Ok(v),
        Some((name, v)) if v == "pod" => {
            if pod_backends_enabled {
                Ok(v)
            } else {
                Err(ApiError::Config(format!(
                    "{name}=pod needs ENGINE_POD_BACKENDS_ENABLED=true"
                )))
            }
        }
        Some((name, v)) => Err(ApiError::Config(format!(
            "{name} must be local or pod, got {v:?}"
        ))),
    }
}

impl SessionTemplate {
    /// Whether this template may run in a pod: pod is either its default or
    /// an opt-in the deployment (or caller) stated.
    pub fn supports_pod(&self) -> bool {
        self.backend == "pod" || self.pod_capable
    }

    /// Whether this template may run on the host: host is either its default
    /// or an opt-in.
    pub fn supports_host(&self) -> bool {
        self.backend != "pod" || self.host_capable
    }

    /// The built-in templates with every `local` one moved to `backend`.
    pub fn default_templates_on(backend: &str) -> Vec<Self> {
        let mut templates = Self::default_templates();
        for template in &mut templates {
            if template.backend == "local" {
                // A local default is host-only. A pod default may opt into
                // the host as well, preserving the built-in dual-placement
                // contract.
                template.host_capable = template.host_capable || backend == "pod";
                template.backend = backend.to_string();
            }
        }
        templates
    }

    pub fn default_templates() -> Vec<Self> {
        vec![
            SessionTemplate {
                name: "Shell".to_string(),
                description: "Default shell session".to_string(),
                command: None,
                cwd: None,
                env: vec![],
                default_name: Some("shell-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["shell".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                pod_capable: false,
            },
            // Runs in a pod; refused unless pod backends are enabled. No
            // command, so the image's entrypoint boots the CLI.
            SessionTemplate {
                name: "Pod".to_string(),
                description: "Session in a Kubernetes pod".to_string(),
                command: None,
                cwd: None,
                env: vec![],
                default_name: Some("pod-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["pod".to_string()],
                account: None,
                backend: "pod".to_string(),
                host_capable: false,
                pod_capable: false,
            },
            SessionTemplate {
                name: "Node Dev".to_string(),
                description: "Node.js development environment".to_string(),
                command: Some(vec!["bash".to_string()]),
                cwd: None,
                env: vec![("NODE_ENV".to_string(), "development".to_string())],
                default_name: Some("{repo_name}-node-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["node".to_string(), "web".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                pod_capable: false,
            },
            SessionTemplate {
                name: "Rust Build".to_string(),
                description: "Rust development with cargo".to_string(),
                command: Some(vec!["bash".to_string()]),
                cwd: None,
                env: vec![("RUST_BACKTRACE".to_string(), "1".to_string())],
                default_name: Some("{repo_name}-rust-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["rust".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                pod_capable: false,
            },
            // Agent CLIs, wrapped in the credential broker explicitly.
            // Automatic agent-auth wraps only sessions created *without* a
            // command, so a template that supplies one must opt in itself or
            // the provider starts with no brokered credentials.
            SessionTemplate {
                name: "Claude Code (protected)".to_string(),
                description: "Claude Code through agent-auth".to_string(),
                command: Some(vec![
                    "vogt-agent-auth".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "claude".to_string(),
                ]),
                cwd: None,
                env: vec![],
                default_name: Some("{repo_name}-claude-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["agent".to_string(), "claude".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                // The pod image carries Claude Code at the repo pin and the
                // entrypoint seeds its account bundle and MCP config, so a
                // deployment can ask for `placement=pod` without moving the
                // default off the host (WI-4130).
                pod_capable: true,
            },
            SessionTemplate {
                name: "Codex (protected)".to_string(),
                description: "Codex CLI through agent-auth".to_string(),
                command: Some(vec![
                    "vogt-agent-auth".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "codex".to_string(),
                ]),
                cwd: None,
                env: vec![],
                default_name: Some("{repo_name}-codex-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["agent".to_string(), "codex".to_string()],
                account: None,
                // Codex always runs in a session pod. The engine image keeps
                // INSTALL_AI_CLIENTS=false, so a host launch would otherwise
                // hang or fail only after the PTY starts (WI-3844).
                backend: "pod".to_string(),
                host_capable: false,
                pod_capable: false,
            },
            SessionTemplate {
                name: "OpenCode (protected)".to_string(),
                description: "OpenCode through agent-auth; capture is the sanitized export"
                    .to_string(),
                command: Some(vec![
                    "vogt-agent-auth".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "opencode".to_string(),
                ]),
                cwd: None,
                env: vec![],
                default_name: Some("{repo_name}-opencode-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["agent".to_string(), "opencode".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                // opencode is baked into the same pod image and the entrypoint
                // writes its MCP config, so the host default can also be
                // asked for as a pod (WI-4130).
                pod_capable: true,
            },
            // Antigravity CLI (WI-4967). The template only names the command;
            // the engine's agent-kind plumbing (launch flags, resume, screen)
            // is WI-4968. Pod only, as for Codex: the image bakes `agy` at the
            // agent-versions.env pin with its updater off, and the pod's
            // mcp-bootstrap writes its MCP config.
            SessionTemplate {
                name: "Antigravity (protected)".to_string(),
                description: "Google Antigravity CLI (agy) through agent-auth".to_string(),
                command: Some(vec![
                    "vogt-agent-auth".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "agy".to_string(),
                ]),
                cwd: None,
                env: vec![],
                default_name: Some("{repo_name}-agy-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["agent".to_string(), "agy".to_string()],
                account: None,
                backend: "pod".to_string(),
                host_capable: false,
                pod_capable: false,
            },
            SessionTemplate {
                name: "Antigravity (agy)".to_string(),
                description: "Google Antigravity CLI through agent-auth".to_string(),
                command: Some(vec![
                    "vogt-agent-auth".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "agy".to_string(),
                ]),
                cwd: None,
                env: vec![],
                default_name: Some("{repo_name}-agy-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["agent".to_string(), "agy".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                // Install and bootstrap are WI-4967; until then no pod.
                pod_capable: false,
            },
            SessionTemplate {
                name: "Python Env".to_string(),
                description: "Python development environment".to_string(),
                command: Some(vec!["bash".to_string()]),
                cwd: None,
                env: vec![("PYTHONUNBUFFERED".to_string(), "1".to_string())],
                default_name: Some("{repo_name}-py-{timestamp}".to_string()),
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec!["python".to_string()],
                account: None,
                backend: default_session_backend(),
                host_capable: false,
                pod_capable: false,
            },
        ]
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostPlacement {
    /// `ENGINE_HOST_PLACEMENT_ALLOW_WORKERS`: let workers and reviews ask for
    /// the host. Off by default; a transition override only (WI-4428 Q2).
    pub allow_workers: bool,
    /// `ENGINE_HOST_SESSION_CAP`: most live host sessions at once, counting
    /// shells, agent tasks and assistant starts. `0` is unlimited.
    pub session_cap: usize,
    /// `ENGINE_HOST_SESSION_SCRATCH_ROOT`: where each host session's `TMPDIR`,
    /// `CARGO_TARGET_DIR` and `XDG_CACHE_HOME` live. `None` puts them under
    /// `<state_dir>/host-scratch`.
    pub scratch_root: Option<std::path::PathBuf>,
    /// `ENGINE_HOST_WAKE_TRANSCRIPT_CHECK` (on unless set false): before a host
    /// wake resumes a Claude Code or Codex conversation, look for its
    /// transcript, and when it is gone start a new conversation and report it
    /// as lost (GH #1466). Off in a bare `Default`, for test agents that keep
    /// no transcripts.
    pub wake_transcript_check: bool,
    /// Where a host session's graft token is delivered (`graft/sessions/...`
    /// below it). `None` uses the process's config home (`XDG_CONFIG_HOME`,
    /// else `~/.config`). Set by tests, so they need no process-wide
    /// environment change (WI-4216); there is no environment variable.
    pub graft_config_home: Option<std::path::PathBuf>,
}

/// `ENGINE_POD_SALVAGE` (on unless explicitly off) and the retention bounds
/// `ENGINE_POD_SALVAGE_KEEP` / `ENGINE_POD_SALVAGE_MAX_BYTES`. Unparsable or
/// zero bounds fall back to the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PodSalvageSettings {
    pub enabled: bool,
    pub keep: usize,
    pub max_bytes: u64,
}

impl Default for PodSalvageSettings {
    fn default() -> Self {
        Self::from_lookup(|_| None)
    }
}

impl PodSalvageSettings {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        use vogt_engine_contract::salvage::{DEFAULT_KEEP_PER_SESSION, DEFAULT_MAX_SESSION_BYTES};
        Self {
            enabled: get("ENGINE_POD_SALVAGE")
                .map(|v| !matches!(v.trim(), "0" | "false" | "no" | "off"))
                .unwrap_or(true),
            keep: get("ENGINE_POD_SALVAGE_KEEP")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_KEEP_PER_SESSION),
            max_bytes: get("ENGINE_POD_SALVAGE_MAX_BYTES")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_MAX_SESSION_BYTES),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    /// The optional static break-glass token (`ENGINE_TOKEN`). Full
    /// capability, no actor of its own: its Vogt calls are attributed to the
    /// stack secret's actor. A deployment whose people all have a password
    /// login leaves it unset, and then every credential is a core token.
    pub token: Option<crate::secret::Secret<String>>,
    pub token_mutating_request_limit_per_minute: u32,
    pub scrollback_bytes: usize,
    pub default_shell: String,
    pub default_cwd: std::path::PathBuf,
    pub activity_idle_after_ms: u64,
    /// How long a session may sit continuously `Idle` before the idle-stall
    /// watcher fires a one-shot push notification. Distinct from
    /// `activity_idle_after_ms` (which is a short quiet-window before
    /// `Running` collapses to `Idle`); this is a much longer "nobody has
    /// looked at this in a while" threshold.
    pub idle_stall_after_ms: u64,
    /// Root the file API operates inside. Any request path is resolved
    /// against this and rejected if it escapes the root.
    pub workspace_root: std::path::PathBuf,
    /// URL the web UI's GUI tab should iframe. Phase 5: point this at
    /// Selkies-GStreamer or KasmVNC. None disables the GUI tab.
    pub gui_stream_url: Option<String>,
    /// Operator attestation that the configured stream has passed an
    /// end-to-end launch-and-render check. False keeps every GUI affordance
    /// withdrawn even when a URL and streamer package are present.
    pub gui_stream_verified: bool,
    /// Whether the deprecated `?token=` query parameter on the WebSocket
    /// attach is still accepted. Off by default: a token in the query
    /// string lands in every front proxy's access log, browser history and
    /// Referer-adjacent surface, and the PWA has spoken first-frame auth for
    /// releases. Set `ENGINE_WS_QUERY_TOKEN=true` only to keep a not-yet-
    /// redeployed client working; every use is logged and the path is slated
    /// for removal.
    pub ws_query_token_allowed: bool,
    /// How often the engine sends a WebSocket Ping to each attached socket
    /// (WI-2704). A socket that sends nothing back — no Pong, no frame — for
    /// two intervals is closed `4000 idle`, so a half-open phone socket is
    /// noticed in well under a minute. `ENGINE_WS_PING_INTERVAL_MS`,
    /// default 20 s.
    pub ws_ping_interval: std::time::Duration,
    /// Whether a WebPush subscription may name a non-https or non-routable
    /// (loopback/RFC-1918/link-local) endpoint. Off by default: the
    /// dispatcher POSTs to the stored endpoint from inside the pod netns, so
    /// an attacker-chosen one is a blind SSRF into the loopback core, the
    /// tailnet, or the host network. An operator running an internal push
    /// relay (or a test with a loopback stand-in service) sets it on.
    pub push_allow_insecure_endpoints: bool,
    /// Where persistent state lives (push subscriptions, VAPID keys).
    /// Defaults to $HOME/.local/share/vogt-engine.
    pub state_dir: std::path::PathBuf,
    /// FCM service-account JSON (the full contents, not a path). Read from
    /// the file `ENGINE_FCM_SERVICE_ACCOUNT_FILE` (or `fcm_service_account_file`
    /// in the config file) names, or — still accepted, and warned about —
    /// inline from `ENGINE_FCM_SERVICE_ACCOUNT_JSON`. Empty disables FCM push
    /// (web-push still works for browser subscriptions).
    ///
    /// A file, because the document carries a private key. Every process
    /// this engine starts inherits its environment, and `/proc/<pid>/environ`
    /// is readable by anything running as the same user — which is every
    /// agent session. The inline form is read once and removed from
    /// this process's environment before any session is spawned, but the
    /// only shape that keeps the key out of the environment altogether is
    /// the file.
    pub fcm_service_account_json: Option<String>,
    /// VAPID `subject` (`mailto:` or `https:` URL). RFC 8292 requires this on
    /// the JWT we sign for web-push.
    pub vapid_subject: String,
    /// Comma-separated allow-list of origins for the CORS layer. Defaults to
    /// the production origin plus the local Vite dev origin. Override with
    /// `ENGINE_ALLOWED_ORIGINS` (comma-separated) or the config file.
    pub allowed_origins: Vec<String>,
    /// When enabled, default interactive sessions are started through the
    /// agent-auth helper so forge and CI credentials are
    /// available in the child shell without exporting them from PID 1.
    pub auto_agent_auth: bool,
    /// Helper executable used when `auto_agent_auth` is enabled.
    pub agent_auth_helper: std::path::PathBuf,
    /// The installed Codex accepts `--session-id` (the WI-1126 fork, pinned
    /// by WI-1142). The image bakes that fork, so a fresh Codex launch is
    /// pinned to the engine session id by default (WI-1354): without the pin
    /// the engine does not know the conversation and hibernation is refused.
    /// Set `VOGT_CODEX_SESSION_ID=false` when the binary is stock npm Codex,
    /// which refuses an unknown flag and would not start.
    pub codex_session_id: bool,
    /// Codex's `approval_policy` for a driven session's default and
    /// accept-edits postures (`ENGINE_CODEX_APPROVAL_POLICY`, WI-2028): one of
    /// `untrusted`, `on-failure`, `on-request`, `never`. `never` unless the
    /// deployment says otherwise, so a worker runs the commands its task
    /// needs instead of stopping for a person to approve each one; set
    /// `on-request` to restore per-command prompts.
    pub codex_approval_policy: String,
    /// The Codex home whose `sessions/<YYYY>/<MM>/<DD>/rollout-…-<conversation>.jsonl`
    /// rollouts a pod Codex session writes back are stored under (WI-3867), so
    /// `session_last_reply` finds them by conversation id as it does for a host
    /// session. `ENGINE_CODEX_TRANSCRIPT_ROOT`, else the parent of the core's
    /// `session_transcript_roots.codex` (WI-3865: the writer follows the reader
    /// even when the engine's `$HOME` is not the deployment's transcript home),
    /// else `$CODEX_HOME`, else `$HOME/.codex`. `None` turns the path off (no
    /// home could be resolved).
    pub codex_transcript_root: Option<std::path::PathBuf>,
    /// `ENGINE_AGENT_AUTH_SECRETS`, parsed: what a deployment declared for
    /// sessions, and therefore the policy the on-demand secret broker
    /// enforces. Empty when nothing is declared, which turns the
    /// broker off. A malformed line is a startup error, not a silent skip —
    /// the helper would refuse every session launch over it anyway.
    pub agent_auth_secrets: Vec<crate::secret_broker::ManifestSecret>,
    /// `ENGINE_AGENT_AUTH_SECRETS_FILE`: a manifest file, same grammar, that
    /// the engine re-reads at every session launch and broker call (WI-3491).
    /// Its lines add to `agent_auth_secrets`, so a deployment adds a secret
    /// for sessions by editing the file — no engine restart. A missing file
    /// adds nothing; a malformed one adds nothing and is logged.
    pub agent_auth_secrets_file: Option<std::path::PathBuf>,
    /// `ENGINE_LLM_PROVIDERS_FILE`: the LLM provider registry, re-read at
    /// every launch (WI-3491, see `llm_providers`). Each provider's key joins
    /// the agent-auth manifest and a Codex session gets its `model_providers`
    /// table, so a provider is added or removed with no restart.
    pub llm_providers_file: Option<std::path::PathBuf>,
    /// `ENGINE_LLM_MODEL_ALLOWLIST`: model ids a launch may request beyond
    /// the ones the LLM provider registry's `models` lists name, comma- or
    /// space-separated (WI-4138). The registry is the known-model source; this
    /// is the explicit escape hatch for a provider that serves a model without
    /// listing it, and for a template whose models live outside that registry.
    pub llm_model_allowlist: Vec<String>,
    /// `ENGINE_AGENT_GRANT_PROJECTS`: secrets-manager projects, beyond the
    /// ones the manifest already names, that a person-approved grant may
    /// fetch from (WI-973). Space- or comma-separated project ids.
    pub agent_grant_projects: Vec<String>,
    /// `ENGINE_AGENT_GRANT_WRITE_PROJECTS`: optional allowlist of
    /// secrets-manager projects that a person-approved `mode=write` grant may
    /// write to (WI-5746). Space- or comma-separated project ids.
    ///
    /// When unset (`None`), every grantable project (manifest +
    /// `ENGINE_AGENT_GRANT_PROJECTS`) may accept write grants. When set
    /// (`Some(list)`), only projects in `list` accept `mode=write` grants;
    /// setting it empty denies write grants on all projects.
    pub agent_grant_write_projects: Option<Vec<String>>,
    /// Session templates available for quick session creation.
    pub session_templates: Vec<SessionTemplate>,
    /// Permit templates to select the optional Kubernetes pod backend.
    /// Disabled by default so an unconfigured engine remains local-only.
    pub pod_backends_enabled: bool,
    /// Who may run on the host, how many host sessions may run at once, and
    /// where each host session's scratch dirs live (WI-4428).
    pub host_placement: HostPlacement,
    /// The backend the deployment's default templates run on
    /// (`ENGINE_SESSION_BACKEND`): `pod` means a bare start is a pod start.
    pub session_default_backend: String,
    /// Bearer key for the assistant's LLM backend. Sourced from
    /// `ENGINE_ASSISTANT_API_KEY` env or config file. Empty disables the
    /// assistant surface entirely (routes 404, PWA hides the tab).
    pub assistant_api_key: Option<crate::secret::Secret<String>>,
    /// OpenAI-compatible base URL for the assistant backend.
    pub assistant_base_url: String,
    /// Model id sent to the assistant backend.
    pub assistant_model: String,
    /// Upper bound on tool-call rounds per user message.
    pub assistant_max_tool_calls: u32,
    /// How many sessions the assistant may start per conversation per rolling
    /// hour. Counted when a start is delivered, not when it is proposed.
    pub assistant_starts_per_hour: u32,
    /// Optional `reasoning_effort` forwarded to the backend (e.g. "minimal").
    pub assistant_reasoning_effort: Option<String>,
    /// Send `claude-*` model ids to the OpenAI-compatible backend anyway.
    ///
    /// Off by default because those proxy routes hang rather than answer
    /// (`docs/ENGINE.md` §6, validated August 2026) and a hang is the worst
    /// failure a chat surface can have: it looks like thinking. The escape
    /// hatch exists because the fault is a *proxy's*, not the model's — a
    /// deployment whose proxy serves them correctly is entitled to say so,
    /// and to own the result.
    pub assistant_allow_claude_proxy: bool,
    /// Named backends beside the one the flat keys above describe.
    /// The flat keys become the implicit `default` profile when a key is set,
    /// so this list is *additional* and may be empty.
    pub assistant_profiles: Vec<AssistantProfile>,
    /// Which profile a request that names none runs against. `None` means the
    /// implicit `default` when it exists, else the first configured profile.
    pub assistant_default_profile: Option<String>,
    /// Retention horizon for the durable assistant interaction log, in
    /// days. Enforced on a schedule so the horizon is a configured maximum
    /// rather than whatever the last caller passed. Defaults to 30.
    pub assistant_log_retention_days: u32,
    /// Retention horizon for archived session history (the FTS index and the
    /// raw scrollback logs), in days. Enforced by a daily sweep, mirroring the
    /// assistant-log horizon, so `history.db` and `session-logs/` cannot grow
    /// without bound. Defaults to 30; `0` disables the sweep (keep forever).
    pub history_retention_days: u32,
    /// How many trailing bytes of each *live* session's scrollback a history
    /// search scans when `include_live` is set. Bounds the per-search cost of
    /// live coverage (no DB writes; the scan is read-only). Defaults to 256
    /// KiB.
    pub history_live_scan_bytes: u64,
    /// Server-side speech, configured **independently of the chat
    /// profile**: the whole point of the requirement is that a deployment
    /// whose chat runs through OpenRouter (which does not front audio
    /// uniformly) can still point STT and TTS at their own OpenAI-compatible
    /// audio provider — a cloud endpoint or a local Whisper.cpp/Kokoro pair,
    /// interchangeable by configuration.
    ///
    /// The base URLs are an **ordered list**, adopting voicemode's
    /// `VOICEMODE_STT_BASE_URLS` / `VOICEMODE_TTS_BASE_URLS` semantics: the
    /// engine tries entry 1, and on a connection failure or non-2xx moves to
    /// the next — local first, cloud fallback. Only when the whole list is
    /// unconfigured (empty) or every entry fails does the route return 404, so
    /// the client falls back to on-device or typed input.
    ///
    /// The key is reused for whichever entry needs one — the cloud endpoint —
    /// while a local Whisper.cpp / Kokoro entry needs none, so an entry may
    /// succeed with no key. A key set against an *empty* list is a startup
    /// error, the same destination rule the chat key follows.
    ///
    /// Defaults mirror voicemode exactly (1:1 with `VOICEMODE_*`): STT
    /// `http://127.0.0.1:2022/v1,https://api.openai.com/v1` with model
    /// `whisper-1`; TTS `http://127.0.0.1:8880/v1,https://api.openai.com/v1`
    /// with model `tts-1-hd` and voice `nova`.
    pub assistant_stt_base_urls: Vec<String>,
    pub assistant_stt_api_key: Option<crate::secret::Secret<String>>,
    /// Transcription model sent to `/audio/transcriptions`. Defaults to
    /// `whisper-1` (voicemode's OpenAI transcription model; a local Whisper.cpp
    /// server serving `large-v2` answers the same OpenAI-compatible route).
    pub assistant_stt_model: String,
    /// ISO language sent with every transcription (`en` by default). Empty
    /// leaves detection to the backend. A faster-whisper CPU spends a second
    /// or two detecting language on the first 30s of every clip when this is
    /// unset, and a call is one language. A client of `/api/assistant/stt`
    /// may override it per upload.
    pub assistant_stt_language: String,
    pub assistant_tts_base_urls: Vec<String>,
    pub assistant_tts_api_key: Option<crate::secret::Secret<String>>,
    /// Speech model sent to `/audio/speech`. Defaults to `tts-1-hd` (voicemode).
    pub assistant_tts_model: String,
    /// Voice name sent to `/audio/speech`; `/audio/speech` requires one.
    /// Defaults to `nova` (voicemode's cloud default).
    pub assistant_tts_voice: String,
    /// `response_format` sent to `/audio/speech`. Defaults to `mp3` — what a
    /// cloud provider (OpenAI, Groq) serves and what the browser plays — but a
    /// self-hosted backend may only speak one container. The bundled
    /// `vogt-voice` Piper sidecar returns `wav` and rejects anything else, so
    /// the shipped stack sets this to `wav`; the engine passes the upstream
    /// content type straight through, so either plays in the PWA.
    pub assistant_tts_format: String,
    /// Bounded per-attempt timeout for a single speech upstream, in
    /// milliseconds. Applied to each entry in the base-URL list independently,
    /// so a hanging or dead first endpoint cannot stall the request — the
    /// engine gives up on it within this window and moves to the next. Defaults
    /// to 30_000 (30s), enough for a cold local Whisper/Kokoro model yet
    /// bounded; a test can lower it. This is the *per-attempt* bound, not the
    /// whole request, which may try several entries.
    pub assistant_speech_attempt_timeout_ms: u64,
    /// Where vogt-core imports repositories, when this container runs one.
    /// Read from `VOGT_IMPORT_ROOT` — the core's own variable name, left
    /// unprefixed on purpose: one name for one thing. Read once here rather
    /// than per request, so a readiness check
    /// reports the configuration the process started with.
    pub vogt_import_root: Option<std::path::PathBuf>,
    /// The directory vogt-core has been told is *this* server's `state_dir`,
    /// read from `VOGT_ENGINE_STATE_DIR` — the core's own variable name, for
    /// the same reason as the one above. It is what makes `vogt backup` cover
    /// the product rather than the core, and it is a second place
    /// naming a path this process already knows: if the two drift, the backup
    /// keeps succeeding and covers a directory the engine does not use.
    pub vogt_engine_state_dir: Option<std::path::PathBuf>,
    /// The URL clients reach *this* server at.
    ///
    /// Configured, never inferred, and no default: the URL is an **exposure**
    /// value, not an allocation. This process binds a container port and is
    /// published somewhere else entirely — a tailnet address, a reverse proxy,
    /// a different port — and a URL it guessed would be wrong in exactly the
    /// deployment the field exists for. From a client, a wrong URL and an
    /// unreachable one look the same.
    ///
    /// That argument was first made for the core, when the core was the door.
    /// It holds one hop out, because it did not weaken on the way: a fronted
    /// process can no more infer this door's published address than this door
    /// could infer its own. `None` is reported as "nobody has said", never
    /// filled in.
    pub public_url: Option<String>,
    /// Public URL used by pod sessions to reach the engine. Local sessions
    /// deliberately continue to use the loopback URL.
    pub agent_auth_public_url: Option<String>,
    /// The pod backend settings (`ENGINE_POD_*`), parsed once at load.
    pub pod: crate::pod_backend::PodConfig,
    /// Pod salvage switch and retention bounds, parsed once at load.
    pub pod_salvage: PodSalvageSettings,
    /// Graft source-provider settings (`ENGINE_POD_GRAFT_*`), parsed once at load.
    pub graft: crate::graft_provider::GraftSettings,
    /// `ENGINE_WORKSPACE_SIZE_TTL`, parsed once at load.
    pub workspace_size_ttl: std::time::Duration,
    /// Escalation ladder timings (`ENGINE_ESCALATION_*`), parsed once at load.
    pub escalation_ladder: crate::escalation_ladder::LadderConfig,
    /// Optional Cadastre MCP endpoint for pod sessions. Unset means no
    /// Cadastre entry is handed to a pod (the tailnet default is unreachable).
    pub cadastre_mcp_url: Option<String>,
    /// Optional origin of a second, remote Vogt that pod sessions reach as
    /// the `vogt-prod` MCP server (WI-4289). Unset means no entry; set, the
    /// entry is handed out only while the agent-auth manifest declares
    /// `VOGT_PROD_TOKEN` or the session holds a grant for it.
    pub vogt_prod_mcp_url: Option<String>,
    /// Which deployment lane this engine serves (WI-4489): `ENGINE_LANE`,
    /// e.g. `dev` or `prod`. A `dev` engine never hands out the remote Vogt:
    /// `vogt_prod_mcp_url` is dropped at load, and the broker refuses
    /// `VOGT_PROD_TOKEN` to every session, whatever else is configured.
    pub lane: Option<String>,
    /// Explicit opt-in that lets a `dev` lane keep the vogt-prod bridge
    /// (WI-4601): `ENGINE_ALLOW_DEV_PROD_BRIDGE`, default off. Set, the
    /// `vogt-prod` URL is kept and `VOGT_PROD_TOKEN` can be brokered on the
    /// dev lane under the same full-set/oversight rules as any other lane.
    /// Unset, WI-4489's fence applies unchanged.
    pub allow_dev_prod_bridge: bool,
    /// Optional crw MCP URL (path included) for pod sessions (WI-4489). The
    /// host default is a tailnet address a pod cannot reach, so unset means
    /// no crw entry in a pod.
    pub crw_mcp_url: Option<String>,
    /// Base URL of vogt-core on loopback. None disables `/api/vogt` and
    /// `/mcp`: they answer 503 with a named reason rather than
    /// pretending the core is empty. The engine itself keeps
    /// serving — sessions do not depend on the core.
    pub vogt_core_url: Option<String>,
    /// The stack secret: the one credential the two halves share. The core
    /// adopted it at `init` as its own front-door actor, so this engine
    /// recognises it as `vogt-core` when the core calls in to start a
    /// session, presents it on the event feed it follows, and lends it to
    /// the break-glass `token` for `/api/vogt`. Server-side only: a browser
    /// holds a session minted by a password login, never this.
    pub vogt_core_token: Option<crate::secret::Secret<String>>,
    /// Where the runtime-pinned agent CLIs live and how they are moved:
    /// the root, the installer, the image's tool table and resolved pins. Read
    /// from the same `VOGT_AGENT_CLI_*` variables the shell half honours, so
    /// the engine and the entrypoint agree by construction.
    pub agent_clis: crate::agent_clis::AgentCliPaths,
    /// When the engine hibernates sessions by itself (WI-912): off unless
    /// `ENGINE_HIBERNATE_IDLE_AFTER` or `ENGINE_HIBERNATE_MEMAVAILABLE_BELOW`
    /// is set (`hibernate_policy`).
    pub hibernation: crate::hibernate_policy::Policy,
    /// How long a quiet, finished session stays on the default list
    /// (WI-1289). `None` (`ENGINE_SESSION_LIST_RETAIN_AFTER=off`) never hides
    /// one. The default is six hours.
    pub session_list_retain_after: Option<std::time::Duration>,
    /// What a stopped session keeps in memory, and for how long (WI-4290).
    pub stopped_sessions: StoppedRetention,
    /// The live call's switch and turn-taking timings (WI-960). A call is
    /// offered only when this is enabled *and* the assistant, STT and TTS
    /// are all configured.
    pub assistant_call: crate::call::CallPolicy,
    /// Re-driving autopilot sessions (WI-949): how long one sits at its
    /// prompt before it is told to carry on, and the most nudges it gets
    /// (`ENGINE_AUTOPILOT_NUDGE_AFTER`, `ENGINE_AUTOPILOT_MAX_NUDGES`).
    pub autopilot: crate::autopilot::Policy,
    /// Event-driven oversight wake, low-frequency safety heartbeat, and
    /// mechanical rules that run without an LLM turn (WI-5058).
    pub oversight_wake: crate::oversight_wake::Policy,
    pub oversight_rotate: crate::oversight_rotate::RotationPolicy,
    /// How long a fresh briefed session gets to come to rest and to start its
    /// first turn before the engine presses Enter or reports it blocked
    /// (WI-4068). Fixed in production; a field so tests can shorten it.
    pub first_turn: crate::first_turn::Policy,
    /// Enforcing session budgets (WI-1245 / C7): the percent of a turn or
    /// context limit that warns, and how often live sessions are checked
    /// (`ENGINE_BUDGET_SOFT_PCT`, `ENGINE_BUDGET_TICK_SECS`; a tick of 0
    /// enforces nothing).
    pub budget: crate::budget::Policy,
    /// Answering Claude Code's per-directory trust questions before a
    /// session starts (`claude_config`). On unless
    /// `ENGINE_AGENT_QUIET_ONBOARDING=0`; off in a hand-built config.
    pub agent_onboarding: crate::claude_config::Onboarding,
    /// `ENGINE_SESSION_RSS_WARN` (`8GiB`): a session whose process tree's
    /// resident memory reaches this is flagged `over_threshold` on its
    /// summary (`resources`). Unset flags nothing; usage is reported either
    /// way.
    pub session_rss_warn_bytes: Option<u64>,
    /// `ENGINE_WORKTREE_CLEAN_ON_HIBERNATE` set true: a hibernation also
    /// removes regenerable build output from the session's linked worktree
    /// (`worktree_clean`). Off by default: a hibernated session is woken to
    /// carry on, and every engine shutdown hibernates every live session.
    pub worktree_clean_on_hibernate: bool,
    /// On by default (WI-1750), off when `ENGINE_WORKTREE_CLEAN_ON_HIBERNATE`
    /// is false: stopping or removing a session whose directory is a linked
    /// git worktree removes regenerable build output there. Never a repo's
    /// main checkout.
    pub worktree_clean_on_stop: bool,
    /// `ENGINE_WORKTREE_REMOVE_ON_STOP` set true (WI-1774): after a stop's
    /// cleanup, also `git worktree remove` the linked worktree when it is
    /// clean, merged or pushed, has no stash entries on its branch, and no
    /// other running or hibernated session works there; the merged branch
    /// goes with it. Off by default. Needs cleanup on stop to be on.
    pub worktree_remove_on_stop: bool,
    /// `ENGINE_SCRATCH_PRUNE_GB` (2): with cleanup on, a hibernation drops
    /// Cargo `target` dirs from the session's Claude scratchpad and any
    /// top-level entry there larger than this; a stop removes the scratchpad
    /// (`session_scratch`, WI-1810).
    pub scratch_prune_bytes: u64,
    /// `ENGINE_MIN_FREE_PERCENT` (10): a new session is refused while the
    /// workspace or temp volume has less free than this. 0 turns it off.
    pub min_free_percent: u8,
    /// `ENGINE_SHARED_CARGO_TARGET_DIR` (`<tmp>/claude-<uid>/cargo-target`;
    /// `off` disables): Cargo builds inside a session's Claude scratch
    /// directory use `<this>/<repo>`, one target per repository, instead of
    /// a fresh one per scratch worktree. The session's own worktree is not
    /// affected (`session_scratch::write_scratch_cargo_config`).
    pub shared_cargo_target_dir: Option<std::path::PathBuf>,
    /// `ENGINE_SHARED_CARGO_TARGET_MAX_GB` (40): a repository's shared
    /// scratch target over this is removed when a session stops.
    pub shared_cargo_target_max_bytes: u64,
    /// `ENGINE_DISK_WARN_PERCENT` (85): the workspace volume's used percent
    /// above which sweep and status carry a needs-attention disk row.
    pub disk_warn_percent: u8,
    /// `ENGINE_METRICS_ADDR` (`0.0.0.0:9464`): where `GET /metrics` is
    /// served, on a listener of its own (`crate::metrics`). Unset, nothing
    /// listens.
    pub metrics_bind: Option<SocketAddr>,
    /// Quick chats (WI-1097): which agent CLI drives them, the models the
    /// picker offers, and how long an idle chat process and an unanswered
    /// approval live (`ENGINE_CHAT_*`). Off in a hand-built config.
    pub chat: crate::chats::ChatPolicy,
    /// `ENGINE_ECONOMICS_TICK_SECS` (15): how often the economics tailer reads
    /// each live session's transcript (`economics`). Zero disables it. A
    /// hand-built config starts disabled.
    pub economics_tick: std::time::Duration,
    /// `ENGINE_COMPACTION_LOOP_THRESHOLD`: compactions in a row, with fewer than
    /// two tool calls between them, after which the economics tailer marks the
    /// session blocked (WI-2834). Zero disables the guard, as does a disabled
    /// tailer. A hand-built config starts disabled.
    pub compaction_loop_threshold: u32,
    /// The home the economics tailer reads transcripts under. `None` uses the
    /// process home; tests set it so they never touch the real one.
    pub economics_home: Option<std::path::PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    bind: Option<String>,
    token: Option<String>,
    token_mutating_request_limit_per_minute: Option<u32>,
    scrollback_bytes: Option<usize>,
    default_shell: Option<String>,
    default_cwd: Option<String>,
    activity_idle_after_ms: Option<u64>,
    idle_stall_after_ms: Option<u64>,
    workspace_root: Option<String>,
    gui_stream_url: Option<String>,
    gui_stream_verified: Option<bool>,
    ws_query_token_allowed: Option<bool>,
    ws_ping_interval_ms: Option<u64>,
    push_allow_insecure_endpoints: Option<bool>,
    state_dir: Option<String>,
    fcm_service_account_json: Option<String>,
    fcm_service_account_file: Option<String>,
    vapid_subject: Option<String>,
    allowed_origins: Option<Vec<String>>,
    auto_agent_auth: Option<bool>,
    agent_auth_helper: Option<String>,
    codex_session_id: Option<bool>,
    codex_approval_policy: Option<String>,
    codex_transcript_root: Option<String>,
    /// Mirrors the core's `session_transcript_roots`, read so a pod Codex
    /// write-back lands where `session.last_reply` reads (WI-3865).
    session_transcript_roots: Option<BTreeMap<String, String>>,
    session_templates: Option<Vec<SessionTemplate>>,
    pod_backends_enabled: Option<bool>,
    assistant_api_key: Option<String>,
    assistant_base_url: Option<String>,
    assistant_model: Option<String>,
    assistant_allow_claude_proxy: Option<bool>,
    assistant_max_tool_calls: Option<u32>,
    assistant_starts_per_hour: Option<u32>,
    assistant_reasoning_effort: Option<String>,
    assistant_profiles: Option<Vec<AssistantProfile>>,
    assistant_default_profile: Option<String>,
    assistant_log_retention_days: Option<u32>,
    history_retention_days: Option<u32>,
    history_live_scan_bytes: Option<u64>,
    assistant_stt_base_urls: Option<Vec<String>>,
    assistant_stt_api_key: Option<String>,
    assistant_stt_model: Option<String>,
    assistant_stt_language: Option<String>,
    assistant_tts_base_urls: Option<Vec<String>>,
    assistant_tts_api_key: Option<String>,
    assistant_tts_model: Option<String>,
    assistant_tts_voice: Option<String>,
    assistant_tts_format: Option<String>,
    assistant_speech_attempt_timeout_ms: Option<u64>,
    public_url: Option<String>,
    agent_auth_public_url: Option<String>,
    cadastre_mcp_url: Option<String>,
    vogt_prod_mcp_url: Option<String>,
    lane: Option<String>,
    allow_dev_prod_bridge: Option<bool>,
    crw_mcp_url: Option<String>,
    vogt_core_url: Option<String>,
    vogt_core_token: Option<String>,
    vogt_core_token_file: Option<String>,
}

fn read_file_config(file: Option<&Path>) -> Result<FileConfig> {
    Ok(match file {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| ApiError::Config(format!("reading {}: {e}", path.display())))?;
            toml::from_str(&raw)
                .map_err(|e| ApiError::Config(format!("parsing {}: {e}", path.display())))?
        }
        None => FileConfig::default(),
    })
}

/// `ENGINE_BIND` is the env name; the CLI flag still wins.
/// Precedence: CLI flag > env > config file.
fn resolve_bind(cli_bind: Option<String>, file_bind: Option<String>) -> Result<SocketAddr> {
    let bind_str = cli_bind
        .or_else(|| {
            engine_env("ENGINE_BIND")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or(file_bind)
        .unwrap_or_else(|| "127.0.0.1:8910".to_string());
    let bind: SocketAddr = bind_str
        .parse()
        .map_err(|e| ApiError::Config(format!("invalid bind {bind_str:?}: {e}")))?;
    Ok(bind)
}

/// The static break-glass token, when one is set, held to the same floor a
/// core token is.
fn resolve_token(cli_token: Option<String>, file_token: Option<String>) -> Result<Option<String>> {
    let token = cli_token
        .or_else(|| {
            engine_env("ENGINE_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or(file_token)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(value) = token.as_deref() {
        if value.len() < 16 {
            return Err(ApiError::Config(
                "token must be at least 16 characters".into(),
            ));
        }
    }
    Ok(token)
}

struct AssistantChat {
    profiles: Vec<AssistantProfile>,
    default_profile: Option<String>,
    api_key: Option<String>,
    key_present: bool,
}

fn resolve_assistant_chat(
    file_profiles: Option<Vec<AssistantProfile>>,
    file_default_profile: Option<String>,
    file_api_key: Option<String>,
) -> Result<AssistantChat> {
    let mut assistant_profiles = file_profiles.unwrap_or_default();
    if let Some(env_profiles) = parse_assistant_profiles_env("ENGINE_ASSISTANT_PROFILES_JSON")? {
        assistant_profiles.extend(env_profiles);
    }
    let assistant_default_profile = file_default_profile
        .or_else(|| engine_env("ENGINE_ASSISTANT_DEFAULT_PROFILE").ok())
        .filter(|s| !s.trim().is_empty());
    let assistant_api_key = file_api_key
        .or_else(|| engine_env("ENGINE_ASSISTANT_API_KEY").ok())
        .filter(|s| !s.trim().is_empty());
    let assistant_key_present = assistant_api_key.is_some();
    validate_assistant_profiles(
        assistant_key_present,
        &assistant_profiles,
        assistant_default_profile.as_deref(),
    )?;
    Ok(AssistantChat {
        profiles: assistant_profiles,
        default_profile: assistant_default_profile,
        api_key: assistant_api_key,
        key_present: assistant_key_present,
    })
}

/// One half (STT or TTS) of the server-side speech settings: the ordered
/// base-URL fallback list and the API key, validated together.
fn resolve_speech_half(
    label: &str,
    kind: &str,
    file_base_urls: Option<Vec<String>>,
    file_api_key: Option<String>,
    base_urls_env: &str,
    default_base_urls: &[&str],
    api_key_env: &str,
) -> Result<(Vec<String>, Option<String>)> {
    let base_urls = parse_url_list(
        file_base_urls,
        engine_env(base_urls_env).ok(),
        default_base_urls,
    );
    let api_key = file_api_key
        .or_else(|| engine_env(api_key_env).ok())
        .filter(|s| !s.trim().is_empty());
    validate_speech_half(label, kind, &base_urls, &api_key)?;
    Ok((base_urls, api_key))
}

fn resolve_workspace_root(file_root: Option<String>) -> std::path::PathBuf {
    let workspace_root_raw = file_root.map(std::path::PathBuf::from);
    let workspace_root_candidate = workspace_root_raw
        .or_else(|| dirs_home().map(|h| h.join("Working")))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    // Canonicalise if possible, but do not make a missing default tree fatal:
    // a stranger cloning the repo has no `$HOME/Working`, so fall back to the
    // current directory (canonicalised) and finally to the raw path rather than
    // aborting startup. A deployment that wants a specific root sets
    // `workspace_root` in the config file and gets that path back.
    workspace_root_candidate
        .canonicalize()
        .or_else(|_| std::env::current_dir().and_then(|d| d.canonicalize()))
        .unwrap_or(workspace_root_candidate)
}

fn resolve_codex_transcript_root(
    file_session_roots: Option<BTreeMap<String, String>>,
    file_codex_root: Option<String>,
) -> Result<Option<std::path::PathBuf>> {
    let session_roots = session_transcript_roots(
        file_session_roots,
        engine_env("VOGT_SESSION_TRANSCRIPT_ROOTS").ok(),
    )?;
    let home = dirs_home();
    let codex_transcript_root = engine_env("ENGINE_CODEX_TRANSCRIPT_ROOT")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| file_codex_root.map(std::path::PathBuf::from))
        .or_else(|| {
            session_roots
                .get("codex")
                .and_then(|root| codex_home_for_transcript_root(root, home.as_deref()))
        })
        .or_else(|| std::env::var_os("CODEX_HOME").map(std::path::PathBuf::from))
        .or_else(|| home.map(|home| home.join(".codex")));
    Ok(codex_transcript_root)
}

fn resolve_host_placement() -> Result<HostPlacement> {
    Ok(HostPlacement {
        allow_workers: match engine_env("ENGINE_HOST_PLACEMENT_ALLOW_WORKERS") {
            Ok(v) => parse_bool_env("ENGINE_HOST_PLACEMENT_ALLOW_WORKERS", &v)?,
            Err(std::env::VarError::NotPresent) => false,
            Err(e) => {
                return Err(ApiError::Config(format!(
                    "reading ENGINE_HOST_PLACEMENT_ALLOW_WORKERS: {e}"
                )))
            }
        },
        session_cap: parse_usize_env("ENGINE_HOST_SESSION_CAP")?.unwrap_or(0),
        wake_transcript_check: match engine_env("ENGINE_HOST_WAKE_TRANSCRIPT_CHECK") {
            Ok(v) => parse_bool_env("ENGINE_HOST_WAKE_TRANSCRIPT_CHECK", &v)?,
            Err(std::env::VarError::NotPresent) => true,
            Err(e) => {
                return Err(ApiError::Config(format!(
                    "reading ENGINE_HOST_WAKE_TRANSCRIPT_CHECK: {e}"
                )))
            }
        },
        scratch_root: engine_env("ENGINE_HOST_SESSION_SCRATCH_ROOT")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from),
        graft_config_home: None,
    })
}

fn resolve_vogt_core_token(
    file_token_file: Option<&str>,
    file_token: Option<String>,
) -> Result<Option<String>> {
    let vogt_core_token = match read_token_path(file_token_file)? {
        Some(value) => Some(value),
        None => match file_token {
            Some(value) => Some(value),
            None => match read_token_file("VOGT_CORE_TOKEN_FILE")? {
                Some(value) => Some(value),
                None => std::env::var("VOGT_CORE_TOKEN").ok(),
            },
        },
    };
    Ok(vogt_core_token)
}

fn vogt_core_url_configured(file_url: Option<&str>) -> bool {
    file_url.map(str::trim).filter(|s| !s.is_empty()).is_some()
        || std::env::var("VOGT_CORE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_some()
}

fn resolve_assistant_base_url(
    file_base_url: Option<String>,
    assistant_key_present: bool,
) -> Result<String> {
    Ok(
        match file_base_url
            .or_else(|| engine_env("ENGINE_ASSISTANT_BASE_URL").ok())
            .filter(|s| !s.trim().is_empty())
        {
            Some(url) => url,
            // The endpoint an API key is sent to is an exposure decision, so
            // it is never guessed: a key with no stated destination is a
            // configuration error, not a silent default provider.
            None if assistant_key_present => {
                return Err(ApiError::Config(
                    "assistant_api_key is set but assistant_base_url is not; \
                     name the OpenAI-compatible endpoint the key belongs to \
                     (assistant_base_url / ENGINE_ASSISTANT_BASE_URL)"
                        .into(),
                ));
            }
            // Without a key the assistant is disabled and this value is
            // never dialled; a non-routable placeholder keeps the field
            // total without inventing a provider.
            None => "https://assistant.invalid/v1".to_string(),
        },
    )
}

fn resolve_assistant_starts_per_hour(file_value: Option<u32>) -> Result<u32> {
    let value = parse_u32_env("ENGINE_ASSISTANT_STARTS_PER_HOUR")?
        .or(file_value)
        .unwrap_or(3);
    if value == 0 {
        return Err(ApiError::Config(
            "assistant_starts_per_hour / ENGINE_ASSISTANT_STARTS_PER_HOUR \
                     must be a positive integer"
                .into(),
        ));
    }
    Ok(value)
}

fn file_or_env_nonblank(file: Option<String>, env: &str, default: &str) -> String {
    file.or_else(|| engine_env(env).ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// A boolean read from the environment, else the config file's value.
fn bool_env_over_file(name: &str, file: Option<bool>) -> Result<Option<bool>> {
    let from_env = match engine_env(name) {
        Ok(value) => Some(parse_bool_env(name, &value)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => {
            return Err(ApiError::Config(format!("reading {name}: {error}")));
        }
    };
    Ok(from_env.or(file))
}

pub fn load(
    file: Option<&Path>,
    cli_bind: Option<String>,
    cli_token: Option<String>,
) -> Result<Config> {
    let from_file = read_file_config(file)?;

    // `ENGINE_BIND`/`ENGINE_TOKEN` are the env names; the CLI flag
    // still wins. Precedence: CLI flag > env > config file.
    let bind = resolve_bind(cli_bind, from_file.bind)?;

    // Optional: a front door with a core behind it authenticates every
    // bearer against the core, and needs no static token at all. One that
    // is set is the break-glass credential, and is held to the same floor a
    // core token is.
    let token = resolve_token(cli_token, from_file.token)?;
    let token_mutating_request_limit_per_minute =
        parse_u32_env("ENGINE_MUTATING_REQUEST_LIMIT_PER_MINUTE")?
            .or(from_file.token_mutating_request_limit_per_minute)
            .unwrap_or(DEFAULT_MUTATING_REQUEST_LIMIT_PER_MINUTE);

    // Profiles from the file, then from the environment, then validated as one
    // list — a container that adds OpenRouter with a variable and a file that
    // already names it must not silently end up with two `openrouter`s, one of
    // which is never reachable.
    let AssistantChat {
        profiles: assistant_profiles,
        default_profile: assistant_default_profile,
        api_key: assistant_api_key,
        key_present: assistant_key_present,
    } = resolve_assistant_chat(
        from_file.assistant_profiles,
        from_file.assistant_default_profile,
        from_file.assistant_api_key.clone(),
    )?;

    // Server-side speech. Read independently of the chat keys above:
    // the base URLs and key here point at an OpenAI-compatible *audio* provider,
    // which need not be — and under the POC's OpenRouter chat profile, is not —
    // the same place chat runs. The base URLs are an ordered fallback list
    // (voicemode's `VOICEMODE_*_BASE_URLS` semantics: local first, cloud next);
    // a half is enabled when its list is non-empty. A key against an empty list
    // is refused, matching the chat key's destination rule.
    let (assistant_stt_base_urls, assistant_stt_api_key) = resolve_speech_half(
        "STT",
        "stt",
        from_file.assistant_stt_base_urls,
        from_file.assistant_stt_api_key,
        "ENGINE_ASSISTANT_STT_BASE_URLS",
        DEFAULT_STT_BASE_URLS,
        "ENGINE_ASSISTANT_STT_API_KEY",
    )?;
    let (assistant_tts_base_urls, assistant_tts_api_key) = resolve_speech_half(
        "TTS",
        "tts",
        from_file.assistant_tts_base_urls,
        from_file.assistant_tts_api_key,
        "ENGINE_ASSISTANT_TTS_BASE_URLS",
        DEFAULT_TTS_BASE_URLS,
        "ENGINE_ASSISTANT_TTS_API_KEY",
    )?;

    let workspace_root = resolve_workspace_root(from_file.workspace_root);

    let codex_session_id =
        bool_env_over_file("VOGT_CODEX_SESSION_ID", from_file.codex_session_id)?.unwrap_or(true);

    let codex_approval_policy = crate::agent_cli::parse_codex_approval_policy(
        engine_env("ENGINE_CODEX_APPROVAL_POLICY")
            .ok()
            .as_deref()
            .or(from_file.codex_approval_policy.as_deref()),
    )?;

    let codex_transcript_root = resolve_codex_transcript_root(
        from_file.session_transcript_roots,
        from_file.codex_transcript_root,
    )?;

    let auto_agent_auth =
        bool_env_over_file("ENGINE_AUTO_AGENT_AUTH", from_file.auto_agent_auth)?.unwrap_or(false);

    let pod_backends_enabled = bool_env_over_file(
        "ENGINE_POD_BACKENDS_ENABLED",
        from_file.pod_backends_enabled,
    )?
    .unwrap_or(false);

    let session_default_backend = default_templates_backend(pod_backends_enabled)?;
    let host_placement = resolve_host_placement()?;

    let gui_stream_verified =
        bool_env_over_file("GUI_STREAM_VERIFIED", from_file.gui_stream_verified)?.unwrap_or(false);

    let ws_query_token_allowed =
        bool_env_over_file("ENGINE_WS_QUERY_TOKEN", from_file.ws_query_token_allowed)?
            .unwrap_or(false);

    let push_allow_insecure_endpoints = bool_env_over_file(
        "ENGINE_PUSH_ALLOW_INSECURE",
        from_file.push_allow_insecure_endpoints,
    )?
    .unwrap_or(false);

    let agent_auth_helper = engine_env("ENGINE_AGENT_AUTH_HELPER")
        .ok()
        .or(from_file.agent_auth_helper)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/usr/local/bin/vogt-agent-auth"));

    // Environment only, like the helper reads it: the manifest is a property
    // of the stack, and the engine parses the same text so the two cannot
    // disagree about what was declared.
    let agent_auth_secrets = match engine_env("ENGINE_AGENT_AUTH_SECRETS") {
        Ok(text) => crate::secret_broker::parse_manifest(&text).map_err(ApiError::Config)?,
        Err(std::env::VarError::NotPresent) => Vec::new(),
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_AGENT_AUTH_SECRETS: {e}"
            )));
        }
    };
    // Not parsed here: the file is live, read at each launch, so a bad edit
    // never stops the engine from booting.
    let llm_providers_file = engine_env("ENGINE_LLM_PROVIDERS_FILE")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from);
    let llm_model_allowlist = engine_env("ENGINE_LLM_MODEL_ALLOWLIST")
        .map(|text| {
            text.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|model| !model.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let agent_auth_secrets_file = engine_env("ENGINE_AGENT_AUTH_SECRETS_FILE")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from);

    // A file wins over a bare value everywhere it appears: a deployment that
    // brokered the token into a file has gone to the trouble deliberately,
    // and reading an inline copy it also set would silently undo that.
    //
    // The config file can name the file too, and not only the value. It was
    // value-only at first, while a *per-token* pairing could already be a
    // path — so the recommended form was expressible for every token except
    // the deployment-wide one, which is the sort of asymmetry that is
    // discovered by an operator writing the obvious key and getting a
    // refusal that names something else.
    let vogt_core_token = resolve_vogt_core_token(
        from_file.vogt_core_token_file.as_deref(),
        from_file.vogt_core_token,
    )?;

    // Nothing could authenticate on a door with neither a core to ask nor
    // a static token to compare: refuse to boot rather than refuse every
    // request.
    let vogt_core_url_configured = vogt_core_url_configured(from_file.vogt_core_url.as_deref());
    if token.is_none() && !vogt_core_url_configured {
        return Err(ApiError::Config(
            "no way to authenticate anybody: set VOGT_CORE_URL (credentials are checked \
             by vogt-core) or ENGINE_TOKEN (a static break-glass token)"
                .into(),
        ));
    }

    let worktree_clean = parse_worktree_clean(
        engine_env("ENGINE_WORKTREE_CLEAN_ON_HIBERNATE")
            .ok()
            .as_deref(),
    )?;
    let mut config = Config {
        bind,
        token: token.map(Into::into),
        token_mutating_request_limit_per_minute,
        scrollback_bytes: parse_usize_env("ENGINE_SCROLLBACK_BYTES")?
            .or(from_file.scrollback_bytes)
            .unwrap_or(DEFAULT_SCROLLBACK_BYTES),
        default_shell: from_file
            .default_shell
            .or_else(|| std::env::var("SHELL").ok())
            .unwrap_or_else(|| "/bin/bash".to_string()),
        default_cwd: from_file
            .default_cwd
            .map(std::path::PathBuf::from)
            .or_else(dirs_home)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp")),
        activity_idle_after_ms: from_file.activity_idle_after_ms.unwrap_or(1_500),
        idle_stall_after_ms: parse_u64_env("ENGINE_IDLE_STALL_AFTER_MS")?
            .or(from_file.idle_stall_after_ms)
            .unwrap_or(10 * 60 * 1_000),
        workspace_root,
        gui_stream_url: from_file
            .gui_stream_url
            .or_else(|| std::env::var("GUI_STREAM_URL").ok())
            .filter(|s| !s.is_empty()),
        gui_stream_verified,
        ws_query_token_allowed,
        ws_ping_interval: std::time::Duration::from_millis(
            parse_u64_env("ENGINE_WS_PING_INTERVAL_MS")?
                .or(from_file.ws_ping_interval_ms)
                .filter(|ms| *ms > 0)
                .unwrap_or(20_000),
        ),
        push_allow_insecure_endpoints,
        state_dir: from_file
            .state_dir
            .map(std::path::PathBuf::from)
            .or_else(|| dirs_home().map(|h| h.join(".local/share/vogt-engine")))
            .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/vogt-engine")),
        fcm_service_account_json: fcm_service_account(
            from_file.fcm_service_account_file.as_deref(),
            from_file.fcm_service_account_json,
        )?,
        vapid_subject: file_or_env_nonblank(
            from_file.vapid_subject,
            "ENGINE_VAPID_SUBJECT",
            "mailto:admin@example.invalid",
        ),
        allowed_origins: parse_allowed_origins(
            from_file.allowed_origins,
            engine_env("ENGINE_ALLOWED_ORIGINS").ok(),
        ),
        auto_agent_auth,
        agent_auth_helper,
        codex_session_id,
        codex_approval_policy,
        codex_transcript_root,
        agent_auth_secrets,
        agent_auth_secrets_file,
        llm_providers_file,
        llm_model_allowlist,
        agent_grant_projects: engine_env("ENGINE_AGENT_GRANT_PROJECTS")
            .map(|text| {
                text.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        agent_grant_write_projects: engine_env("ENGINE_AGENT_GRANT_WRITE_PROJECTS").ok().map(
            |text| {
                text.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect()
            },
        ),
        session_templates: match from_file.session_templates {
            Some(templates) => templates,
            None => SessionTemplate::default_templates_on(&session_default_backend),
        },
        session_default_backend,
        pod_backends_enabled,
        host_placement,
        assistant_api_key: assistant_api_key.map(Into::into),
        assistant_base_url: resolve_assistant_base_url(
            from_file.assistant_base_url,
            assistant_key_present,
        )?,
        assistant_model: file_or_env_nonblank(
            from_file.assistant_model,
            "ENGINE_ASSISTANT_MODEL",
            "gpt-5.4-mini",
        ),
        assistant_max_tool_calls: parse_u32_env("ENGINE_ASSISTANT_MAX_TOOL_CALLS")?
            .or(from_file.assistant_max_tool_calls)
            .unwrap_or(8),
        assistant_starts_per_hour: resolve_assistant_starts_per_hour(
            from_file.assistant_starts_per_hour,
        )?,
        assistant_reasoning_effort: from_file
            .assistant_reasoning_effort
            .or_else(|| engine_env("ENGINE_ASSISTANT_REASONING_EFFORT").ok())
            .filter(|s| !s.trim().is_empty()),
        assistant_allow_claude_proxy: from_file
            .assistant_allow_claude_proxy
            .or_else(|| {
                engine_env("ENGINE_ASSISTANT_ALLOW_CLAUDE_PROXY")
                    .ok()
                    .map(|value| matches!(value.trim(), "1" | "true" | "yes"))
            })
            .unwrap_or(false),
        assistant_profiles,
        assistant_default_profile,
        assistant_log_retention_days: parse_u32_env("ENGINE_ASSISTANT_LOG_RETENTION_DAYS")?
            .or(from_file.assistant_log_retention_days)
            .unwrap_or(30),
        history_retention_days: parse_u32_env("ENGINE_HISTORY_RETENTION_DAYS")?
            .or(from_file.history_retention_days)
            .unwrap_or(30),
        history_live_scan_bytes: parse_u64_env("ENGINE_HISTORY_LIVE_SCAN_BYTES")?
            .or(from_file.history_live_scan_bytes)
            .unwrap_or(256 * 1024),
        assistant_stt_base_urls,
        assistant_stt_api_key: assistant_stt_api_key.map(Into::into),
        assistant_stt_model: file_or_env_nonblank(
            from_file.assistant_stt_model,
            "ENGINE_ASSISTANT_STT_MODEL",
            "whisper-1",
        ),
        assistant_stt_language: from_file
            .assistant_stt_language
            .or_else(|| engine_env("ENGINE_ASSISTANT_STT_LANGUAGE").ok())
            .unwrap_or_else(|| "en".to_string())
            .trim()
            .to_string(),
        assistant_tts_base_urls,
        assistant_tts_api_key: assistant_tts_api_key.map(Into::into),
        assistant_tts_model: file_or_env_nonblank(
            from_file.assistant_tts_model,
            "ENGINE_ASSISTANT_TTS_MODEL",
            "tts-1-hd",
        ),
        assistant_tts_voice: file_or_env_nonblank(
            from_file.assistant_tts_voice,
            "ENGINE_ASSISTANT_TTS_VOICE",
            "nova",
        ),
        assistant_tts_format: file_or_env_nonblank(
            from_file.assistant_tts_format,
            "ENGINE_ASSISTANT_TTS_FORMAT",
            "mp3",
        ),
        assistant_speech_attempt_timeout_ms: parse_u64_env("ENGINE_ASSISTANT_SPEECH_TIMEOUT_MS")?
            .or(from_file.assistant_speech_attempt_timeout_ms)
            .unwrap_or(30_000),
        // `ENGINE_PUBLIC_URL` is this process's own address, and is not
        // `VOGT_PUBLIC_URL`: that one is the *core's* view of where it is
        // published, which in the merged shape is an internal detail no
        // client sees. Two names because they are two facts — reusing one
        // would force an operator to keep the inner and outer addresses in
        // sync forever, and getting it wrong is silent.
        public_url: from_file
            .public_url
            .or_else(|| engine_env("ENGINE_PUBLIC_URL").ok())
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty()),
        pod: Default::default(),
        pod_salvage: PodSalvageSettings::from_env(),
        graft: crate::graft_provider::GraftSettings::from_env(),
        workspace_size_ttl: crate::workspaces::WorkspaceSizes::ttl_from_env(),
        escalation_ladder: crate::escalation_ladder::LadderConfig::from_env(),
        agent_auth_public_url: validate_https_origin(
            "ENGINE_AGENT_AUTH_PUBLIC_URL",
            from_file
                .agent_auth_public_url
                .or_else(|| engine_env("ENGINE_AGENT_AUTH_PUBLIC_URL").ok())
                .map(|value| value.trim().trim_end_matches('/').to_string()),
        )?,
        cadastre_mcp_url: validate_https_origin(
            "ENGINE_CADASTRE_MCP_URL",
            from_file
                .cadastre_mcp_url
                .or_else(|| engine_env("ENGINE_AGENT_AUTH_CADASTRE_MCP_URL").ok())
                .or_else(|| engine_env("ENGINE_CADASTRE_MCP_URL").ok())
                .or_else(|| engine_env("VOGT_CADASTRE_MCP_URL").ok())
                .map(|value| value.trim().trim_end_matches('/').to_string()),
        )?,
        // VOGT_PROD_MCP_URL is the name host sessions read (with its /mcp);
        // the engine takes the same value so a deployment sets it once.
        vogt_prod_mcp_url: validate_https_origin(
            "ENGINE_VOGT_PROD_MCP_URL",
            from_file
                .vogt_prod_mcp_url
                .or_else(|| engine_env("ENGINE_VOGT_PROD_MCP_URL").ok())
                .or_else(|| engine_env("VOGT_PROD_MCP_URL").ok())
                .map(|value| {
                    let value = value.trim().trim_end_matches('/');
                    value.strip_suffix("/mcp").unwrap_or(value).to_string()
                }),
        )?,
        lane: from_file
            .lane
            .or_else(|| engine_env("ENGINE_LANE").ok())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty()),
        allow_dev_prod_bridge: bool_env_over_file(
            "ENGINE_ALLOW_DEV_PROD_BRIDGE",
            from_file.allow_dev_prod_bridge,
        )?
        .unwrap_or(false),
        crw_mcp_url: validate_mcp_url(
            "ENGINE_CRW_MCP_URL",
            from_file
                .crw_mcp_url
                .or_else(|| engine_env("ENGINE_CRW_MCP_URL").ok()),
        )?,
        // Unprefixed on purpose: these are vogt's own variable names, and the
        // same values configure its CLI inside the container. One name for one
        // thing.
        vogt_core_url: from_file
            .vogt_core_url
            .or_else(|| std::env::var("VOGT_CORE_URL").ok())
            .filter(|s| !s.trim().is_empty()),
        vogt_core_token: vogt_core_token
            .filter(|s| !s.trim().is_empty())
            .map(Into::into),
        agent_clis: crate::agent_clis::AgentCliPaths::from_env(),
        hibernation: hibernation_policy_from_env()?,
        session_list_retain_after: session_list_retain_from_env()?,
        stopped_sessions: stopped_retention_from_env()?,
        assistant_call: call_policy_from_env()?,
        autopilot: autopilot_policy_from_env()?,
        oversight_wake: oversight_wake_policy_from_env()?,
        oversight_rotate: oversight_rotate_policy_from_env()?,
        first_turn: crate::first_turn::Policy::default(),
        budget: budget_policy_from_env()?,
        chat: chat_policy_from_env()?,
        agent_onboarding: crate::claude_config::Onboarding::from_env(),
        session_rss_warn_bytes: match engine_env("ENGINE_SESSION_RSS_WARN") {
            Ok(v) if !v.trim().is_empty() => {
                Some(crate::hibernate_policy::parse_size(&v).ok_or_else(|| {
                    ApiError::Config(format!(
                        "ENGINE_SESSION_RSS_WARN={v:?} is not a size like 8GiB or 512M"
                    ))
                })?)
            }
            _ => None,
        },
        worktree_clean_on_hibernate: worktree_clean.hibernate,
        worktree_clean_on_stop: worktree_clean.stop,
        worktree_remove_on_stop: match engine_env("ENGINE_WORKTREE_REMOVE_ON_STOP").ok() {
            Some(v) if !v.trim().is_empty() => {
                parse_bool_env("ENGINE_WORKTREE_REMOVE_ON_STOP", &v)?
            }
            _ => false,
        },
        scratch_prune_bytes: parse_gib(
            "ENGINE_SCRATCH_PRUNE_GB",
            engine_env("ENGINE_SCRATCH_PRUNE_GB").ok().as_deref(),
            2,
        )?,
        min_free_percent: parse_min_free_percent(
            engine_env("ENGINE_MIN_FREE_PERCENT").ok().as_deref(),
        )?,
        shared_cargo_target_dir: parse_shared_cargo_target_dir(
            engine_env("ENGINE_SHARED_CARGO_TARGET_DIR").ok().as_deref(),
        ),
        shared_cargo_target_max_bytes: parse_gib(
            "ENGINE_SHARED_CARGO_TARGET_MAX_GB",
            engine_env("ENGINE_SHARED_CARGO_TARGET_MAX_GB")
                .ok()
                .as_deref(),
            40,
        )?,
        disk_warn_percent: parse_disk_warn_percent(
            engine_env("ENGINE_DISK_WARN_PERCENT").ok().as_deref(),
        )?,
        metrics_bind: match engine_env("ENGINE_METRICS_ADDR") {
            Ok(v) if !v.trim().is_empty() => Some(v.trim().parse().map_err(|_| {
                ApiError::Config(format!(
                    "ENGINE_METRICS_ADDR={v:?} is not an address like 0.0.0.0:9464"
                ))
            })?),
            _ => None,
        },
        economics_tick: match parse_u64_env("ENGINE_ECONOMICS_TICK_SECS")? {
            Some(0) => std::time::Duration::ZERO,
            Some(secs) => std::time::Duration::from_secs(secs),
            None => std::time::Duration::from_secs(15),
        },
        compaction_loop_threshold: match parse_u64_env("ENGINE_COMPACTION_LOOP_THRESHOLD")? {
            Some(n) => u32::try_from(n).map_err(|_| {
                ApiError::Config(format!("ENGINE_COMPACTION_LOOP_THRESHOLD={n} is too large"))
            })?,
            None => crate::economics::COMPACTION_LOOP_STREAK as u32,
        },
        economics_home: None,
        vogt_import_root: std::env::var("VOGT_IMPORT_ROOT")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from),
        vogt_engine_state_dir: std::env::var("VOGT_ENGINE_STATE_DIR")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from),
    };
    // Parsed once, here: a bad `ENGINE_POD_*` value fails engine start, not the
    // first pod spawn.
    config.pod = crate::pod_backend::PodConfig::from_env(config.agent_auth_public_url.clone())
        .map_err(|e| ApiError::Config(format!("pod settings: {e}")))?;
    // Every file API is confined to `workspace_root`; a root of `/` or `$HOME`
    // would quietly put the engine's state and every credential in the home
    // directory behind it. Fail the start instead.
    crate::workspace_path::validate_root(
        &config.workspace_root,
        dirs_home().as_deref(),
        &config.state_dir,
    )?;
    if config.fences_vogt_prod() && config.vogt_prod_mcp_url.take().is_some() {
        tracing::warn!(
            "ENGINE_LANE=dev: the vogt-prod MCP URL is ignored; a dev lane never reaches production"
        );
    }
    if config.is_dev_lane() && config.allow_dev_prod_bridge {
        tracing::warn!(
            "ENGINE_LANE=dev with ENGINE_ALLOW_DEV_PROD_BRIDGE=1: the WI-4489 fence is overridden; \
             full-set and oversight sessions on this dev lane may reach vogt-prod"
        );
    }
    Ok(config)
}

impl Config {
    /// Whether this engine serves the dev lane (WI-4489).
    pub fn is_dev_lane(&self) -> bool {
        self.lane.as_deref() == Some("dev")
    }

    /// Whether this engine keeps every session away from vogt-prod: a dev
    /// lane (WI-4489), unless `ENGINE_ALLOW_DEV_PROD_BRIDGE` opts it back in
    /// (WI-4601).
    pub fn fences_vogt_prod(&self) -> bool {
        self.is_dev_lane() && !self.allow_dev_prod_bridge
    }
}

/// The engine config-file path from the environment (`ENGINE_CONFIG`).
///
/// Resolved here beside `load` rather than as a clap `env` binding so all three
/// CLI-owned settings — the config path, the bind address and the token — share
/// the one `engine_env` lookup. A `--config` flag on the command line still
/// wins over this in `main`.
pub fn config_path_from_env() -> Option<std::path::PathBuf> {
    engine_env("ENGINE_CONFIG")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

/// Read a token from the file `name` points at, if it points anywhere.
///
/// The file form is the one the container uses: `vogt-agent-auth`
/// brokers secrets-manager secrets into files under a private temporary directory
/// and exports their paths, which keeps the value out of the process
/// environment — where `/proc/<pid>/environ` and every `docker inspect`
/// would otherwise show it.
/// The FCM service-account document, from the safest source that has it.
///
/// Order: the file the config names, the file the environment names, the
/// inline config value, the inline environment value. The inline environment
/// value is the dangerous one: it is a private key in a place every
/// child process inherits and every same-user process can read, so it is
/// removed from this process's environment as soon as it has been read —
/// the sessions this engine spawns do not get it — and its use is warned
/// about at every boot until the deployment moves to the file.
fn fcm_service_account(
    file_from_config: Option<&str>,
    inline_from_config: Option<String>,
) -> Result<Option<String>> {
    if let Some(path) = file_from_config.map(str::trim).filter(|p| !p.is_empty()) {
        return read_secret_document("fcm_service_account_file", path).map(Some);
    }
    if let Some(path) = engine_env("ENGINE_FCM_SERVICE_ACCOUNT_FILE")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        return read_secret_document("ENGINE_FCM_SERVICE_ACCOUNT_FILE", &path).map(Some);
    }
    if let Some(inline) = inline_from_config.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(inline));
    }
    let inline = engine_env("ENGINE_FCM_SERVICE_ACCOUNT_JSON")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if inline.is_some() {
        // SAFETY: called once, from `load`, before any thread this
        // process starts could be reading the environment.
        unsafe { std::env::remove_var("ENGINE_FCM_SERVICE_ACCOUNT_JSON") };
        tracing::warn!(
            "ENGINE_FCM_SERVICE_ACCOUNT_JSON carries a private key in the process \
             environment; it has been removed from this process's environment so \
             sessions do not inherit it, but prefer ENGINE_FCM_SERVICE_ACCOUNT_FILE \
             (a path to the document) and rotate the key"
        );
    }
    Ok(inline)
}

/// A secret-bearing document read from a path, which must exist and hold
/// something: an empty file is a deployment mid-rotation, not a request to
/// run without the feature, and failing the boot is the safe read.
fn read_secret_document(setting: &str, path: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ApiError::Config(format!("reading {setting} ({path}): {e}")))?;
    let value = raw.trim().to_string();
    if value.is_empty() {
        return Err(ApiError::Config(format!("{setting} ({path}) is empty")));
    }
    Ok(value)
}

/// Read a token from a path the config file gave, if it gave one.
fn read_token_path(path: Option<&str>) -> Result<Option<String>> {
    let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ApiError::Config(format!("reading vogt_core_token_file ({path}): {e}")))?;
    let value = raw.trim().to_string();
    if value.is_empty() {
        // An empty brokered file is a deployment mid-rotation, not a request
        // to fall back to a shared actor; failing the boot is the safe read.
        return Err(ApiError::Config(format!(
            "vogt_core_token_file ({path}) is empty"
        )));
    }
    warn_if_readable_by_others("vogt_core_token_file", path);
    Ok(Some(value))
}

/// Say so, loudly and in the audit log, when a token file's mode lets a
/// group or anyone else read it. The stack secret is what lets vogt-core hand
/// a session a person-approved grant (WI-973); sessions run as this process's
/// uid today, so the file's mode is the only thing between a session and
/// that credential besides the uid boundary the deployment does not yet have.
/// A warning, not a refusal: an existing deployment must keep booting, and
/// the mode is the deployment's to fix.
#[cfg(unix)]
fn warn_if_readable_by_others(setting: &str, path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        tracing::warn!(
            target: "vogt::audit",
            event = "config.token_file_mode",
            setting,
            path,
            mode = format!("{mode:o}"),
            "token file is readable by its group or by others; make it 0600 — \
             any process at this uid (every session, today) can read it as it is"
        );
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_setting: &str, _path: &str) {}

fn read_token_file(name: &str) -> Result<Option<String>> {
    let Ok(path) = engine_env(name) else {
        return Ok(None);
    };
    if path.trim().is_empty() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path.trim())
        .map_err(|e| ApiError::Config(format!("reading {name} ({path}): {e}")))?;
    warn_if_readable_by_others(name, path.trim());
    Ok(Some(raw.trim().to_string()).filter(|s| !s.is_empty()))
}

/// Read an engine setting from the environment.
///
/// The prefix is `ENGINE_`. Several of these are extension points a
/// customiser has to type — `PUBLIC_URL`, `ASSISTANT_BASE_URL`,
/// `ALLOWED_ORIGINS`, `BIND` — so the name is kept short and predictable.
///
/// The prefix is not `VOGT_`: that belongs to the core, whose settings this
/// process shares an environment with in the merged image, and `VOGT_ENGINE_`
/// is worse still because `VOGT_ENGINE_URL`, `_STATE_DIR` and `_TOKEN_FILE`
/// are already the *core's* settings describing how it reaches this process.
/// Mixing the two in one namespace would be a worse public surface, not a
/// better one.
///
/// One choke point rather than scattered `std::env::var` calls, so every
/// engine setting is read the same way.
fn engine_env(name: &str) -> std::result::Result<String, std::env::VarError> {
    std::env::var(name)
}

/// An http or https URL with a host and no credentials, query or fragment.
/// crw takes no bearer, so plain http to an in-cluster service is allowed.
fn validate_mcp_url(name: &str, value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let ok = url::Url::parse(&value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if !ok {
        return Err(ApiError::Config(format!(
            "{name} must be an http or https URL with no credentials, query or fragment"
        )));
    }
    Ok(Some(value))
}

fn validate_https_origin(name: &str, value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let authority = value.strip_prefix("https://");
    let valid_authority = authority.is_some_and(valid_origin_authority);
    if !valid_authority {
        return Err(ApiError::Config(format!(
            "{name} must be an https origin with no path, query, fragment, or credentials"
        )));
    }
    Ok(Some(value))
}

fn valid_origin_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return false;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let suffix = &rest[end + 1..];
        let port = if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        };
        (&rest[..end], port)
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .map_or((authority, None), |(host, port)| {
                if port.chars().all(|c| c.is_ascii_digit()) {
                    (host, Some(port))
                } else {
                    (authority, None)
                }
            });
        (host, port)
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || host.contains(['/', '?', '#', '@'])
    {
        return false;
    }
    let host_valid = if host.parse::<std::net::IpAddr>().is_ok() {
        true
    } else {
        host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    };
    host_valid
        && port.is_none_or(|port| !port.is_empty() && port.parse::<u16>().is_ok() && port != "0")
}

/// When worktree build output is cleaned (`ENGINE_WORKTREE_CLEAN_ON_HIBERNATE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorktreeClean {
    stop: bool,
    hibernate: bool,
}

/// `ENGINE_WORKTREE_CLEAN_ON_HIBERNATE`. Unset or blank cleans on stop and
/// remove only (WI-1750): a stopped worker's build output otherwise piles up
/// on the host, while a hibernated one is woken to carry on and would pay a
/// full rebuild. True adds hibernation; false turns cleanup off. Cleanup still
/// fails closed, so it only removes regenerable output from a linked worktree
/// no live session is using.
fn parse_worktree_clean(raw: Option<&str>) -> Result<WorktreeClean> {
    match raw {
        Some(v) if !v.trim().is_empty() => {
            let on = parse_bool_env("ENGINE_WORKTREE_CLEAN_ON_HIBERNATE", v)?;
            Ok(WorktreeClean {
                stop: on,
                hibernate: on,
            })
        }
        _ => Ok(WorktreeClean {
            stop: true,
            hibernate: false,
        }),
    }
}

/// A positive whole number of GiB in `name`, `default` GiB when unset; bytes.
fn parse_gib(name: &str, raw: Option<&str>, default: u64) -> Result<u64> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(default << 30),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .filter(|&gb| gb > 0)
            .and_then(|gb| gb.checked_mul(1 << 30))
            .ok_or_else(|| {
                ApiError::Config(format!(
                    "{name} must be a positive whole number of GiB, got {v:?}"
                ))
            }),
    }
}

/// `ENGINE_SHARED_CARGO_TARGET_DIR`: a directory, `off`/`0`/`false` for none,
/// `cargo-target` under the first scratch root when unset.
fn parse_shared_cargo_target_dir(raw: Option<&str>) -> Option<std::path::PathBuf> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v)
            if matches!(
                v.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            ) =>
        {
            None
        }
        Some(v) => Some(std::path::PathBuf::from(v)),
        None => crate::session_scratch::roots()
            .into_iter()
            .next()
            .map(|r| r.join("cargo-target")),
    }
}

/// `ENGINE_MIN_FREE_PERCENT`: a whole percent from 0 (off) to 99, 10 when unset.
fn parse_min_free_percent(raw: Option<&str>) -> Result<u8> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(10),
        Some(v) => v.parse::<u8>().ok().filter(|&p| p < 100).ok_or_else(|| {
            ApiError::Config(format!(
                "ENGINE_MIN_FREE_PERCENT must be a whole percent from 0 to 99, got {v:?}"
            ))
        }),
    }
}

/// `ENGINE_DISK_WARN_PERCENT`: a whole percent from 1 to 100, 85 when unset.
fn parse_disk_warn_percent(raw: Option<&str>) -> Result<u8> {
    match raw {
        Some(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|p| (1..=100).contains(p))
            .ok_or_else(|| {
                ApiError::Config(format!(
                    "ENGINE_DISK_WARN_PERCENT={v:?} is not a whole percent from 1 to 100"
                ))
            }),
        _ => Ok(85),
    }
}

fn parse_bool_env(name: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ApiError::Config(format!(
            "{name} must be one of 1/0, true/false, yes/no, or on/off"
        ))),
    }
}

fn parse_usize_env(name: &str) -> Result<Option<usize>> {
    match engine_env(name) {
        Ok(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<usize>()
                .map_err(|e| ApiError::Config(format!("{name} must be an integer: {e}")))?;
            Ok(Some(parsed))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {name}: {e}"))),
    }
}

fn parse_u32_env(name: &str) -> Result<Option<u32>> {
    match engine_env(name) {
        Ok(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<u32>()
                .map_err(|e| ApiError::Config(format!("{name} must be an integer: {e}")))?;
            Ok(Some(parsed))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {name}: {e}"))),
    }
}

/// The live call's settings: `ENGINE_ASSISTANT_CALL_ENABLED` (default on),
/// `ENGINE_ASSISTANT_CALL_END_OF_TURN_MS`, `_BARGE_IN_MS`,
/// `_STT_MODE` (`chunked`, the default: transcribed while spoken; or `whole`),
/// `_PARTIAL_INTERVAL_MS` (whole mode's captions; `0`, the default, is off), `_VAD` (`earshot`,
/// the default, or `energy`) and `ENGINE_ASSISTANT_CALL_FILLER` (empty turns
/// the filler off). A value that
/// does not parse, or a timing outside its sane range, is a startup error.
fn call_policy_from_env() -> Result<crate::call::CallPolicy> {
    let mut policy = crate::call::CallPolicy::default();
    match engine_env("ENGINE_ASSISTANT_CALL_ENABLED") {
        Ok(v) if !v.trim().is_empty() => {
            policy.enabled = parse_bool_env("ENGINE_ASSISTANT_CALL_ENABLED", &v)?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_ASSISTANT_CALL_ENABLED: {e}"
            )))
        }
    }
    let bounded = |name: &str, value: Option<u32>, min: u32, max: u32, default: u32| match value {
        None => Ok(default),
        Some(v) if (min..=max).contains(&v) => Ok(v),
        Some(v) => Err(ApiError::Config(format!(
            "{name}={v} is outside {min}..={max}"
        ))),
    };
    policy.end_of_turn_ms = bounded(
        "ENGINE_ASSISTANT_CALL_END_OF_TURN_MS",
        parse_u32_env("ENGINE_ASSISTANT_CALL_END_OF_TURN_MS")?,
        300,
        5_000,
        policy.end_of_turn_ms,
    )?;
    policy.barge_in_ms = bounded(
        "ENGINE_ASSISTANT_CALL_BARGE_IN_MS",
        parse_u32_env("ENGINE_ASSISTANT_CALL_BARGE_IN_MS")?,
        100,
        3_000,
        policy.barge_in_ms,
    )?;
    policy.partial_interval_ms = bounded(
        "ENGINE_ASSISTANT_CALL_PARTIAL_INTERVAL_MS",
        parse_u32_env("ENGINE_ASSISTANT_CALL_PARTIAL_INTERVAL_MS")?,
        0,
        60_000,
        policy.partial_interval_ms,
    )?;
    match engine_env("ENGINE_ASSISTANT_CALL_STT_MODE") {
        Ok(v) if !v.trim().is_empty() => {
            policy.stt_mode = match v.trim().to_ascii_lowercase().as_str() {
                "chunked" => voicepipe::SttMode::Chunked,
                "whole" => voicepipe::SttMode::Whole,
                other => {
                    return Err(ApiError::Config(format!(
                        "ENGINE_ASSISTANT_CALL_STT_MODE={other:?} must be chunked or whole"
                    )))
                }
            };
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_ASSISTANT_CALL_STT_MODE: {e}"
            )))
        }
    }
    match engine_env("ENGINE_ASSISTANT_CALL_VAD") {
        Ok(v) if !v.trim().is_empty() => {
            policy.vad = match v.trim().to_ascii_lowercase().as_str() {
                "earshot" => crate::call::CallVad::Earshot,
                "energy" => crate::call::CallVad::Energy,
                other => {
                    return Err(ApiError::Config(format!(
                        "ENGINE_ASSISTANT_CALL_VAD={other:?} must be earshot or energy"
                    )))
                }
            };
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_ASSISTANT_CALL_VAD: {e}"
            )))
        }
    }
    if let Ok(filler) = engine_env("ENGINE_ASSISTANT_CALL_FILLER") {
        policy.filler = filler.trim().to_string();
    }
    Ok(policy)
}

/// `ENGINE_HIBERNATE_IDLE_AFTER` (`2h`, `30m`, seconds) and
/// `ENGINE_HIBERNATE_MEMAVAILABLE_BELOW` (`2GiB`, `512M`, bytes). Unset or
/// empty is off; a value that does not parse is a startup error, not a policy
/// quietly left off.
///
/// `ENGINE_HIBERNATE_LIVE_CAP` is a positive integer, and unset means the
/// assistant does not count live sessions before starting one. It is parsed
/// here because it belongs with the hibernation knobs, but it does not turn
/// the watcher on: the watcher only acts on idle and memory.
fn hibernation_policy_from_env() -> Result<crate::hibernate_policy::Policy> {
    use crate::hibernate_policy::{parse_duration, parse_size, Policy};
    let read = |name: &str| match engine_env(name) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(v)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {name}: {e}"))),
    };
    let idle_after = match read("ENGINE_HIBERNATE_IDLE_AFTER")? {
        None => None,
        Some(v) => Some(parse_duration(&v).ok_or_else(|| {
            ApiError::Config(format!(
                "ENGINE_HIBERNATE_IDLE_AFTER={v:?} is not a duration like 2h, 30m or 7200"
            ))
        })?),
    };
    let memavailable_below = match read("ENGINE_HIBERNATE_MEMAVAILABLE_BELOW")? {
        None => None,
        Some(v) => Some(parse_size(&v).ok_or_else(|| {
            ApiError::Config(format!(
                "ENGINE_HIBERNATE_MEMAVAILABLE_BELOW={v:?} is not a size like 2GiB or 512M"
            ))
        })?),
    };
    let live_cap = match read("ENGINE_HIBERNATE_LIVE_CAP")? {
        None => None,
        Some(v) => Some(
            v.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    ApiError::Config(format!(
                        "ENGINE_HIBERNATE_LIVE_CAP={v:?} is not a positive integer"
                    ))
                })?,
        ),
    };
    let done_after = match read("ENGINE_HIBERNATE_DONE_AFTER")? {
        None => None,
        Some(v) => Some(parse_duration(&v).ok_or_else(|| {
            ApiError::Config(format!(
                "ENGINE_HIBERNATE_DONE_AFTER={v:?} is not a duration like 10m, 1h or 600"
            ))
        })?),
    };
    Ok(Policy {
        idle_after,
        memavailable_below,
        live_cap,
        done_after,
    })
}

/// `ENGINE_SESSION_LIST_RETAIN_AFTER` (WI-1289). Unset is six hours. `off`
/// (or `0`) never hides a session from the default list. Anything else is a
/// duration (`6h`, `30m`, seconds) and a value that does not parse is a
/// startup error.
fn session_list_retain_from_env() -> Result<Option<std::time::Duration>> {
    use crate::hibernate_policy::parse_duration;
    match engine_env("ENGINE_SESSION_LIST_RETAIN_AFTER") {
        Ok(v) => {
            let v = v.trim();
            if v.eq_ignore_ascii_case("off") || v == "0" {
                Ok(None)
            } else {
                parse_duration(v).map(Some).ok_or_else(|| {
                    ApiError::Config(format!(
                        "ENGINE_SESSION_LIST_RETAIN_AFTER={v:?} is not a duration like 6h, 30m or 21600, or off"
                    ))
                })
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(Some(std::time::Duration::from_secs(6 * 3600))),
        Err(e) => Err(ApiError::Config(format!(
            "reading ENGINE_SESSION_LIST_RETAIN_AFTER: {e}"
        ))),
    }
}

/// What a stopped session keeps in memory, and for how long (WI-4290).
///
/// A stop keeps the session for its scrollback, but nothing used to bound
/// that: each stopped session held its whole output ring (up to
/// `ENGINE_SCROLLBACK_BYTES`) and its live vt100 grid until a person deleted
/// it, about 1.5 MiB per stopped session on vogt-dev. The reaper
/// (`SessionRegistry::reap_stopped`) sheds the grid and cuts the ring to a
/// tail once `shed_after` has passed, and forgets the session once
/// `evict_after` has. Its history row and full output stay in the history
/// store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoppedRetention {
    /// How long after exit the full buffers are kept, so an agent-task
    /// runner and the history archive read the whole ring first. Fixed.
    pub shed_after: std::time::Duration,
    /// `ENGINE_STOPPED_SCROLLBACK_BYTES` (default 256 KiB): the output tail
    /// a shed session keeps, and the bound on the screen it keeps.
    pub keep_bytes: usize,
    /// `ENGINE_STOPPED_SESSION_TTL` (`24h`, `90m`; `off` never forgets one):
    /// how long after exit a stopped session is forgotten. Oversight and
    /// pinned-awake sessions are kept.
    pub evict_after: Option<std::time::Duration>,
}

impl Default for StoppedRetention {
    fn default() -> Self {
        Self {
            shed_after: std::time::Duration::from_secs(60),
            keep_bytes: 256 * 1024,
            evict_after: Some(std::time::Duration::from_secs(24 * 3600)),
        }
    }
}

fn stopped_retention_from_env() -> Result<StoppedRetention> {
    let mut retention = StoppedRetention::default();
    if let Some(bytes) = parse_usize_env("ENGINE_STOPPED_SCROLLBACK_BYTES")? {
        retention.keep_bytes = bytes;
    }
    match engine_env("ENGINE_STOPPED_SESSION_TTL") {
        Ok(v) if v.trim().is_empty() => {}
        Ok(v) => {
            let v = v.trim();
            retention.evict_after = if v.eq_ignore_ascii_case("off") || v == "0" {
                None
            } else {
                Some(crate::hibernate_policy::parse_duration(v).ok_or_else(|| {
                    ApiError::Config(format!(
                        "ENGINE_STOPPED_SESSION_TTL={v:?} is not a duration like 24h, 90m or 86400, or off"
                    ))
                })?)
            };
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_STOPPED_SESSION_TTL: {e}"
            )))
        }
    }
    Ok(retention)
}

/// `ENGINE_AUTOPILOT_NUDGE_AFTER` (`60s`, `2m`; default one minute) and
/// `ENGINE_AUTOPILOT_MAX_NUDGES` (default 100; `0` never nudges). A value
/// that does not parse is a startup error.
fn autopilot_policy_from_env() -> Result<crate::autopilot::Policy> {
    let mut policy = crate::autopilot::Policy::default();
    match engine_env("ENGINE_AUTOPILOT_NUDGE_AFTER") {
        Ok(v) if !v.trim().is_empty() => {
            policy.nudge_after = crate::hibernate_policy::parse_duration(&v).ok_or_else(|| {
                ApiError::Config(format!(
                    "ENGINE_AUTOPILOT_NUDGE_AFTER={v:?} is not a duration like 60s or 2m"
                ))
            })?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_AUTOPILOT_NUDGE_AFTER: {e}"
            )))
        }
    }
    if let Some(max) = parse_u64_env("ENGINE_AUTOPILOT_MAX_NUDGES")? {
        policy.max_nudges = u32::try_from(max).map_err(|_| {
            ApiError::Config(format!("ENGINE_AUTOPILOT_MAX_NUDGES={max} is too large"))
        })?;
    }
    Ok(policy)
}

fn parse_duration_or_zero_env(var: &str) -> Result<Option<std::time::Duration>> {
    match engine_env(var) {
        Ok(v) if !v.trim().is_empty() => {
            let trimmed = v.trim();
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "0" | "0s" | "0m" | "0h" | "off" | "none"
            ) {
                return Ok(Some(std::time::Duration::ZERO));
            }
            let d = crate::hibernate_policy::parse_duration(trimmed).ok_or_else(|| {
                ApiError::Config(format!("{var}={v:?} is not a duration like 60s, 60m, or 0"))
            })?;
            Ok(Some(d))
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {var}: {e}"))),
    }
}

/// Event-driven oversight wake, safety heartbeat, and mechanical rules
/// (WI-5058):
/// - `ENGINE_OVERSIGHT_WAKE_WINDOW` (default `60s`)
/// - `ENGINE_OVERSIGHT_WAKE_MIN_GAP` (default `60s`)
/// - `ENGINE_OVERSIGHT_HEARTBEAT_INTERVAL` (default `60m`; `0` disables)
/// - `ENGINE_OVERSIGHT_DEFAULT_WAKE_ON` (comma-separated kinds, or `none`)
/// - `ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED` (`true`/`false`, default `false`)
/// - `ENGINE_OVERSIGHT_AUTO_REMOVE_DELAY` (default `30s`; `0` for immediate)
/// - `ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS` (comma-separated benign kinds:
///   `folder-trust`, `external-imports`; refuses permission kinds)
fn oversight_wake_policy_from_env() -> Result<crate::oversight_wake::Policy> {
    let mut policy = crate::oversight_wake::Policy::default();
    if let Some(d) = parse_duration_or_zero_env("ENGINE_OVERSIGHT_WAKE_WINDOW")? {
        policy.window = d;
    }
    if let Some(d) = parse_duration_or_zero_env("ENGINE_OVERSIGHT_WAKE_MIN_GAP")? {
        policy.min_gap = d;
    }
    if let Some(d) = parse_duration_or_zero_env("ENGINE_OVERSIGHT_HEARTBEAT_INTERVAL")? {
        policy.heartbeat_interval = d;
    }
    match engine_env("ENGINE_OVERSIGHT_DEFAULT_WAKE_ON") {
        Ok(v) if !v.trim().is_empty() => {
            policy.default_wake_on = crate::oversight_wake::parse_default_wake_on(&v)?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_OVERSIGHT_DEFAULT_WAKE_ON: {e}"
            )))
        }
    }
    match engine_env("ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED") {
        Ok(v) if !v.trim().is_empty() => {
            policy.rules.remove_finished_after_handoff =
                parse_bool_env("ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED", &v)?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED: {e}"
            )))
        }
    }
    if let Some(d) = parse_duration_or_zero_env("ENGINE_OVERSIGHT_AUTO_REMOVE_DELAY")? {
        policy.rules.remove_finished_delay = d;
    }
    match engine_env("ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS") {
        Ok(v) if !v.trim().is_empty() => {
            let parts: Vec<String> = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            policy.rules.dismiss_benign_dialogs =
                crate::oversight_rules::normalize_benign_dialogs(&parts)?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS: {e}"
            )))
        }
    }
    Ok(policy)
}

fn oversight_rotate_policy_from_env() -> Result<crate::oversight_rotate::RotationPolicy> {
    let mut policy = crate::oversight_rotate::RotationPolicy::default();
    match engine_env("ENGINE_OVERSIGHT_ROTATE_CONTEXT_TOKENS") {
        Ok(v) if !v.trim().is_empty() => {
            policy.context_tokens_threshold = v.trim().parse::<u64>().map_err(|_| {
                ApiError::Config(format!(
                    "ENGINE_OVERSIGHT_ROTATE_CONTEXT_TOKENS must be a non-negative integer, got {v:?}"
                ))
            })?;
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(ApiError::Config(format!(
                "reading ENGINE_OVERSIGHT_ROTATE_CONTEXT_TOKENS: {e}"
            )))
        }
    }
    if let Some(d) = parse_duration_or_zero_env("ENGINE_OVERSIGHT_ROTATE_MIN_INTERVAL")? {
        policy.min_interval = d;
    }
    Ok(policy)
}

/// `ENGINE_BUDGET_SOFT_PCT` (default 80) and `ENGINE_BUDGET_TICK_SECS`
/// (default 15; `0` enforces nothing). A value that does not parse is a
/// startup error.
fn budget_policy_from_env() -> Result<crate::budget::Policy> {
    let mut policy = crate::budget::Policy::default();
    if let Some(pct) = parse_u64_env("ENGINE_BUDGET_SOFT_PCT")? {
        policy.soft_pct = u32::try_from(pct)
            .map_err(|_| ApiError::Config(format!("ENGINE_BUDGET_SOFT_PCT={pct} is too large")))?;
    }
    if let Some(secs) = parse_u64_env("ENGINE_BUDGET_TICK_SECS")? {
        policy.tick = std::time::Duration::from_secs(secs);
        policy.enabled = secs > 0;
    }
    Ok(policy)
}

fn chat_policy_from_env() -> Result<crate::chats::ChatPolicy> {
    let mut policy = crate::chats::ChatPolicy {
        enabled: true,
        ..Default::default()
    };
    if let Ok(v) = engine_env("ENGINE_CHAT_ENABLED") {
        if !v.trim().is_empty() {
            policy.enabled = parse_bool_env("ENGINE_CHAT_ENABLED", &v)?;
        }
    }
    if let Ok(v) = engine_env("ENGINE_CHAT_COMMAND") {
        let v = v.trim();
        if !v.is_empty() {
            // A JSON array when an argument holds a space; otherwise words.
            let argv: Vec<String> = if v.starts_with('[') {
                serde_json::from_str(v).map_err(|e| {
                    ApiError::Config(format!("ENGINE_CHAT_COMMAND is not a JSON array: {e}"))
                })?
            } else {
                v.split_whitespace().map(str::to_string).collect()
            };
            policy.command = Some(argv).filter(|a| !a.is_empty());
        }
    }
    policy.template = engine_env("ENGINE_CHAT_TEMPLATE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if let Ok(v) = engine_env("ENGINE_CHAT_MODELS_JSON") {
        if !v.trim().is_empty() {
            policy.models = serde_json::from_str(v.trim()).map_err(|e| {
                ApiError::Config(format!(
                    "ENGINE_CHAT_MODELS_JSON must be a JSON array of {{\"id\",\"label\"}}: {e}"
                ))
            })?;
        }
    }
    policy.provider_key = engine_env("ENGINE_CHAT_PROVIDER_KEY")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if let Some(n) = parse_usize_env("ENGINE_CHAT_MAX_PROCESSES")? {
        policy.max_processes = n;
    }
    if let Some(n) = parse_usize_env("ENGINE_CHAT_MAX_PER_CREATOR")? {
        policy.max_per_creator = n;
    }
    if let Ok(v) = engine_env("ENGINE_CHAT_MAX_RSS") {
        if !v.trim().is_empty() {
            policy.max_rss_bytes = crate::hibernate_policy::parse_size(&v).ok_or_else(|| {
                ApiError::Config(format!(
                    "ENGINE_CHAT_MAX_RSS={v:?} is not a size like 2GiB or 512M"
                ))
            })?;
        }
    }
    for (name, slot) in [
        ("ENGINE_CHAT_IDLE_AFTER", &mut policy.idle_after),
        ("ENGINE_CHAT_APPROVAL_TIMEOUT", &mut policy.approval_timeout),
        ("ENGINE_CHAT_TURN_TIMEOUT", &mut policy.turn_timeout),
    ] {
        if let Ok(v) = engine_env(name) {
            if !v.trim().is_empty() {
                *slot = crate::hibernate_policy::parse_duration(&v).ok_or_else(|| {
                    ApiError::Config(format!("{name}={v:?} is not a duration like 60s or 10m"))
                })?;
            }
        }
    }
    policy.validate().map_err(ApiError::Config)?;
    Ok(policy)
}

fn parse_u64_env(name: &str) -> Result<Option<u64>> {
    match engine_env(name) {
        Ok(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<u64>()
                .map_err(|e| ApiError::Config(format!("{name} must be an integer: {e}")))?;
            Ok(Some(parsed))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {name}: {e}"))),
    }
}

fn parse_assistant_profiles_env(name: &str) -> Result<Option<Vec<AssistantProfile>>> {
    match engine_env(name) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = serde_json::from_str::<Vec<AssistantProfile>>(trimmed)
                .map_err(|e| ApiError::Config(format!("parsing {name}: {e}")))?;
            Ok(Some(parsed))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(ApiError::Config(format!("reading {name}: {e}"))),
    }
}

/// Refuse at startup rather than at the first request.
///
/// Every fault here is one whose runtime symptom is a request that names a
/// profile and gets somebody else's — a duplicate name resolving to whichever
/// entry the lookup reached first, or a default that points at nothing and
/// silently falls back. Both are the kind of wrong that answers.
fn validate_assistant_profiles(
    implicit_profile_exists: bool,
    profiles: &[AssistantProfile],
    default_profile: Option<&str>,
) -> Result<()> {
    let mut seen: Vec<&str> = Vec::new();
    if implicit_profile_exists {
        seen.push(IMPLICIT_PROFILE_NAME);
    }
    for profile in profiles {
        let name = profile.name.trim();
        if name.is_empty() {
            return Err(ApiError::Config(
                "assistant profile name must not be empty".into(),
            ));
        }
        if seen.contains(&name) {
            return Err(ApiError::Config(format!(
                "duplicate assistant profile {name:?}: a request naming it would \
                 reach whichever one was read first"
            )));
        }
        if profile.base_url.trim().is_empty() {
            return Err(ApiError::Config(format!(
                "assistant profile {name:?} has no base_url"
            )));
        }
        if profile.api_key.expose().trim().is_empty() {
            return Err(ApiError::Config(format!(
                "assistant profile {name:?} has no api_key"
            )));
        }
        if profile.model.trim().is_empty() {
            return Err(ApiError::Config(format!(
                "assistant profile {name:?} has no model"
            )));
        }
        seen.push(name);
    }
    if let Some(default) = default_profile.map(str::trim).filter(|s| !s.is_empty()) {
        if !seen.contains(&default) {
            return Err(ApiError::Config(format!(
                "assistant_default_profile {default:?} is not configured; known \
                 profiles: {}",
                if seen.is_empty() {
                    "none".to_string()
                } else {
                    seen.join(", ")
                }
            )));
        }
    }
    Ok(())
}

/// One half of the server-side speech pipeline is enabled when its
/// ordered base-URL list is non-empty. A key set against an *empty* list is
/// refused at startup, the same destination rule the chat key follows: a
/// credential the process would carry with nowhere to send it is a
/// misconfiguration, and a silent fall-back to some default audio provider is
/// precisely the wrong repair.
///
/// The reverse — base URLs with no key — is a valid, common configuration: a
/// local Whisper.cpp / Kokoro entry needs no key, and the key (when present) is
/// reused for whichever entry does, the cloud fallback.
fn validate_speech_half(
    label: &str,
    prefix: &str,
    base_urls: &[String],
    api_key: &Option<String>,
) -> Result<()> {
    if api_key.is_some() && base_urls.is_empty() {
        return Err(ApiError::Config(format!(
            "assistant_{prefix}_api_key is set but assistant_{prefix}_base_urls is empty; \
             name the OpenAI-compatible {label} endpoint(s) the key belongs to \
             (assistant_{prefix}_base_urls / ENGINE_ASSISTANT_{}_BASE_URLS)",
            prefix.to_ascii_uppercase()
        )));
    }
    Ok(())
}

/// Resolve an ordered base-URL list: a config-file list wins; else a
/// comma-separated env value (voicemode's form) — where an env var set to the
/// empty string means "disabled", so an operator can turn a half off; else the
/// built-in default. Entries are trimmed and empties dropped.
fn parse_url_list(file: Option<Vec<String>>, env: Option<String>, default: &[&str]) -> Vec<String> {
    if let Some(list) = file {
        return list
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(raw) = env {
        // A set-but-empty value is a deliberate "off", so it is honoured as an
        // empty list rather than falling through to the default.
        return raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    default.iter().map(|s| s.to_string()).collect()
}

fn parse_allowed_origins(file: Option<Vec<String>>, env: Option<String>) -> Vec<String> {
    if let Some(list) = file {
        return list
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(s) = env {
        let list: Vec<String> = s
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    // Estate-neutral default: only the local Vite dev server, so a clean clone
    // works for local development without shipping any maintainer's hostnames.
    // A real deployment names its own PWA origin(s) via ENGINE_ALLOWED_ORIGINS
    // (comma-separated) or the config file — the estate stack sets it in
    // `deploy/estate.overlay.yml`.
    vec![
        "http://localhost:5173".to_string(),
        "http://127.0.0.1:5173".to_string(),
    ]
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Merge the core's `session_transcript_roots` from the config file and
/// `VOGT_SESSION_TRANSCRIPT_ROOTS`. The environment wins per agent, exactly as
/// it does in the core, so a deployment may name only the root it changes.
fn session_transcript_roots(
    from_file: Option<BTreeMap<String, String>>,
    from_env: Option<String>,
) -> Result<BTreeMap<String, String>> {
    let mut roots = from_file.unwrap_or_default();
    let Some(raw) = from_env.filter(|value| !value.trim().is_empty()) else {
        return Ok(roots);
    };
    let env: BTreeMap<String, String> = serde_json::from_str(&raw).map_err(|error| {
        ApiError::Config(format!(
            "VOGT_SESSION_TRANSCRIPT_ROOTS must be a JSON object of paths: {error}"
        ))
    })?;
    roots.extend(env);
    Ok(roots)
}

/// The Codex home a configured `session_transcript_roots.codex` directory
/// lives under. The core reads rollouts as `<root>/<YYYY>/<MM>/<DD>/…` and a
/// pod's write-back stores them as `<home>/sessions/<YYYY>/…`, so the writer's
/// home is the configured root's parent (WI-3865). A path that does not name a
/// `sessions` directory cannot be mapped onto that contract and yields `None`,
/// leaving the caller's later fallbacks in charge.
fn codex_home_for_transcript_root(root: &str, home: Option<&Path>) -> Option<PathBuf> {
    let path = match Path::new(root.trim()).strip_prefix("~") {
        Ok(rest) => home?.join(rest),
        Err(_) => PathBuf::from(root.trim()),
    };
    if path.file_name().is_some_and(|name| name == "sessions") {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_salvage_settings_keep_their_names_defaults_and_fallbacks() {
        use vogt_engine_contract::salvage::{DEFAULT_KEEP_PER_SESSION, DEFAULT_MAX_SESSION_BYTES};
        let d = PodSalvageSettings::from_lookup(|_| None);
        assert!(d.enabled);
        assert_eq!(d.keep, DEFAULT_KEEP_PER_SESSION);
        assert_eq!(d.max_bytes, DEFAULT_MAX_SESSION_BYTES);
        let get = |name: &str| match name {
            "ENGINE_POD_SALVAGE" => Some(" off ".to_string()),
            "ENGINE_POD_SALVAGE_KEEP" => Some("0".to_string()),
            "ENGINE_POD_SALVAGE_MAX_BYTES" => Some(" 42 ".to_string()),
            _ => None,
        };
        let s = PodSalvageSettings::from_lookup(get);
        assert!(!s.enabled);
        assert_eq!(s.keep, DEFAULT_KEEP_PER_SESSION);
        assert_eq!(s.max_bytes, 42);
    }

    /// WI-3865: a pod Codex write-back must land where the core reads. The
    /// live mismatch was a deployment that set `VOGT_SESSION_TRANSCRIPT_ROOTS`
    /// to the host mount while the engine image's own `$HOME` was `/home/vogt`;
    /// the writer stored under the latter and `session.last_reply` read the
    /// former. The configured root is the single source of truth.
    #[test]
    fn the_codex_writeback_home_follows_the_configured_transcript_root() {
        assert_eq!(
            codex_home_for_transcript_root(
                "/home/sprooty/.codex/sessions",
                Some(Path::new("/home/vogt"))
            ),
            Some(PathBuf::from("/home/sprooty/.codex"))
        );
        // A `~` root expands against the process home, not the target home.
        assert_eq!(
            codex_home_for_transcript_root("~/.codex/sessions", Some(Path::new("/home/vogt"))),
            Some(PathBuf::from("/home/vogt/.codex"))
        );
        // Anything else is not a sessions directory and cannot satisfy the
        // write-back contract; the caller's own-home fallback stays in charge.
        assert_eq!(
            codex_home_for_transcript_root("/srv/transcripts", None),
            None
        );
        assert_eq!(
            codex_home_for_transcript_root("~/.codex/sessions", None),
            None
        );
        assert_eq!(codex_home_for_transcript_root("sessions", None), None);
    }

    /// The plumbing, not just the helper: a deployment sets the transcript
    /// root in the same `VOGT_SESSION_TRANSCRIPT_ROOTS` the core reads, and the
    /// engine's write-back home must follow it. Only names no sibling test
    /// touches are mutated, so this stays safe under parallel test execution.
    #[test]
    fn load_puts_the_codex_writeback_where_the_transcript_root_points() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("engine.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "workspace_root = \"{}\"\ntoken = \"engine-token-0123456789\"\n\
                 [session_transcript_roots]\ncodex = \"{}/file/.codex/sessions\"\n",
                dir.path().display(),
                dir.path().display()
            ),
        )
        .unwrap();
        let clear = || {
            std::env::remove_var("VOGT_SESSION_TRANSCRIPT_ROOTS");
            std::env::remove_var("ENGINE_CODEX_TRANSCRIPT_ROOT");
        };
        clear();

        // The config file alone is enough: no deployment needs to state the
        // Codex home separately from the root its core reads.
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(
            cfg.codex_transcript_root,
            Some(dir.path().join("file/.codex"))
        );

        // The environment is the core's own source, and it wins over the file
        // exactly as it does there.
        let env_root = format!("{}/env/.codex/sessions", dir.path().display());
        std::env::set_var(
            "VOGT_SESSION_TRANSCRIPT_ROOTS",
            serde_json::json!({"claude": "/unused", "codex": env_root}).to_string(),
        );
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(
            cfg.codex_transcript_root,
            Some(dir.path().join("env/.codex"))
        );

        // An explicit Codex home still outranks the derived one.
        let explicit = dir.path().join("explicit");
        std::env::set_var("ENGINE_CODEX_TRANSCRIPT_ROOT", &explicit);
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(cfg.codex_transcript_root, Some(explicit));
        clear();
    }

    #[test]
    fn session_roots_from_the_environment_merge_over_the_file() {
        let mut file = BTreeMap::new();
        file.insert("claude".to_string(), "~/.claude/projects".to_string());
        let roots = session_transcript_roots(
            Some(file),
            Some(r#"{"codex":"/mnt/vogt/.codex/sessions"}"#.to_string()),
        )
        .unwrap();
        assert_eq!(
            roots.get("claude").map(String::as_str),
            Some("~/.claude/projects")
        );
        assert_eq!(
            roots.get("codex").map(String::as_str),
            Some("/mnt/vogt/.codex/sessions")
        );
        // A malformed value is a startup error, never a silent fallback to a
        // different root than the core will read.
        assert!(session_transcript_roots(None, Some("not json".to_string())).is_err());
    }

    #[test]
    fn parses_scrollback_bytes_env() {
        const NAME: &str = "ENGINE_TEST_SCROLLBACK_BYTES_VALID";
        std::env::set_var(NAME, "1048576");
        let parsed = parse_usize_env(NAME).unwrap();
        std::env::remove_var(NAME);

        assert_eq!(parsed, Some(1_048_576));
    }

    #[test]
    fn rejects_invalid_scrollback_bytes_env() {
        const NAME: &str = "ENGINE_TEST_SCROLLBACK_BYTES_INVALID";
        std::env::set_var(NAME, "not-a-number");
        let err = parse_usize_env(NAME).unwrap_err();
        std::env::remove_var(NAME);

        assert!(err.to_string().contains(NAME));
    }

    #[test]
    fn the_deployment_wide_core_token_can_be_a_file_in_the_config() {
        // The recommended form is a brokered file, and until this existed the
        // config file could express it for every *paired* token and not for
        // the fallback — so the obvious key was silently ignored and the
        // refusal named something else entirely.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-token");
        std::fs::write(&path, " fallback-core-token \n").unwrap();

        assert_eq!(
            read_token_path(Some(&path.display().to_string())).unwrap(),
            Some("fallback-core-token".to_string())
        );
        assert_eq!(read_token_path(None).unwrap(), None);
        assert_eq!(read_token_path(Some("   ")).unwrap(), None);
    }

    #[test]
    fn an_empty_core_token_file_fails_the_boot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-token");
        std::fs::write(&path, "\n").unwrap();

        let err = read_token_path(Some(&path.display().to_string())).unwrap_err();
        assert!(
            err.to_string().contains("is empty"),
            "a deployment mid-rotation must not quietly fall through to a \
             shared actor: {err}"
        );
    }

    #[test]
    fn a_missing_core_token_file_fails_the_boot() {
        let err = read_token_path(Some("/nonexistent/core-token")).unwrap_err();
        assert!(err.to_string().contains("vogt_core_token_file"));
    }

    // -- Assistant provider profiles --------------------------------

    fn profile(name: &str, model: &str) -> AssistantProfile {
        AssistantProfile {
            name: name.into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "sk-or".into(),
            model: model.into(),
            reasoning_effort: None,
            allow_claude_proxy: false,
        }
    }

    #[test]
    fn two_profiles_with_one_name_are_refused_at_startup() {
        // The runtime symptom of a duplicate is a request that names a
        // profile and reaches whichever entry the lookup happened to find
        // first — an answer, on the wrong key, that nothing reports.
        let err = validate_assistant_profiles(
            false,
            &[profile("openrouter", "a"), profile("openrouter", "b")],
            None,
        )
        .expect_err("a duplicate name must not boot");
        let message = format!("{err:?}");
        assert!(message.contains("openrouter"), "{message}");
    }

    #[test]
    fn a_named_profile_may_not_collide_with_the_implicit_one() {
        assert!(validate_assistant_profiles(true, &[profile("default", "a")], None).is_err());
        assert!(validate_assistant_profiles(false, &[profile("default", "a")], None).is_ok());
    }

    #[test]
    fn a_default_that_names_nothing_is_refused_and_lists_what_exists() {
        // Otherwise it falls back silently and every request runs somewhere
        // other than where the operator wrote down.
        let err =
            validate_assistant_profiles(true, &[profile("openrouter", "a")], Some("openrouterr"))
                .expect_err("an unknown default must not boot");
        let message = format!("{err:?}");
        assert!(message.contains("openrouterr"), "{message}");
        assert!(message.contains("default"), "{message}");
        assert!(message.contains("openrouter"), "{message}");
    }

    #[test]
    fn the_implicit_profile_can_be_the_named_default() {
        assert!(
            validate_assistant_profiles(true, &[profile("openrouter", "a")], Some("default"))
                .is_ok()
        );
        assert!(
            validate_assistant_profiles(false, &[profile("openrouter", "a")], Some("default"))
                .is_err()
        );
    }

    #[test]
    fn a_profile_missing_a_route_or_a_key_is_refused_by_name() {
        // Each of these is a profile that would exist, be offerable in
        // `/api/config`, and fail only when somebody spoke to it.
        type Break = fn(&mut AssistantProfile);
        let cases: [(&str, Break); 3] = [
            ("base_url", |p| p.base_url = "  ".into()),
            ("api_key", |p| p.api_key = String::new().into()),
            ("model", |p| p.model = String::new()),
        ];
        for (field, mutate) in cases {
            let mut broken = profile("openrouter", "a");
            mutate(&mut broken);
            let err = validate_assistant_profiles(false, &[broken], None)
                .expect_err("a profile with no {field} must not boot");
            let message = format!("{err:?}");
            assert!(message.contains("openrouter"), "{field}: {message}");
            assert!(message.contains(field), "{field}: {message}");
        }
    }

    #[test]
    fn an_empty_profile_name_is_refused() {
        assert!(validate_assistant_profiles(false, &[profile("  ", "a")], None).is_err());
    }

    // -- Server-side speech ----------------------------------------

    #[test]
    fn a_speech_key_with_an_empty_url_list_is_refused_and_names_the_setting() {
        // The runtime symptom otherwise is a key the process carries with
        // nowhere to send it, or a silent fall-back to some default audio
        // provider — the same failure the chat key's rule refuses.
        let err = validate_speech_half("STT", "stt", &[], &Some("sk-audio".to_string()))
            .expect_err("a key with an empty base-URL list must not boot");
        let message = format!("{err:?}");
        assert!(message.contains("assistant_stt_base_urls"), "{message}");
        assert!(
            message.contains("ENGINE_ASSISTANT_STT_BASE_URLS"),
            "{message}"
        );
    }

    #[test]
    fn a_speech_half_may_have_urls_without_a_key() {
        // A local Whisper.cpp / Kokoro entry needs no key; the key, when
        // present, is reused for whichever entry does (the cloud fallback).
        let urls = vec![
            "http://127.0.0.1:2022/v1".to_string(),
            "https://api.openai.com/v1".to_string(),
        ];
        assert!(validate_speech_half("STT", "stt", &urls, &None).is_ok());
        assert!(validate_speech_half("STT", "stt", &urls, &Some("sk".into())).is_ok());
        // Empty list, no key: disabled, which is a valid state (404 ⇒ client
        // falls back).
        assert!(validate_speech_half("STT", "stt", &[], &None).is_ok());
    }

    #[test]
    fn the_url_list_is_off_unless_configured_and_parses_voicemodes_when_given() {
        // Unset ⇒ off. Advertising a backend nobody configured is the lie
        // to forbid, so absence stays absence (see DEFAULT_STT_BASE_URLS).
        assert!(parse_url_list(None, None, DEFAULT_STT_BASE_URLS).is_empty());
        // Voicemode's own list, when a deployment states it, parses 1:1.
        assert_eq!(
            parse_url_list(None, None, VOICEMODE_STT_BASE_URLS),
            vec![
                "http://127.0.0.1:2022/v1".to_string(),
                "https://api.openai.com/v1".to_string(),
            ]
        );
        // A comma-separated env value is split, in order; an env set to empty
        // is a deliberate "off".
        assert_eq!(
            parse_url_list(None, Some(" a , b ,, c ".into()), DEFAULT_STT_BASE_URLS),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert!(parse_url_list(None, Some("".into()), DEFAULT_STT_BASE_URLS).is_empty());
        // Both halves are off by default, and both take voicemode's list.
        assert!(parse_url_list(None, None, DEFAULT_TTS_BASE_URLS).is_empty());
        assert_eq!(
            parse_url_list(None, None, VOICEMODE_TTS_BASE_URLS),
            vec![
                "http://127.0.0.1:8880/v1".to_string(),
                "https://api.openai.com/v1".to_string(),
            ]
        );
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    /// Worktree cleanup on stop is on by default (WI-1750); hibernation joins
    /// only on an explicit true, and an explicit false keeps build output.
    #[test]
    fn worktree_clean_defaults_to_stop_only() {
        let stop_only = WorktreeClean {
            stop: true,
            hibernate: false,
        };
        let both = WorktreeClean {
            stop: true,
            hibernate: true,
        };
        let off = WorktreeClean {
            stop: false,
            hibernate: false,
        };
        assert_eq!(parse_worktree_clean(None).unwrap(), stop_only);
        assert_eq!(parse_worktree_clean(Some("")).unwrap(), stop_only);
        assert_eq!(parse_worktree_clean(Some("  ")).unwrap(), stop_only);
        assert_eq!(parse_worktree_clean(Some("1")).unwrap(), both);
        assert_eq!(parse_worktree_clean(Some("true")).unwrap(), both);
        assert_eq!(parse_worktree_clean(Some("0")).unwrap(), off);
        assert_eq!(parse_worktree_clean(Some("false")).unwrap(), off);
        assert!(parse_worktree_clean(Some("maybe")).is_err());
    }

    #[test]
    fn scratch_and_free_space_settings() {
        assert_eq!(parse_gib("X", None, 2).unwrap(), 2 << 30);
        assert_eq!(parse_gib("X", Some(" 5 "), 2).unwrap(), 5 << 30);
        assert!(parse_gib("X", Some("0"), 2).is_err());
        assert!(parse_gib("X", Some("x"), 2).is_err());
        assert!(parse_shared_cargo_target_dir(None)
            .unwrap()
            .ends_with("cargo-target"));
        assert_eq!(parse_shared_cargo_target_dir(Some("off")), None);
        assert_eq!(
            parse_shared_cargo_target_dir(Some("/srv/t")),
            Some(std::path::PathBuf::from("/srv/t"))
        );
        assert_eq!(parse_min_free_percent(None).unwrap(), 10);
        assert_eq!(parse_min_free_percent(Some("0")).unwrap(), 0);
        assert_eq!(parse_min_free_percent(Some("25")).unwrap(), 25);
        assert!(parse_min_free_percent(Some("100")).is_err());
        assert!(parse_min_free_percent(Some("-1")).is_err());
    }

    #[test]
    fn disk_warn_percent_is_a_percent_from_1_to_100() {
        assert_eq!(parse_disk_warn_percent(None).unwrap(), 85);
        assert_eq!(parse_disk_warn_percent(Some(" ")).unwrap(), 85);
        assert_eq!(parse_disk_warn_percent(Some("1")).unwrap(), 1);
        assert_eq!(parse_disk_warn_percent(Some(" 90 ")).unwrap(), 90);
        assert_eq!(parse_disk_warn_percent(Some("100")).unwrap(), 100);
        for bad in ["0", "101", "255", "256", "-5", "85%", "eighty"] {
            assert!(
                parse_disk_warn_percent(Some(bad)).is_err(),
                "{bad} accepted"
            );
        }
    }

    /// The document comes from a file when one is named, the inline
    /// environment value is accepted but withdrawn from the environment, and
    /// an empty file fails the boot rather than silently disabling push.
    #[test]
    fn fcm_service_account_prefers_a_file_and_scrubs_the_inline_variable() {
        let dir = std::env::temp_dir().join(format!("fcm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let document = dir.join("sa.json");
        std::fs::write(&document, "{\"type\": \"service_account\"}\n").unwrap();

        // The config file's path wins over everything.
        assert_eq!(
            fcm_service_account(Some(document.to_str().unwrap()), Some("inline".into()))
                .unwrap()
                .as_deref(),
            Some("{\"type\": \"service_account\"}")
        );

        // The inline environment value is read once and then gone.
        unsafe { std::env::set_var("ENGINE_FCM_SERVICE_ACCOUNT_JSON", "{\"inline\": true}") };
        assert_eq!(
            fcm_service_account(None, None).unwrap().as_deref(),
            Some("{\"inline\": true}")
        );
        assert!(
            std::env::var("ENGINE_FCM_SERVICE_ACCOUNT_JSON").is_err(),
            "the private key must not stay in the environment sessions inherit"
        );

        // An empty file is a fault, not "no push".
        let empty = dir.join("empty.json");
        std::fs::write(&empty, "\n").unwrap();
        assert!(fcm_service_account(Some(empty.to_str().unwrap()), None).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The three settings the CLI parser owns — the token, the bind address and
    /// the config path — are resolved by `load` through `engine_env`, so
    /// `ENGINE_TOKEN`/`ENGINE_BIND` in the environment are honoured.
    ///
    /// Kept in one test because these env names are process-global: two tests
    /// setting `ENGINE_TOKEN` in parallel would race. No other test in this
    /// crate touches these names or calls `load`.
    #[test]
    fn load_honours_engine_token_and_bind() {
        // A config file that only fixes `workspace_root` (to a directory that
        // exists, so the canonicalize in `load` succeeds) — the token and bind
        // are deliberately left for the environment to supply.
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("engine.toml");
        std::fs::write(
            &cfg_path,
            format!("workspace_root = \"{}\"\n", dir.path().display()),
        )
        .unwrap();

        let clear = || unsafe {
            std::env::remove_var("ENGINE_TOKEN");
            std::env::remove_var("ENGINE_BIND");
            std::env::remove_var("VOGT_CODEX_SESSION_ID");
            std::env::remove_var("ENGINE_CODEX_APPROVAL_POLICY");
            std::env::remove_var("ENGINE_SESSION_BACKEND");
            std::env::remove_var("VOGT_ENGINE_SESSION_BACKEND");
            std::env::remove_var("ENGINE_POD_BACKENDS_ENABLED");
        };
        clear();

        // `ENGINE_TOKEN` / `ENGINE_BIND` are honoured.
        unsafe {
            std::env::set_var("ENGINE_TOKEN", "engine-primary-token-0123456789");
            std::env::set_var("ENGINE_BIND", "127.0.0.1:9001");
        }
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(
            crate::secret::expose_opt(&cfg.token),
            Some("engine-primary-token-0123456789")
        );
        assert_eq!(cfg.bind.port(), 9001);

        // A `--token` flag still beats the environment entirely.
        let cfg = load(
            Some(&cfg_path),
            None,
            Some("cli-flag-token-0123456789".to_string()),
        )
        .unwrap();
        assert_eq!(
            crate::secret::expose_opt(&cfg.token),
            Some("cli-flag-token-0123456789")
        );

        // WI-1354: the image bakes the fork, so a fresh Codex launch is pinned
        // unless the deployment opts out. The old default (false) left a fresh
        // session with no conversation id and hibernation refused it.
        assert!(
            cfg.codex_session_id,
            "the pin is on when nothing says otherwise"
        );
        unsafe { std::env::set_var("VOGT_CODEX_SESSION_ID", "false") };
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert!(!cfg.codex_session_id, "stock npm Codex opts out explicitly");

        // WI-2028: driven Codex workers do not stop for approval unless the
        // deployment asks for the per-command prompts back. A value Codex does
        // not accept is a startup error, never handed to the CLI.
        assert_eq!(cfg.codex_approval_policy, "never");
        unsafe { std::env::set_var("ENGINE_CODEX_APPROVAL_POLICY", "on-request") };
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(cfg.codex_approval_policy, "on-request");
        unsafe { std::env::set_var("ENGINE_CODEX_APPROVAL_POLICY", "sometimes") };
        assert!(load(Some(&cfg_path), None, None).is_err());
        unsafe { std::env::remove_var("ENGINE_CODEX_APPROVAL_POLICY") };

        // WI-3169: a pod deployment's agent templates run as pods. vogt-dev
        // sets VOGT_ENGINE_SESSION_BACKEND=pod and every built-in template
        // still ran in the engine container.
        let backend_of = |cfg: &Config, name: &str| {
            cfg.session_templates
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.backend.clone())
                .unwrap()
        };
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(backend_of(&cfg, "Claude Code (protected)"), "local");
        assert!(
            !cfg.session_templates
                .iter()
                .find(|t| t.name == "Claude Code (protected)")
                .unwrap()
                .host_capable,
            "local defaults are host-only"
        );
        // WI-3844: Codex is pod-only because the engine image deliberately
        // keeps INSTALL_AI_CLIENTS=false; it must never launch on the host.
        let codex = cfg
            .session_templates
            .iter()
            .find(|t| t.name == "Codex (protected)")
            .unwrap();
        assert_eq!(codex.backend, "pod");
        assert!(codex.supports_pod());
        assert!(!codex.supports_host(), "Codex must be pod-only");
        // Claude Code and opencode are pod-capable without moving their
        // default: a deployment that does not opt the built-ins into pods
        // still starts them on the host, and `placement=pod` is available.
        let claude = cfg
            .session_templates
            .iter()
            .find(|t| t.name == "Claude Code (protected)")
            .unwrap();
        assert_eq!(claude.backend, "local");
        assert!(claude.supports_host(), "the default stays the host");
        assert!(claude.supports_pod(), "Claude Code may run in a pod");
        let opencode = cfg
            .session_templates
            .iter()
            .find(|t| t.name == "OpenCode (protected)")
            .unwrap();
        assert_eq!(opencode.backend, "local");
        assert!(opencode.supports_host(), "the default stays the host");
        assert!(opencode.supports_pod(), "opencode may run in a pod");
        let agy = cfg
            .session_templates
            .iter()
            .find(|t| t.name == "Antigravity (protected)")
            .unwrap();
        assert_eq!(agy.backend, "pod", "agy runs in a pod only");
        assert!(!agy.supports_host());
        assert_eq!(
            agy.command.as_deref(),
            Some(&["vogt-agent-auth", "run", "--", "agy"].map(String::from)[..])
        );
        unsafe {
            std::env::set_var("VOGT_ENGINE_SESSION_BACKEND", "pod");
            std::env::set_var("ENGINE_POD_BACKENDS_ENABLED", "true");
        }
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        for name in [
            "Claude Code (protected)",
            "Codex (protected)",
            "Shell",
            "Pod",
        ] {
            assert_eq!(backend_of(&cfg, name), "pod", "{name}");
        }
        assert!(
            cfg.session_templates
                .iter()
                .find(|t| t.name == "Claude Code (protected)")
                .unwrap()
                .host_capable,
            "pod defaults are dual-placement"
        );
        unsafe { std::env::set_var("ENGINE_SESSION_BACKEND", "local") };
        let cfg = load(Some(&cfg_path), None, None).unwrap();
        assert_eq!(backend_of(&cfg, "Claude Code (protected)"), "local");
        assert_eq!(backend_of(&cfg, "Pod"), "pod");
        unsafe { std::env::set_var("ENGINE_SESSION_BACKEND", "k8s") };
        assert!(load(Some(&cfg_path), None, None).is_err());
        unsafe {
            std::env::remove_var("ENGINE_SESSION_BACKEND");
            std::env::set_var("ENGINE_POD_BACKENDS_ENABLED", "false");
        }
        assert!(
            load(Some(&cfg_path), None, None).is_err(),
            "pod needs pods enabled"
        );

        clear();
    }

    /// `ENGINE_CONFIG` resolves the config path, so `main` can prefer a
    /// `--config` flag and fall back to the env name.
    #[test]
    fn config_path_from_env_reads_engine_config() {
        let clear = || unsafe { std::env::remove_var("ENGINE_CONFIG") };
        clear();
        assert!(config_path_from_env().is_none(), "unset means unset");

        unsafe { std::env::set_var("ENGINE_CONFIG", "/etc/engine.toml") };
        assert_eq!(
            config_path_from_env(),
            Some(std::path::PathBuf::from("/etc/engine.toml"))
        );
        clear();
    }

    #[test]
    fn agent_auth_urls_require_https_origins_without_paths() {
        assert_eq!(
            validate_https_origin(
                "ENGINE_AGENT_AUTH_PUBLIC_URL",
                Some(" https://192.168.1.75:18197/ ".into())
            )
            .unwrap()
            .as_deref(),
            Some("https://192.168.1.75:18197")
        );
        for value in [
            "http://192.168.1.75:18197",
            "https://192.168.1.75:18197/mcp",
            "https://user@example.test",
            "https://example.test?x=1",
            "https://example.test:bad",
            "https://:443",
            "https://example..test",
        ] {
            assert!(
                validate_https_origin("url", Some(value.into())).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn oversight_wake_env_parses_heartbeat_and_rules_and_refuses_permission_auto_dismiss() {
        let vars = [
            "ENGINE_OVERSIGHT_WAKE_WINDOW",
            "ENGINE_OVERSIGHT_WAKE_MIN_GAP",
            "ENGINE_OVERSIGHT_HEARTBEAT_INTERVAL",
            "ENGINE_OVERSIGHT_DEFAULT_WAKE_ON",
            "ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED",
            "ENGINE_OVERSIGHT_AUTO_REMOVE_DELAY",
            "ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS",
        ];
        let clear = || {
            for k in vars {
                unsafe { std::env::remove_var(k) };
            }
        };
        clear();

        let def = oversight_wake_policy_from_env().unwrap();
        assert_eq!(def.heartbeat_interval, std::time::Duration::from_secs(3600));
        assert!(!def.rules.remove_finished_after_handoff);
        assert!(def.rules.dismiss_benign_dialogs.is_empty());

        unsafe {
            std::env::set_var("ENGINE_OVERSIGHT_WAKE_WINDOW", "15s");
            std::env::set_var("ENGINE_OVERSIGHT_WAKE_MIN_GAP", "20s");
            std::env::set_var("ENGINE_OVERSIGHT_HEARTBEAT_INTERVAL", "0");
            std::env::set_var("ENGINE_OVERSIGHT_DEFAULT_WAKE_ON", "done,handoff,ci");
            std::env::set_var("ENGINE_OVERSIGHT_AUTO_REMOVE_FINISHED", "true");
            std::env::set_var("ENGINE_OVERSIGHT_AUTO_REMOVE_DELAY", "10s");
            std::env::set_var(
                "ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS",
                "folder-trust,external-imports",
            );
        }
        let custom = oversight_wake_policy_from_env().unwrap();
        assert_eq!(custom.window, std::time::Duration::from_secs(15));
        assert_eq!(custom.min_gap, std::time::Duration::from_secs(20));
        assert_eq!(custom.heartbeat_interval, std::time::Duration::ZERO);
        assert_eq!(custom.default_wake_on, vec!["done", "handoff", "ci"]);
        assert!(custom.rules.remove_finished_after_handoff);
        assert_eq!(
            custom.rules.remove_finished_delay,
            std::time::Duration::from_secs(10)
        );
        assert_eq!(
            custom.rules.dismiss_benign_dialogs,
            vec!["folder-trust", "external-imports"]
        );

        unsafe { std::env::set_var("ENGINE_OVERSIGHT_AUTO_DISMISS_DIALOGS", "permission") };
        assert!(
            oversight_wake_policy_from_env().is_err(),
            "permission dialogs must never be configurable as benign"
        );
        clear();
    }
}
