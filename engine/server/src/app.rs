use std::sync::Arc;

use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue, Method},
    middleware,
    routing::{any, get, post, put},
    Router,
};
use tower_http::{compression::CompressionLayer, cors::CorsLayer, trace::TraceLayer};

use crate::gui as gui_handlers;
use crate::push_api;
use crate::{
    agent_clis, agent_stream,
    agent_tasks::{self, AgentTaskRegistry},
    api, assets,
    assistant::AssistantRuntime,
    assistant_api,
    assistant_log::AssistantLog,
    assistant_speech::{self, AssistantSpeech},
    auth, chat_api,
    chats::ChatRuntime,
    client_diag,
    config::Config,
    core_auth::CoreIdentityCache,
    events::EventBus,
    files, git,
    gui::GuiRegistry,
    history::SessionHistory,
    history_api, observability,
    push::PushManager,
    secret_broker, session_files,
    sessions::SessionRegistry,
    vogt_core::{self, VogtCore},
    ws,
};

/// Path prefixes that belong to a machine API and must never be answered by
/// the PWA. Each is owned all the way to its leaves — `/mcp` by the
/// proxy routes below, `/api` by the explicit JSON 404 below that — so an
/// unknown path under one is an error and not a front-end route.
///
/// Ordering the catch-all last is not enough on its own: it only protects
/// paths that are *registered*, so `/api/openapi.json` was claimed by the SPA
/// fallback and answered `200 text/html`. Public so the router and its tests
/// name the same strings, which is what makes the guarantee a property rather
/// than a comment.
pub const MACHINE_NAMESPACES: [&str; 2] = ["/api", "/mcp"];

/// Body-size ceiling for the JSON file-write route (`PUT /api/files`). It
/// buffers the whole body (a base64 or UTF-8 payload) via the `Json`
/// extractor, so this caps memory, not just transfer size. 16 MiB comfortably
/// covers an editor save of the largest readable file (`MAX_READ_BYTES`, 5 MiB)
/// even after base64 inflation — well above axum's 2 MiB default, which
/// otherwise rejected mid-size saves with `HTTP 413`. Large *uploads* do not
/// use this route: they stream through `PUT /api/files/upload`, which never
/// buffers the body and carries no such limit.
const JSON_WRITE_BODY_LIMIT: usize = 16 * 1024 * 1024;

pub struct AppState {
    pub agent_auth: Arc<agent_stream::AgentAuth>,
    pub config: Arc<Config>,
    pub auth: Arc<auth::AuthRuntime>,
    pub sessions: Arc<SessionRegistry>,
    pub bus: EventBus,
    pub gui: Arc<GuiRegistry>,
    pub push: Arc<PushManager>,
    pub agent_tasks: Arc<AgentTaskRegistry>,
    pub history: Option<Arc<SessionHistory>>,
    /// None when `assistant_api_key` is not configured; routes 404.
    pub assistant: Option<Arc<AssistantRuntime>>,
    /// Held by the one live call this engine serves at a time: the
    /// assistant has one conversation, and two people talking into it at
    /// once would each hear answers to the other.
    pub call_slot: Arc<tokio::sync::Mutex<()>>,
    /// Server-side speech proxy, or `None` when neither the STT nor
    /// the TTS half is configured — in which case both `/api/assistant/stt`
    /// and `/api/assistant/tts` answer 404 and the client falls back.
    /// Configured independently of the chat profile: its base URL, key and
    /// model come from the `assistant_stt_*` / `assistant_tts_*` keys, never
    /// from `assistant_profiles`.
    pub assistant_speech: Option<Arc<AssistantSpeech>>,
    /// The durable assistant interaction log. Engine-local, so an
    /// absent core costs it nothing. `None` only when the store could
    /// not be opened, which degrades to a live-only conversation rather than
    /// refusing the assistant.
    pub assistant_log: Option<Arc<AssistantLog>>,
    /// None when no vogt-core is configured, which is the engine running as
    /// it always has. The Vogt routes then answer 503 with a named reason
    /// and every session keeps working.
    pub vogt_core: Option<Arc<VogtCore>>,
    /// What the core said each bearer is, remembered briefly. The bearer
    /// gate and the WebSocket handshake both read it (`core_auth`).
    pub core_identities: Arc<CoreIdentityCache>,
    /// The runtime-pinned agent CLIs: where they live and the one
    /// installer that may move them. Always present; an image without the
    /// installer reports `installer_present: false` and refuses the POST.
    pub agent_clis: Arc<agent_clis::AgentCliRuntime>,
    /// The hibernation watcher's policy, changeable while the engine runs
    /// (WI-4457). Seeded from `config.hibernation`, then the saved overrides.
    pub hibernation: Arc<crate::hibernate_policy::LivePolicy>,
    /// Quick chats (WI-1097), or `None` when they are off or no Codex launch
    /// is configured; their routes then 404.
    pub chats: Option<Arc<ChatRuntime>>,
    /// Cached workspace tree sizes for `GET /api/workspaces` (WI-1340).
    pub workspace_sizes: Arc<crate::workspaces::WorkspaceSizes>,
    /// The nightly sweep for orphaned worktree build output (WI-1773): its
    /// mode and the last report, for `GET /api/status`.
    pub worktree_sweep: Arc<crate::worktree_sweep::WorktreeSweepState>,
    /// The process-lifetime background tasks spawned at boot (WI-4650).
    pub boot_tasks: Arc<crate::boot_tasks::BootTasks>,
    /// Event-driven oversight wake counters and rolling turns/hour telemetry
    /// (WI-5058).
    pub oversight_telemetry: Arc<crate::oversight_wake::OversightTelemetry>,
    pub oversight_rotate: Arc<crate::oversight_rotate::RotationTracker>,
}

async fn build_state(cfg: Config) -> Arc<AppState> {
    let cfg = Arc::new(cfg);
    let workspace_size_ttl = cfg.workspace_size_ttl;
    let bus = EventBus::default();

    // Initialize session history (optional, continues if init fails)
    let history = match SessionHistory::new(&cfg.state_dir).await {
        Ok(h) => {
            tracing::info!("session history enabled");
            Some(Arc::new(h))
        }
        Err(e) => {
            tracing::warn!("session history disabled: {}", e);
            None
        }
    };

    // One-shot backfill: index raw session logs that survived a hard
    // restart but never got an index row (the engine was SIGKILLed before it
    // could archive). Spawned rather than awaited so a large log dir does not
    // delay the server binding its port; it runs once and reports the count.
    //
    // Before that, and awaited so it is done before any session of this
    // process can write a provisional row: close out every row the previous
    // process left with no `ended_at`. No session survives a restart, so
    // each of them was killed by it (`SessionHistory::reconcile_unfinished`).
    let booted_at = time::OffsetDateTime::now_utc();
    if let Some(history) = history.as_ref() {
        match history.reconcile_unfinished().await {
            Ok(0) => {}
            Ok(closed) => tracing::info!(
                closed,
                "closed out history rows left unfinished by the previous engine process"
            ),
            Err(e) => tracing::warn!("history reconcile failed: {e}"),
        }
    }
    if let Some(history) = history.clone() {
        tokio::spawn(async move {
            match history.backfill_orphaned_logs_before(booted_at).await {
                Ok(0) => {}
                Ok(recovered) => {
                    tracing::info!(recovered, "backfilled orphaned session logs into history")
                }
                Err(e) => tracing::warn!("history backfill failed: {e}"),
            }
        });
    }

    let sessions = Arc::new(SessionRegistry::new(
        Arc::clone(&cfg),
        bus.clone(),
        history.clone(),
    ));
    {
        // One warning naming manifest lines whose secret is missing or empty.
        let broker = Arc::clone(sessions.secret_broker());
        tokio::spawn(async move {
            broker.warn_unresolvable_secrets().await;
        });
    }
    let gui = Arc::new(GuiRegistry::new());
    let push = Arc::new(
        PushManager::with_subject(
            &cfg.state_dir,
            cfg.fcm_service_account_json.as_deref(),
            &cfg.vapid_subject,
        )
        .expect("push manager init"),
    );
    let agent_tasks = Arc::new(
        AgentTaskRegistry::new(
            &cfg.state_dir,
            Arc::clone(&sessions),
            Arc::clone(&push),
            bus.clone(),
        )
        .expect("agent task registry init"),
    );

    // The durable assistant interaction log, opened like session
    // history: engine-local under `state_dir`, and a failed open degrades to a
    // live-only conversation rather than refusing the assistant.
    let assistant_log = match AssistantLog::new(&cfg.state_dir).await {
        Ok(log) => Some(Arc::new(log)),
        Err(e) => {
            tracing::warn!("assistant interaction log disabled: {e}");
            None
        }
    };

    let assistant = AssistantRuntime::from_config(
        &cfg,
        Arc::clone(&sessions),
        Arc::clone(&agent_tasks),
        Arc::clone(&push),
        bus.clone(),
        assistant_log.clone(),
    );
    if assistant.is_some() {
        tracing::info!(model = %cfg.assistant_model, "assistant enabled");
    }

    // Server-side speech, configured independently of the chat
    // profile. `None` when neither half is set, and each route 404s per half.
    let assistant_speech = AssistantSpeech::from_config(&cfg);
    if let Some(speech) = assistant_speech.as_ref() {
        tracing::info!(
            stt = speech.stt_enabled(),
            tts = speech.tts_enabled(),
            "server-side speech enabled"
        );
    }

    let vogt_core = VogtCore::from_config(&cfg);
    if let Some(core) = vogt_core.as_ref() {
        sessions.set_core(Arc::clone(core));
    }
    match cfg.vogt_core_url.as_deref() {
        Some(url) => tracing::info!(
            url = %url,
            // Presence only, never values: whether the two halves share a
            // stack secret, and whether a static break-glass token is set.
            stack_secret = cfg.vogt_core_token.is_some(),
            break_glass_token = cfg.token.is_some(),
            "vogt-core front door enabled: credentials are checked by the core"
        ),
        // Logged at info, not warn: an engine with no core is a supported
        // deployment, not a misconfiguration.
        None => {
            tracing::info!("no vogt-core configured; /api/vogt and /mcp will refuse")
        }
    }

    let chats =
        ChatRuntime::from_config(Arc::clone(&cfg), bus.clone(), Arc::clone(&sessions)).await;
    if chats.is_some() {
        tracing::info!("quick chats enabled");
    }

    let agent_clis_paths = cfg.agent_clis.clone();
    let hibernation = Arc::new(crate::hibernate_policy::LivePolicy::load(
        cfg.hibernation.clone(),
        Some(cfg.state_dir.join("hibernation-policy.json")),
    ));
    // The pod config is shared by every clone of it, so the registry sees
    // a person's saved placement policy too (WI-5002).
    cfg.pod
        .placement
        .attach_file(cfg.state_dir.join("pod-placement-policy.json"));
    Arc::new(AppState {
        agent_auth: agent_stream::global(),
        config: cfg,
        auth: Arc::new(auth::AuthRuntime::default()),
        sessions,
        bus,
        gui,
        push,
        agent_tasks,
        history,
        assistant,
        call_slot: Arc::new(tokio::sync::Mutex::new(())),
        assistant_speech,
        assistant_log,
        vogt_core,
        core_identities: Arc::new(CoreIdentityCache::default()),
        agent_clis: Arc::new(agent_clis::AgentCliRuntime::new(agent_clis_paths)),
        hibernation,
        chats,
        workspace_sizes: Arc::new(crate::workspaces::WorkspaceSizes::new(workspace_size_ttl)),
        worktree_sweep: Arc::new(crate::worktree_sweep::WorktreeSweepState::new(
            crate::worktree_sweep::SweepMode::from_env(),
        )),
        boot_tasks: Default::default(),
        oversight_telemetry: Arc::new(crate::oversight_wake::OversightTelemetry::default()),
        oversight_rotate: Arc::new(crate::oversight_rotate::RotationTracker::new()),
    })
}

fn spawn_background_tasks(state: &Arc<AppState>) {
    // Background task: fan out a push notification whenever a session enters
    // `waiting-for-input` or `errored`. Subscribes to the events bus.
    push_api::spawn_activity_watcher(Arc::clone(state));
    // Background task: notify once when a session has sat `Idle` for a long
    // time without a recognizable prompt (the waiting-for-input heuristic
    // never fired).
    push_api::spawn_idle_stall_watcher(Arc::clone(state));
    push_api::spawn_digest_flusher(Arc::clone(state));
    // Background task: the human fallback ladder for open escalations
    // (WI-996 E3): promote, page the webhook, remind, resolve.
    crate::escalation_ladder::spawn_escalation_ladder(Arc::clone(state));
    // One background reader of vogt-core's event cursor, and everything that
    // cares about a core-side change hangs off it. The follower republishes
    // each change onto this server's bus as `VogtChanged`; the
    // browser gets it over SSE, and the drift watcher below gets it the same
    // way a session watcher gets an activity change. No-ops when no core or
    // no core token is configured.
    vogt_core::spawn_event_follower(Arc::clone(state));
    // gh#1460: report stale GitHub-bound brokered tokens to the Inbox and
    // re-check them in the background.
    crate::github_token_check::spawn(Arc::clone(state));
    // GH #1466: a wake that lost its conversation raises an Inbox item.
    if let Some(core) = state.vogt_core.clone() {
        state
            .sessions
            .set_conversation_lost_sink(Arc::new(move |lost: crate::sessions::ConversationLost| {
                let core = Arc::clone(&core);
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        let body = crate::sessions::conversation_lost_decision(&lost);
                        if let Err(e) = core.post_json("/decisions", &body).await {
                            tracing::warn!(session = %lost.session, error = %e, "could not raise the lost-conversation Inbox item");
                        }
                    });
                }
            }));
    }
    // GH #1459: a session pod ended at its deadline raises an Inbox item.
    if let Some(core) = state.vogt_core.clone() {
        state
            .sessions
            .set_deadline_ended_sink(Arc::new(move |ended: crate::sessions::DeadlineEnded| {
                let core = Arc::clone(&core);
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        let body = crate::sessions::deadline_ended_decision(&ended);
                        if let Err(e) = core.post_json("/decisions", &body).await {
                            tracing::warn!(session = %ended.session, error = %e, "could not raise the deadline-end Inbox item");
                        }
                    });
                }
            }));
    }
    // Background task: turn the drift among those republished events into a
    // push. Reads the bus, never the core — see the watcher's own
    // comment for what that costs across a restart, which is a decision
    // rather than an oversight.
    push_api::spawn_vogt_drift_watcher(Arc::clone(state));
    state.agent_tasks.spawn_scheduler(&state.boot_tasks);
    state
        .agent_tasks
        .spawn_run_watcher(state.bus.clone(), &state.boot_tasks);
    // Background task: subscribe to the same bus and start runs from matching
    // core-state events. The follower above is what puts vogt-core's
    // events on this bus; this watcher turns the ones a task listens for into
    // runs, bound and audited, capped per task and without a retry storm.
    state
        .agent_tasks
        .spawn_trigger_watcher(state.bus.clone(), &state.boot_tasks);
    // Background task: enforce the assistant log's retention horizon on a
    // schedule, so the horizon is a configured maximum rather than
    // whatever the last caller passed.
    spawn_assistant_log_retention_sweeper(Arc::clone(state));
    // Background task: enforce the session-history retention horizon on the same
    // daily schedule, so `history.db` and the raw `session-logs/` cannot
    // grow without bound. A no-op when history is disabled or the horizon is 0.
    spawn_history_retention_sweeper(Arc::clone(state));
    crate::worktree_sweep::spawn_nightly_sweep(Arc::clone(state));
    crate::graft_token_sweep::spawn_sweep(Arc::clone(state));
    // Background task: bound what stopped sessions keep in memory (WI-4290).
    spawn_stopped_session_reaper(Arc::clone(state));
    crate::hibernate_policy::spawn_watcher(Arc::clone(state));
    crate::autopilot::spawn_watcher(Arc::clone(state));
    crate::oversight_wake::spawn_watcher(Arc::clone(state));
    crate::budget::spawn_watcher(Arc::clone(state));
    crate::resources::spawn_sampler(Arc::clone(state));
    if !state.config.economics_tick.is_zero() {
        let home = state.config.economics_home.clone().unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
        });
        crate::economics::spawn_economics_tailer(
            Arc::clone(state),
            home,
            state.config.economics_tick,
        );
    }
    crate::hibernate_policy::spawn_boot_wake(Arc::clone(state));
}

fn public_routes() -> Router<Arc<AppState>> {
    // Public: /healthz, /api/config, /api/push/public-key. None reveal secrets.
    Router::new()
        .route("/healthz", get(api::healthz))
        .route("/readyz", get(api::readyz))
        .route("/api/config", get(gui_handlers::public_config))
        .route("/api/push/public-key", get(push_api::public_key))
}

fn api_routes(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/sessions",
            get(api::list_sessions).post(api::create_session),
        )
        .route("/api/session-templates", get(api::list_session_templates))
        // Literal paths before `/{id}`, or axum captures "changes" and
        // "wait-any" as session ids.
        .route("/api/sessions/changes", get(api::session_changes))
        .route("/api/workspaces", get(crate::workspaces::list_workspaces))
        .route(
            "/api/workspaces/clean",
            post(crate::workspace_clean::clean_workspace),
        )
        .route("/api/sessions/wait-any", get(api::session_wait_any))
        .route(
            "/api/sessions/{id}",
            get(api::get_session)
                .patch(api::rename_session)
                .delete(api::delete_session),
        )
        .route("/api/sessions/sweep", get(api::sweep_sessions))
        .route("/api/sessions/{id}/screen", get(api::get_session_screen))
        // Session-scoped Files (WI-4867): the session's own cwd on a host,
        // its agent's `/work` over the pod stream.
        .route(
            "/api/sessions/{id}/files",
            get(session_files::read_file)
                .put(session_files::write_file)
                .layer(DefaultBodyLimit::max(JSON_WRITE_BODY_LIMIT)),
        )
        .route(
            "/api/sessions/{id}/files/upload",
            put(session_files::upload_file),
        )
        .route("/api/sessions/{id}/files/op", post(session_files::operate))
        .route(
            "/api/sessions/{id}/files/download",
            get(session_files::download_file),
        )
        .route("/api/sessions/{id}/dir", get(session_files::list_dir))
        .route("/api/sessions/{id}/tree", get(session_files::tree))
        .route("/api/sessions/{id}/replies", get(api::get_session_replies))
        .route("/api/sessions/{id}/kill", post(api::kill_session))
        .route("/api/sessions/{id}/input", post(api::session_input))
        .route("/api/sessions/{id}/wait", get(api::wait_session))
        .route("/api/sessions/{id}/blocked", post(api::set_session_blocked))
        .route("/api/sessions/{id}/answer", post(api::answer_session))
        .route("/api/sessions/{id}/hibernate", post(api::hibernate_session))
        // The hibernation watcher's caps, changeable live (WI-4457). The PUT
        // needs `sessions`, since it decides which sessions go to sleep.
        .route(
            "/api/hibernation/policy",
            get(crate::hibernate_policy::get_policy).put(crate::hibernate_policy::put_policy),
        )
        // Where sessions may be placed and what they may ask for (WI-5002).
        // Anyone with `sessions` reads it; only a person changes it.
        .route(
            "/api/pod-placement/policy",
            get(crate::pod_placement::get_policy).put(crate::pod_placement::put_policy),
        )
        .route("/api/sessions/{id}/wake", post(api::wake_session))
        .route(
            "/api/sessions/{id}/keep-awake",
            post(api::keep_session_awake),
        )
        .route("/api/sessions/{id}/role", post(api::set_session_role))
        .route(
            "/api/sessions/{id}/work-item",
            post(api::set_session_work_item),
        )
        .route(
            "/api/sessions/{id}/grants",
            get(api::list_session_grants).post(api::apply_session_grant),
        )
        .route(
            "/api/sessions/{id}/grant-check",
            get(api::check_session_grant),
        )
        .route(
            "/api/sessions/{id}/grants/{grant_id}",
            axum::routing::delete(api::revoke_session_grant),
        )
        .route(
            "/api/sessions/{id}/conversation",
            post(api::report_session_conversation),
        )
        // Quick chats (WI-1097). All need `sessions`; they 404 when off.
        .route("/api/chats", get(chat_api::list).post(chat_api::create))
        .route("/api/chats/{id}", get(chat_api::get))
        .route("/api/chats/{id}/messages", post(chat_api::send))
        .route(
            "/api/chats/{id}/approvals/{approval_id}",
            post(chat_api::decide),
        )
        .route("/api/chats/{id}/model", post(chat_api::set_model))
        .route("/api/chats/{id}/interrupt", post(chat_api::interrupt))
        .route("/api/chats/{id}/archive", post(chat_api::archive))
        .route("/api/chats/{id}/promote", post(chat_api::promote))
        .route("/api/chats/{id}/events", get(chat_api::events))
        .route("/api/assistant/message", post(assistant_api::message))
        .route(
            "/api/assistant/actions/{id}",
            post(assistant_api::resolve_action).patch(assistant_api::replace_reason),
        )
        .route("/api/assistant/history", get(assistant_api::history))
        .route("/api/assistant/log", get(assistant_api::log))
        .route("/api/assistant/reset", post(assistant_api::reset))
        // Server-side speech. Both POST under `/api/assistant`, so the
        // `starts_with("/api/assistant") && != GET ⇒ Assistant` rule in
        // `auth::required_capability` already gates them behind the `assistant`
        // capability; they 404 per half when unconfigured.
        .route("/api/assistant/stt", post(assistant_speech::stt))
        .route("/api/assistant/tts", post(assistant_speech::tts))
        // The PWA's own diagnostics, onto this log stream (client_diag.rs).
        .route("/api/client-log", post(client_diag::ingest))
        // Stored terminal traces from "Send diagnostics" (WI-4950).
        .route(
            "/api/client-diag",
            post(client_diag::submit)
                .layer(DefaultBodyLimit::max(client_diag::MAX_TRACE_BODY_BYTES)),
        )
        .route("/api/sessions/{id}/client-diag", get(client_diag::list))
        .route("/api/events", get(api::events_stream))
        .route("/api/auth/check", get(api::auth_check))
        .route("/api/status", get(api::operational_status))
        // Runtime-pinned agent CLIs: what is active, and the installer
        // reached from a running pod. The POST needs `agent-clis-write`.
        .route("/api/agent-clis", get(agent_clis::list))
        .route("/api/agent-clis/{tool}", post(agent_clis::update))
        .route(
            "/api/llm-providers",
            get(api::llm_providers).post(api::llm_provider_set),
        )
        .route("/api/llm-providers/remove", post(api::llm_provider_remove))
        .route("/api/agent-auth/manifest", get(api::agent_auth_manifest))
        .route(
            "/api/agent-auth/manifest/check",
            post(api::agent_auth_policy_check),
        )
        .route(
            "/api/files",
            get(files::read_file)
                .put(files::write_file)
                // The JSON write buffers the whole body; raise the 2 MiB
                // default enough to cover an editor save of the largest
                // readable file. This route is for edits and small writes —
                // large uploads take the streaming route below.
                .layer(DefaultBodyLimit::max(JSON_WRITE_BODY_LIMIT)),
        )
        // Streaming upload. The raw request body is spooled straight to disk,
        // so it never buffers in memory and needs no body-limit layer (the
        // `Body` extractor ignores `DefaultBodyLimit`); the handler caps size
        // itself. This is the path the file browser's "upload" uses.
        .route("/api/files/upload", put(files::upload_file))
        .route("/api/files/op", post(files::operate))
        .route("/api/files/download", get(files::download_file))
        .route("/api/dir", get(files::list_dir))
        .route("/api/tree", get(files::tree))
        .route("/api/search", get(files::search))
        .route("/api/search/files", get(files::search_files))
        .route("/api/git/status", get(git::status))
        .route("/api/git/diff", get(git::diff))
        .route("/api/git/log", get(git::log))
        .route("/api/git/branch", get(git::branch))
        .route("/api/git/op", post(git::operate))
        .route("/api/gui/launch", post(gui_handlers::launch))
        .route("/api/gui/processes", get(gui_handlers::processes))
        .route("/api/gui/kill", post(gui_handlers::kill_proc))
        .route(
            "/api/agent-tasks",
            get(agent_tasks::list).post(agent_tasks::create),
        )
        .route(
            "/api/agent-tasks/{id}",
            get(agent_tasks::get)
                .patch(agent_tasks::update)
                .delete(agent_tasks::delete),
        )
        .route("/api/agent-tasks/{id}/pause", post(agent_tasks::pause))
        .route("/api/agent-tasks/{id}/resume", post(agent_tasks::resume))
        .route("/api/agent-tasks/{id}/run", post(agent_tasks::run_now))
        .route("/api/agent-tasks/{id}/steer", post(agent_tasks::steer))
        .route(
            "/api/agent-tasks/{id}/gates/{gate_id}/answer",
            post(agent_tasks::answer_gate),
        )
        .route(
            "/api/agent-tasks/artifacts/cleanup",
            post(agent_tasks::cleanup_prompt_artifacts),
        )
        .route("/api/push/subscribe", post(push_api::subscribe))
        .route("/api/push/update", post(push_api::update))
        .route("/api/push/unsubscribe", post(push_api::unsubscribe))
        .route("/api/push/list", get(push_api::list))
        .route("/api/push/test", post(push_api::test_dispatch))
        .route("/api/push/flush-digests", post(push_api::flush_digests))
        .route("/api/history/sessions", get(history_api::list_sessions))
        .route("/api/history/search", get(history_api::search_sessions))
        .route("/api/history/cleanup", post(history_api::cleanup_sessions))
        .route("/api/history/{id}/log", get(history_api::get_session_log))
        .route(
            "/api/history/{id}/download",
            get(history_api::download_session_log),
        )
        .route(
            "/api/history/{id}",
            get(history_api::get_session).delete(history_api::delete_session),
        )
        // Vogt's operations, reached through the front door. They
        // carry the same bearer gate as every other API route here, and the
        // proxy presents the caller's own credential to the core, so the
        // core sees exactly who acted.
        // Three routes for two shapes: a wildcard segment needs at least one
        // character, so `/api/vogt/` matches neither `/api/vogt` nor
        // `/api/vogt/{*path}` and would fall through to the PWA's catch-all.
        .route("/api/vogt", any(vogt_core::api))
        .route("/api/vogt/", any(vogt_core::api))
        .route("/api/vogt/{*path}", any(vogt_core::api))
        .layer(middleware::from_fn_with_state(
            Arc::clone(state),
            auth::require_bearer,
        ))
}

fn vogt_open_routes() -> Router<Arc<AppState>> {
    // MCP and the probes are deliberately outside that gate.
    //
    // `/mcp` carries a *core* token minted by `vogt token issue` and bound to
    // an actor; the core validates it, and re-checking it against the
    // engine's unrelated token list would refuse every legitimate agent.
    // The probes come first because the catch-all below would otherwise
    // answer them with index.html at 200 — which is what it once did.
    // Built from `PROBE_PATHS` so the router and the requirement cannot drift.
    let mut vogt_open_routes = Router::new();
    for path in vogt_core::PROBE_PATHS {
        vogt_open_routes = vogt_open_routes.route(path, get(vogt_core::probe));
    }
    // The first-run install surface is open for the same reason the
    // probes are: it exists precisely for a browser that holds no token yet.
    // The core self-gates — its bootstrap answers only while its token store
    // is empty — and the door forwards the caller's own headers untouched,
    // exactly as `/mcp` does. Written as literals rather than built from
    // `vogt_core::INSTALL_PATHS` because the PWA's source-scan test reads
    // this router's route strings; a test below pins the two against the
    // constant so they cannot drift.
    // The password login is open for the same reason: a browser that holds
    // no session yet is exactly its caller. The core checks the password,
    // throttles and audits; the door only carries the request.
    vogt_open_routes
        .route("/api/install/status", get(vogt_core::install))
        .route("/api/install/bootstrap", post(vogt_core::install))
        .route("/api/auth/login", post(vogt_core::login))
        .route("/mcp", any(vogt_core::mcp))
        .route("/mcp/", any(vogt_core::mcp))
        .route("/mcp/{*path}", any(vogt_core::mcp))
}

fn agent_routes(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    // The on-demand secret broker is outside the gate for the
    // same structural reason `/mcp` is: the caller is a *session*, which holds
    // no engine bearer (it is withheld on purpose) and presents its own
    // per-session broker token instead. Each handler authenticates that token,
    // rate-limits, checks the manifest and audits — the read side in
    // `secret_broker::fetch`, the write side (manifest-`writable` only) in
    // `secret_broker::store`. The engine bearer does not open either.
    Router::new()
        .route("/api/agent-auth/bootstrap", post(agent_stream::bootstrap))
        .route(
            "/api/agent-auth/sessions/{id}/agent",
            get(agent_stream::stream),
        )
        // The session pod's read-only workspace tree (WI-4127): the same
        // per-pod bootstrap credential, checked without consuming it because
        // the init container fetches before the session's bootstrap does.
        .route(
            crate::workspace_snapshot::WORKSPACE_ROUTE,
            get(crate::workspace_snapshot::workspace),
        )
        // A pod's salvage upload (WI-4132) and its project memory (WI-3371):
        // the same per-pod bootstrap credential the bundle uses.
        .route(
            crate::pod_salvage::SALVAGE_STORE_ROUTE,
            post(crate::pod_salvage::upload),
        )
        .route(
            "/api/agent-auth/store/bundle/memory",
            post(crate::pod_salvage::memory_upload),
        )
        // A pod opencode's assistant replies (WI-4291): the same per-pod
        // credential; the store they come from stays in the pod.
        .route(
            crate::opencode::REPLIES_ROUTE,
            post(crate::opencode::upload_pod_replies),
        )
        .with_state(Arc::clone(state))
}

fn broker_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(secret_broker::FETCH_ROUTE, post(secret_broker::fetch))
        .route(
            secret_broker::GITHUB_CHECK_ROUTE,
            post(secret_broker::github_check),
        )
        .route(secret_broker::STORE_ROUTE, post(secret_broker::store))
        .route(
            secret_broker::BUNDLE_STORE_ROUTE,
            post(secret_broker::store_bundle_file),
        )
        // The launch wrapper's report of its own stages (WI-927): the same
        // caller and the same per-session token as the broker.
        .route(crate::launch::REPORT_ROUTE, post(crate::launch::report))
        // An agent's report of the conversation it runs (WI-962): the same
        // caller and the same per-session token.
        .route(
            api::OWN_CONVERSATION_ROUTE,
            post(api::report_own_conversation),
        )
        // A session's own project-policy check (WI-1243): the same caller and
        // the same per-session token. The hook asks before a shell command.
        .route(api::POLICY_CHECK_ROUTE, post(api::policy_check))
        // A session's own approved grants (WI-973): the same caller and the
        // same per-session token.
        .route(secret_broker::GRANTS_ROUTE, get(secret_broker::own_grants))
        // A forge token for `git` from a `git:<host>` grant (WI-1331).
        .route(
            secret_broker::GIT_CREDENTIAL_ROUTE,
            get(secret_broker::git_credential),
        )
}

fn ws_routes() -> Router<Arc<AppState>> {
    // WS handles its own auth so query-param tokens work (browsers can't set
    // Authorization on a WebSocket handshake).
    Router::new()
        .route("/api/sessions/{id}/attach", get(ws::attach))
        // The live call authenticates on its first frame like attach, and
        // additionally requires the `assistant` capability (`call.rs`).
        .route("/api/assistant/call", get(crate::call::call))
}

fn api_fallback_routes() -> Router<Arc<AppState>> {
    // The `/api` namespace, owned to its leaves. `/mcp` already is, by
    // the proxy routes above; `/api` was not, because it is a
    // list of individual routes rather than a subtree, and every path that was
    // not on that list fell through to the SPA fallback and came back as
    // `200 text/html`. A caller probing for `/api/openapi.json` read that as
    // "the spec is here and my parser is broken".
    //
    // Registered last-resort rather than gated: a path that does not exist
    // does not exist for any credential, and answering 401 first would make
    // the caller go looking for a token to reach nothing. Static routes and
    // the `/api/vogt` subtree still win — this only catches what nothing else
    // claimed. `any` so a POST to a typo'd route is a 404 too, not a 405.
    Router::new()
        .route("/api", any(api_namespace_not_found))
        .route("/api/", any(api_namespace_not_found))
        .route("/api/{*path}", any(api_namespace_not_found))
}

fn asset_routes() -> Router<Arc<AppState>> {
    // Embedded PWA. The catch-all comes last so /healthz keeps priority, and
    // every machine namespace in `MACHINE_NAMESPACES` is owned above so this
    // can never claim a path under one. SPA-style fallback to index.html for
    // unknown paths is in `assets::not_found`.
    Router::new()
        .route("/", get(assets::root))
        .route("/{*path}", get(assets::asset_wild))
}

pub async fn router(cfg: Config) -> (Router, Arc<AppState>) {
    let state = build_state(cfg).await;
    spawn_background_tasks(&state);

    let cors = build_cors(&state.config.allowed_origins);

    let router = Router::new()
        .merge(public_routes())
        .merge(api_routes(&state))
        .merge(vogt_open_routes())
        .merge(agent_routes(&state))
        .merge(broker_routes())
        .merge(ws_routes())
        .merge(api_fallback_routes())
        .merge(asset_routes())
        // Every route above, timed by its template (WI-2697). A route layer
        // because only a routed request knows its `MatchedPath`.
        .route_layer(middleware::from_fn(crate::metrics::record_request))
        // Negotiate gzip for the PWA and finite API responses. tower-http's
        // default predicate excludes SSE, images, ranges, and responses that
        // already have Content-Encoding; upgrade responses remain untouched.
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        // Outermost, so every request gets an id and a line — including the
        // ones CORS refuses and the ones no route claims. It is also
        // where the id `vogt_core::forward` sends to the core is minted, so
        // the two halves of a proxied request share one identifier.
        .layer(middleware::from_fn(observability::access_log))
        .with_state(Arc::clone(&state));

    (router, state)
}

/// Enforce the assistant interaction log's retention horizon on a daily
/// schedule. Runs one sweep at startup and then every 24 hours, so a
/// long-running server never lets the log outgrow its configured maximum. A
/// no-op when the log could not be opened.
fn spawn_assistant_log_retention_sweeper(state: Arc<AppState>) {
    let Some(log) = state.assistant_log.clone() else {
        return;
    };
    let retention_days = state.config.assistant_log_retention_days;
    Arc::clone(&state.boot_tasks).spawn("assistant-log-retention", async move {
        loop {
            match log.cleanup(retention_days).await {
                Ok(removed) if removed > 0 => tracing::info!(
                    removed,
                    retention_days,
                    "assistant interaction log retention sweep"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!("assistant log retention sweep failed: {e}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
        }
    });
}

/// Enforce the session-history retention horizon on a daily schedule,
/// mirroring the assistant-log sweeper: one sweep at startup and then every 24
/// hours. A no-op when history is disabled, and when the horizon is `0` — the
/// documented "keep forever" — so the sweep never deletes everything by
/// treating 0 days as "older than now".
fn spawn_history_retention_sweeper(state: Arc<AppState>) {
    let Some(history) = state.history.clone() else {
        return;
    };
    let retention_days = state.config.history_retention_days;
    if retention_days == 0 {
        return;
    }
    Arc::clone(&state.boot_tasks).spawn("history-retention", async move {
        loop {
            match history.cleanup_old_sessions(retention_days).await {
                Ok(removed) if removed > 0 => {
                    tracing::info!(removed, retention_days, "session history retention sweep")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("session history retention sweep failed: {e}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
        }
    });
}

/// Shed and forget stopped sessions on a one-minute tick (WI-4290; see
/// `SessionRegistry::reap_stopped`). The tick only bounds how late a shed
/// runs; the ages are measured from each session's exit.
fn spawn_stopped_session_reaper(state: Arc<AppState>) {
    let sessions = Arc::clone(&state.sessions);
    Arc::clone(&state.boot_tasks).spawn("stopped-reaper", async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let reaped = sessions.reap_stopped(time::OffsetDateTime::now_utc());
            if reaped != crate::sessions::Reaped::default() {
                release_freed_heap();
                tracing::info!(
                    shed = reaped.shed,
                    evicted = reaped.evicted,
                    remaining = sessions.len(),
                    "stopped-session reaper"
                );
            }
        }
    });
}

/// Hand the heap pages a reap freed back to the kernel. glibc malloc keeps
/// freed memory in its arenas, so without this a shed or an eviction shows
/// in RSS only as far as whole top-of-heap chunks happen to come free: in a
/// 32-session measurement (WI-4290) shedding alone returned about 50 MiB of
/// 437, and shedding then `malloc_trim(0)` about 250 MiB. Runs at most once
/// a reaper tick, and only after a pass that freed something.
fn release_freed_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` takes no pointers and only returns free pages
    // the allocator owns; it is safe to call from any thread at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The engine's ordinary error body, at 404, for a path under `/api` that no
/// route claimed. Deliberately the same shape every other failure here uses —
/// a client that already parses `{"error": ...}` needs nothing new to read it.
async fn api_namespace_not_found() -> crate::error::ApiError {
    crate::error::ApiError::NotFound
}

fn build_cors(origins: &[String]) -> CorsLayer {
    let parsed: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    let layer = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT])
        .allow_credentials(false)
        .max_age(std::time::Duration::from_secs(600));
    if parsed.is_empty() {
        // No origins configured = same-origin only. Don't emit Access-Control-*.
        layer
    } else {
        layer.allow_origin(parsed)
    }
}

pub async fn serve_forever(cfg: Config) -> std::io::Result<()> {
    let bind = cfg.bind;
    let metrics_bind = cfg.metrics_bind;
    let (router, state) = router(cfg).await;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(addr = %bind, "vogt-engine listening");
    if let Some(addr) = metrics_bind {
        crate::metrics::spawn_listener(addr);
    }
    // Only a serving engine settles pods against sessions: a router built for
    // a test must never reach for whatever cluster the host's kubeconfig names.
    // Take back the pods the previous process left running before the
    // reconciler starts reporting pods it cannot place.
    // A malformed pod setting is a startup error, like every other setting the
    // engine reads from the environment; skipping the readopt would also leave
    // the previous process's pods running with nothing adopting them.
    state.sessions.pod_config().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("config error: {e}"),
        )
    })?;
    state.sessions.readopt_pods().await;
    state.sessions.start_pod_reconciler();
    // Graceful shutdown: the engine had no shutdown path, so every
    // redeploy SIGKILLed the PTYs and nothing was archived. Kubernetes/compose
    // send SIGTERM with a grace window before the KILL; we use it to drain every
    // live session into history first, then let axum finish in-flight requests.
    let drain_state = Arc::clone(&state);
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("shutdown signal received; hibernating and draining live sessions");
            // Hibernate first: a redeploy then leaves every agent session
            // listed and wakeable (WI-912). What cannot be hibernated is
            // archived to history as before.
            drain_state.sessions.hibernate_for_shutdown().await;
            drain_state.sessions.drain_to_history().await;
            drain_state
                .boot_tasks
                .shutdown(std::time::Duration::from_secs(5))
                .await;
            // The last turns' economics are queued, not yet written: flush
            // them before the process goes (WI-2703).
            if let Some(history) = drain_state.history.as_ref() {
                history.flush_economics().await;
            }
        })
        .await
}

/// Resolve when the process is asked to terminate: SIGTERM (the redeploy
/// signal on Kubernetes/compose) or SIGINT/Ctrl-C. On the off chance the
/// SIGTERM handler cannot be installed, fall back to Ctrl-C alone rather than
/// losing the shutdown hook entirely.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("failed to install SIGTERM handler: {e}");
                ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await;
    }
}

#[cfg(test)]
mod tests {
    /// The install routes above are literals so the PWA's source-scan test
    /// can read them out of the router; this pins them to the constant the
    /// rest of the code names, so neither can move without the other.
    #[test]
    fn the_install_route_literals_match_the_constant() {
        let source = include_str!("app.rs");
        for path in crate::vogt_core::INSTALL_PATHS {
            assert!(
                source.contains(&format!("\"{path}\"")),
                "{path} is in INSTALL_PATHS but not registered as a route literal"
            );
        }
    }
}
