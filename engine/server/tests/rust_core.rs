//! The front door against a real `vogt-core` process.
//!
//! `vogt_core.rs` proves the wire against a stand-in. This file proves the
//! same door against the binary the stack runs: bearer resolution through
//! `GET /api/vogt/auth/whoami`, a proxied read, the MCP proxy, the event
//! follower on the stack secret, and an outage that is 503 rather than 401.
//! The binary is the debug build of `vogt-core` in this workspace's target
//! directory (`CARGO_TARGET_DIR` when set, otherwise `engine/target`). A tree
//! that has not built it fails these tests; a silent skip would let CI pass
//! without running them.

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use serde_json::Value;
use vogt_engine_server::{app::router, Config};

const SECRET: &str = "core-token-abcdef1234567890";

struct Core {
    child: Child,
    url: String,
    _dir: tempfile::TempDir,
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> PathBuf {
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target"));
    let path = target.join("debug/vogt-core");
    assert!(
        path.is_file(),
        "vogt-core debug binary is missing at {}; build it with `cargo build -p vogt-core` before these tests",
        path.display()
    );
    path
}

/// Run `vogt-core init` on a fresh data dir and return it.
fn init_core() -> tempfile::TempDir {
    let bin = binary();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("core-token"), SECRET).unwrap();
    let mut child = Command::new(&bin)
        .arg("init")
        .arg("--data-dir")
        .arg(dir.path())
        .env(
            "VOGT_BOOTSTRAP_CORE_TOKEN_FILE",
            dir.path().join("core-token"),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    // Init's stderr is the only account of why the core did not come up.
    // Swallowing it turns "the core never started" into an empty tool list
    // several assertions later.
    let stderr = child
        .stderr
        .take()
        .map(|mut pipe| {
            let mut buf = String::new();
            let _ = std::io::Read::read_to_string(&mut pipe, &mut buf);
            buf
        })
        .unwrap_or_default();
    assert!(
        status.success(),
        "vogt-core init failed: {status}\n{stderr}"
    );
    dir
}

/// How long a live `vogt-core serve` may take to answer `/health/ready`.
///
/// Generous on purpose (WI-4173): on a loaded runner a debug core spawned
/// alongside eight others has taken more than ten seconds to come up. The
/// wait costs nothing when the core is quick, because readiness is polled
/// every 50 ms, and a core that dies is reported at once, not at the
/// deadline, because the child is checked on every poll.
const READY_DEADLINE: Duration = Duration::from_secs(120);

/// How many fresh ports to try when `serve` exits before it is ready.
///
/// The core announces the port it was given, not the one the kernel chose,
/// so the test picks a free port by binding and releasing it. Another test
/// in this binary can take that port before the core binds it; the core
/// then exits. That is a lost race, not a broken core, so it gets a new
/// port. A core that keeps exiting fails with its own stderr.
const SERVE_ATTEMPTS: usize = 5;

/// Init a core, serve it on a free port and wait until it is ready.
async fn start_core() -> Core {
    let dir = init_core();
    let mut last_exit = String::new();
    for _ in 0..SERVE_ATTEMPTS {
        match serve_core(dir.path()).await {
            Ok((child, url)) => {
                return Core {
                    child,
                    url,
                    _dir: dir,
                }
            }
            Err(exit) => last_exit = exit,
        }
    }
    panic!(
        "vogt-core serve exited before it was ready on {SERVE_ATTEMPTS} ports; last: {last_exit}"
    );
}

/// Spawn `serve` and wait for `/health/ready`. `Err` carries the exit status
/// and stderr of a child that exited first; a child that is alive but not
/// ready by `READY_DEADLINE` panics.
async fn serve_core(dir: &std::path::Path) -> Result<(Child, String), String> {
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    // stderr goes to a file, not a pipe: nothing drains a pipe while the
    // core runs, and a full pipe would block it.
    let log = dir.join(format!("serve-{port}.log"));
    let mut child = Command::new(binary())
        .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
        .arg("--data-dir")
        .arg(dir)
        .env("VOGT_BOOTSTRAP_CORE_TOKEN_FILE", dir.join("core-token"))
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let started = Instant::now();
    loop {
        if client
            .get(format!("{url}/health/ready"))
            .send()
            .await
            .map(|response| response.status().is_success())
            .unwrap_or(false)
        {
            return Ok((child, url));
        }
        if let Some(status) = child.try_wait().unwrap() {
            let stderr = std::fs::read_to_string(&log).unwrap_or_default();
            return Err(format!("{status} on {url}\n{stderr}"));
        }
        if started.elapsed() > READY_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            let stderr = std::fs::read_to_string(&log).unwrap_or_default();
            panic!("vogt-core never became ready at {url} within {READY_DEADLINE:?}\n{stderr}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn base_config() -> Config {
    Config {
        pod_backends_enabled: false,
        host_placement: Default::default(),
        session_default_backend: "local".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        token: Some(SECRET.into()),
        token_mutating_request_limit_per_minute: 600,
        scrollback_bytes: 64 * 1024,
        default_shell: "/bin/bash".to_string(),
        default_cwd: std::env::temp_dir(),
        activity_idle_after_ms: 200,
        idle_stall_after_ms: 10 * 60 * 1_000,
        workspace_root: std::env::temp_dir(),
        gui_stream_url: None,
        gui_stream_verified: false,
        ws_query_token_allowed: false,
        ws_ping_interval: std::time::Duration::from_secs(20),
        push_allow_insecure_endpoints: false,
        state_dir: tempfile::tempdir().unwrap().keep(),
        fcm_service_account_json: None,
        vapid_subject: "mailto:test@example.invalid".to_string(),
        allowed_origins: vec![],
        auto_agent_auth: false,
        agent_auth_helper: "/usr/local/bin/vogt-agent-auth".into(),
        codex_session_id: false,
        codex_approval_policy: "never".to_string(),
        codex_transcript_root: None,
        agent_auth_secrets: vec![],
        agent_auth_secrets_file: None,
        llm_providers_file: None,
        llm_model_allowlist: vec![],
        agent_grant_projects: vec![],
        agent_grant_write_projects: None,
        session_templates: vec![],
        assistant_api_key: None,
        assistant_base_url: "https://api.example.com/v1".into(),
        assistant_model: "gpt-5.4-mini".into(),
        assistant_max_tool_calls: 8,
        assistant_starts_per_hour: 3,
        assistant_allow_claude_proxy: false,
        assistant_reasoning_effort: None,
        assistant_profiles: vec![],
        assistant_default_profile: None,
        assistant_log_retention_days: 30,
        history_retention_days: 30,
        history_live_scan_bytes: 256 * 1024,
        assistant_stt_base_urls: vec![],
        assistant_stt_api_key: None,
        assistant_stt_model: "whisper-1".into(),
        assistant_stt_language: "en".into(),
        assistant_tts_base_urls: vec![],
        assistant_tts_api_key: None,
        assistant_tts_model: "tts-1".into(),
        assistant_tts_voice: "alloy".into(),
        assistant_tts_format: "mp3".into(),
        assistant_speech_attempt_timeout_ms: 30_000,
        public_url: None,
        agent_auth_public_url: None,
        pod: Default::default(),
        pod_salvage: Default::default(),
        graft: vogt_engine_server::graft_provider::GraftSettings::from_lookup(|_| None),
        workspace_size_ttl: std::time::Duration::from_secs(60),
        escalation_ladder: Default::default(),
        cadastre_mcp_url: None,
        vogt_prod_mcp_url: None,
        lane: None,
        allow_dev_prod_bridge: false,
        crw_mcp_url: None,
        vogt_core_url: None,
        vogt_import_root: None,
        vogt_engine_state_dir: None,
        vogt_core_token: None,
        agent_clis: vogt_engine_server::agent_clis::AgentCliPaths::default(),
        hibernation: vogt_engine_server::hibernate_policy::Policy::default(),
        session_list_retain_after: None,
        stopped_sessions: Default::default(),
        assistant_call: vogt_engine_server::call::CallPolicy::default(),
        autopilot: vogt_engine_server::autopilot::Policy::default(),
        oversight_wake: vogt_engine_server::oversight_wake::Policy::default(),
        oversight_rotate: vogt_engine_server::oversight_rotate::RotationPolicy::default(),
        first_turn: vogt_engine_server::first_turn::Policy::default(),
        budget: vogt_engine_server::budget::Policy::default(),
        agent_onboarding: vogt_engine_server::claude_config::Onboarding::default(),
        session_rss_warn_bytes: None,
        worktree_clean_on_hibernate: false,
        worktree_clean_on_stop: false,
        worktree_remove_on_stop: false,
        disk_warn_percent: 85,
        scratch_prune_bytes: 2 << 30,
        min_free_percent: 0,
        shared_cargo_target_dir: None,
        shared_cargo_target_max_bytes: 40 << 30,
        metrics_bind: None,
        chat: Default::default(),
        economics_tick: std::time::Duration::ZERO,
        compaction_loop_threshold: 0,
        economics_home: None,
    }
}

fn config_against(core_url: &str) -> Config {
    let mut cfg = base_config();
    // No break-glass token: the only credential is the stack secret the Rust
    // core adopted at init, so resolution has to go through whoami.
    cfg.token = None;
    cfg.vogt_core_url = Some(core_url.to_string());
    cfg.vogt_core_token = Some(SECRET.into());
    cfg
}

async fn boot_door(cfg: Config) -> String {
    let (router, _state) = router(cfg).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn bearer() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {SECRET}").parse().unwrap(),
    );
    headers
}

#[tokio::test]
async fn the_front_door_resolves_the_stack_secret_through_the_rust_core() {
    let core = start_core().await;
    let door = boot_door(config_against(&core.url)).await;
    let client = reqwest::Client::new();

    // The engine asks the core who the bearer is. The adopted stack secret
    // is the engine's own actor, not a rejection and not an outage.
    let who = client
        .get(format!("{door}/api/vogt/auth/whoami"))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(who.status(), StatusCode::OK);
    let body: Value = who.json().await.unwrap();
    assert_eq!(body["identity_ref"], "agent:vogt-engine", "{body}");

    // A proxied read reaches the Rust core under the core's own prefix.
    let status = client
        .get(format!("{door}/api/vogt/status"))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK, "{status:?}");
    let body: Value = status.json().await.unwrap();
    assert!(
        body.get("data_dir").is_some() || body.get("principal").is_some(),
        "{body}"
    );
}

#[tokio::test]
async fn the_followers_cursor_sees_a_write_made_after_it_started() {
    // The follower's own client and cursor logic, against the Rust feed: the
    // cursor starts at the head, a write lands while the follower is running,
    // and the next poll from the cursor returns that write and moves it on.
    let core = start_core().await;
    let follower = vogt_engine_server::vogt_core::VogtCore::from_config(&config_against(&core.url))
        .expect("the follower has a core client");
    let (_, mut cursor) = follower.events_after(0, 1).await.expect("head poll");

    let status = Command::new(binary())
        .arg("--data-dir")
        .arg(core._dir.path())
        .args([
            "project",
            "register",
            "--name",
            "Follower Probe",
            "--root-path",
            "/srv/follower-probe",
            "--reason",
            "follower test",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .unwrap();
    assert!(status.success(), "the write must succeed: {status}");

    let (events, next) = follower
        .events_after(cursor, 50)
        .await
        .expect("poll from the cursor");
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .collect();
    assert!(
        kinds.contains(&"project.registered"),
        "the follower must see the write: {kinds:?}"
    );
    assert!(next > cursor, "the cursor moves past the write");
    cursor = next;
    // Nothing new: the cursor is returned unchanged, so a poller never rewinds.
    let (empty, again) = follower.events_after(cursor, 50).await.expect("idle poll");
    assert!(empty.is_empty(), "an idle poll is empty: {empty:?}");
    assert_eq!(again, cursor);
}

#[tokio::test]
async fn a_dead_rust_core_is_an_outage_not_a_rejected_credential() {
    let core = start_core().await;
    let door = boot_door(config_against(&core.url)).await;
    // Kill it after the door has resolved it once, so the cache is warm and
    // the next miss is an outage of a core that was real.
    drop(core);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{door}/api/vogt/status"))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_dead_rust_core_refuses_whoami_as_an_outage() {
    // Bearer resolution is not a proxy. A core that cannot be asked is 503,
    // never 401: a restart must not look like a bad credential.
    let core = start_core().await;
    let door = boot_door(config_against(&core.url)).await;
    drop(core);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let client = reqwest::Client::new();
    // `/api/vogt/*` is a proxy, and a dead core behind it is 502. Bearer
    // resolution is the other path: an engine route asks whoami first, and
    // an outage there is 503, never 401. A fresh bearer, so the cache from
    // the ready probe cannot answer for it.
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {SECRET}-unseen").parse().unwrap(),
    );
    let response = client
        .get(format!("{door}/api/sessions"))
        .headers(headers)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A pass-through between the door and the core that reports when the
/// event follower has made a page read of the feed.
///
/// The follower finds the head with `limit=1` reads and then polls pages
/// with a larger limit, so the first page read means the head is fixed and
/// a later write is past it. Returns the relay's URL and a flag that turns
/// true after that read has been answered.
async fn recording_relay(core: String) -> (String, tokio::sync::watch::Receiver<bool>) {
    use axum::{body::Body, extract::Request, response::Response};
    let (drained, seen) = tokio::sync::watch::channel(false);
    let drained = std::sync::Arc::new(drained);
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |request: Request| {
        let core = core.clone();
        let client = client.clone();
        let drained = std::sync::Arc::clone(&drained);
        async move {
            let (parts, body) = request.into_parts();
            let path = parts
                .uri
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_default();
            let page_read = parts.uri.path().ends_with("/events")
                && parts.uri.query().is_some_and(|query| {
                    query
                        .split('&')
                        .any(|pair| pair.starts_with("limit=") && pair != "limit=1")
                });
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut outbound = client.request(parts.method, format!("{core}{path}"));
            for (name, value) in parts.headers.iter() {
                if name != axum::http::header::HOST {
                    outbound = outbound.header(name, value);
                }
            }
            let Ok(answer) = outbound.body(body).send().await else {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::empty())
                    .unwrap();
            };
            let mut response = Response::builder().status(answer.status());
            for (name, value) in answer.headers().iter() {
                if name != axum::http::header::TRANSFER_ENCODING
                    && name != axum::http::header::CONTENT_LENGTH
                {
                    response = response.header(name, value);
                }
            }
            let ok = answer.status().is_success();
            let bytes = answer.bytes().await.unwrap_or_default();
            if page_read && ok {
                drained.send_replace(true);
            }
            response.body(Body::from(bytes)).unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn the_sse_stream_carries_a_core_write_made_after_the_door_started() {
    // The live half of the event path (WI-1075 deferred this to I1): the
    // follower reads the Rust core's feed with the stack secret, republishes
    // each change onto the bus, and a browser's `/api/events` stream gets it.
    let core = start_core().await;
    let (relay, mut drained) = recording_relay(core.url.clone()).await;
    let door = boot_door(config_against(&relay)).await;
    let client = reqwest::Client::new();
    let mut stream = client
        .get(format!("{door}/api/events"))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    // The follower takes the core's head first, with one-event reads. The
    // write has to land after that, or it becomes the head and the follower
    // never sees it. A fixed sleep guessed at that (WI-4173: it lost on a
    // loaded runner); the relay says when the follower has made its first
    // page read, which it only does once the head is fixed.
    tokio::time::timeout(READY_DEADLINE, drained.wait_for(|seen| *seen))
        .await
        .expect("the event follower never polled the core's feed")
        .unwrap();
    let status = Command::new(binary())
        .arg("--data-dir")
        .arg(core._dir.path())
        .args([
            "project",
            "register",
            "--name",
            "Stream Probe",
            "--root-path",
            "/srv/stream-probe",
            "--reason",
            "sse test",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .unwrap();
    assert!(status.success(), "the write must succeed: {status}");

    // The follower polls every five seconds, so the event is due within one
    // interval; the deadline leaves room for a slow CI runner.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = String::new();
    while !(seen.contains("vogt-changed") && seen.contains("project.registered")) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let chunk = tokio::time::timeout(remaining, stream.chunk())
            .await
            .unwrap_or_else(|_| {
                panic!("no vogt-changed/project.registered on /api/events within 60s; saw: {seen}")
            })
            .expect("the SSE read failed")
            .expect("the SSE stream ended");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

#[tokio::test]
async fn the_event_follower_reads_the_rust_core_with_the_stack_secret() {
    let core = start_core().await;
    let door = boot_door(config_against(&core.url)).await;
    let client = reqwest::Client::new();
    // The follower is the engine's own poll, not a browser request, so this
    // goes straight at the core with the stack secret the engine holds.
    let response = client
        .get(format!("{}/api/events?after=0&limit=10", core.url))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let body: Value = response.json().await.unwrap();
    let events = body["events"].as_array().expect("events array");
    assert!(
        events.iter().any(|event| event["kind"] == "token.adopted"),
        "the adoption event must be on the feed the follower reads: {body}"
    );
    // And the door still answers a proxied events read with the same secret.
    let proxied = client
        .get(format!("{door}/api/vogt/events?after=0&limit=10"))
        .headers(bearer())
        .send()
        .await
        .unwrap();
    assert_eq!(proxied.status(), StatusCode::OK, "{proxied:?}");
    let _ = door;
}

#[tokio::test]
async fn mcp_reaches_the_rust_core() {
    let core = start_core().await;
    let door = boot_door(config_against(&core.url)).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{door}/mcp"))
        .headers(bearer())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let text = response.text().await.unwrap();
    assert!(text.contains("vogt"), "{text}");
}

#[tokio::test]
async fn vogt_tools_lists_and_calls_the_real_rust_core() {
    // The assistant's tool client, pointed at a real vogt-core rather than
    // the stub in vogt_tools::stub. tools/list has to come back with the
    // curated reads, and a tools/call has to be answered by the core.
    let core = start_core().await;
    let mut cfg = config_against(&core.url);
    let tools = vogt_engine_server::vogt_tools::VogtTools::from_config(&cfg).expect("tools client");
    let _ = &mut cfg;
    let caller = vogt_engine_server::vogt_tools::Caller {
        token_name: "stack".into(),
        core_token: Some(SECRET.into()),
        person: false,
    };
    let listed = tools.tools_for(&caller).await;
    assert!(
        listed.iter().any(|tool| tool.mcp_name == "status"),
        "tools/list against the Rust core curated nothing: {listed:?}"
    );
    let (answer, is_error) = tools
        .call(SECRET, "status", &serde_json::json!({}))
        .await
        .expect("tools/call status");
    assert!(!is_error, "{answer}");
    assert!(
        answer.contains("data_dir") || answer.contains("principal"),
        "{answer}"
    );
}

#[test]
fn the_engine_image_builds_its_own_rust_core() {
    // The engine image carries vogt-core from its own `server-build` stage. It
    // no longer lifts a core from CORE_IMAGE or runs a uv venv, so neither a
    // Python interpreter nor a second published image can reach the shipped
    // image. The standalone Rust image (deploy/rust-core.Dockerfile) keeps its
    // install path: the `vogt` service in the overlays still runs it.
    let dockerfile = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../Dockerfile");
    let text = std::fs::read_to_string(&dockerfile).expect("engine Dockerfile");
    assert!(
        text.contains("-p vogt-engine-server -p vogt-core"),
        "engine/Dockerfile no longer builds vogt-core in server-build"
    );
    assert!(
        text.contains("COPY --from=server-build /usr/local/bin/vogt-core /usr/local/bin/vogt-core"),
        "engine/Dockerfile no longer copies vogt-core into the runtime image"
    );
    for retired in ["CORE_IMAGE", "UV_IMAGE", "AS core", "AS uv"] {
        assert!(
            !text.contains(retired),
            "engine/Dockerfile still refers to the retired {retired}"
        );
    }
    // The Python stage is back for the overlap: VOGT_CORE_IMPL defaults to
    // python, so the venv console scripts have to be in the image. A build
    // that drops them is the cutover, not the gate.
    assert!(
        text.contains("/opt/vogt/.venv"),
        "engine/Dockerfile no longer ships the Python venv the overlap needs"
    );
    let rust = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/rust-core.Dockerfile");
    let rust_text = std::fs::read_to_string(&rust).expect("rust core Dockerfile");
    assert!(
        rust_text.contains("/opt/vogt/.venv/bin/vogt"),
        "the Rust image no longer installs where the stack expects a core"
    );
}

/// What the stub model has been asked and what it will answer next.
#[derive(Default)]
struct Model {
    script: Vec<Value>,
    seen: Vec<Value>,
}

async fn model_chat(
    axum::extract::State(model): axum::extract::State<std::sync::Arc<std::sync::Mutex<Model>>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    let mut model = model.lock().unwrap();
    model.seen.push(body);
    let message = if model.script.is_empty() {
        serde_json::json!({"role": "assistant", "content": "script exhausted"})
    } else {
        model.script.remove(0)
    };
    axum::Json(serde_json::json!({"choices": [{"message": message}]}))
}

/// An OpenAI-compatible endpoint the assistant's turn talks to. Returns the
/// `/v1` base the config names.
async fn stub_model(model: std::sync::Arc<std::sync::Mutex<Model>>) -> String {
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(model_chat))
        .with_state(model);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn an_assistant_turn_reads_the_real_rust_core() {
    // The assistant's tool loop against a real vogt-core, not the stub core
    // the assistant's unit tests use. The model asks for `vogt_status`; the
    // answer that goes back to it must be the Rust core's own status.
    let core = start_core().await;
    let model = std::sync::Arc::new(std::sync::Mutex::new(Model {
        script: vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "vogt_status", "arguments": "{}"}
                }]
            }),
            serde_json::json!({"role": "assistant", "content": "the core answered"}),
        ],
        seen: vec![],
    }));
    let base = stub_model(std::sync::Arc::clone(&model)).await;
    let mut cfg = config_against(&core.url);
    // The assistant's routes need the `assistant` capability, which the stack
    // identity alone does not hold. The break-glass token has full capability
    // and lends the stack secret to the core, which is how the engine runs
    // its own assistant turns.
    cfg.token = Some(SECRET.into());
    cfg.assistant_api_key = Some("sk-test".into());
    cfg.assistant_base_url = base;
    cfg.assistant_model = "test-model".into();
    let door = boot_door(cfg).await;
    let client = reqwest::Client::new();
    let reply = client
        .post(format!("{door}/api/assistant/message"))
        .headers(bearer())
        .json(&serde_json::json!({"text": "what is the status"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let body: Value = reply.json().await.unwrap();
    assert!(body.to_string().contains("the core answered"), "{body}");

    // The second model request carries the tool result. It has to be the
    // real core's status, which names its data dir or principal.
    let model = model.lock().unwrap();
    assert_eq!(model.seen.len(), 2, "one tool round, then the answer");
    // The first request is what the door offered the model. An empty vogt_*
    // set means tools/list failed or curated nothing; the turn then answers
    // "unknown tool" and the assertion below only shows the symptom. Fail
    // here, naming the tools that were offered.
    let offered = model.seen[0].to_string();
    assert!(
        offered.contains("vogt_status"),
        "the model was not offered vogt_status; tools/list came back empty or was not curated: {offered}"
    );
    let tool_result = model.seen[1].to_string();
    assert!(
        tool_result.contains("data_dir") || tool_result.contains("principal"),
        "the tool result did not come from the core: {tool_result}"
    );
}
