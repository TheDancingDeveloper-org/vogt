//! `POST /api/client-log`: the client-diagnostics ingest is bounded and auth'd.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::json;
use vogt_engine_server::{app::router, Config};

const TEST_TOKEN: &str = "test-token-1234567890abcdef";

fn test_config() -> Config {
    Config {
        pod_backends_enabled: false,
        host_placement: Default::default(),
        session_default_backend: "local".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        token: Some(TEST_TOKEN.into()),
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
        assistant_tts_model: "tts-1-hd".into(),
        assistant_tts_voice: "nova".into(),
        assistant_tts_format: "mp3".into(),
        assistant_speech_attempt_timeout_ms: 300,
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

async fn boot(cfg: Config) -> String {
    let (router, _state) = router(cfg).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    format!("http://{addr}")
}

fn auth_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {TEST_TOKEN}").parse().unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

#[tokio::test]
async fn client_log_accepts_a_bounded_batch() {
    let base = boot(test_config()).await;
    let res = auth_client()
        .post(format!("{base}/api/client-log"))
        .json(&json!({ "events": [
            { "t": 1, "event": "tts.blob", "fields": { "type": "audio/wav", "size": 1234 } },
            { "t": 2, "event": "tts.play.rejected", "fields": { "name": "NotSupportedError" } }
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn client_log_rejects_an_oversized_batch_and_bad_names() {
    let base = boot(test_config()).await;
    let client = auth_client();
    let too_many: Vec<_> = (0..65)
        .map(|i| json!({ "t": i, "event": "e", "fields": {} }))
        .collect();
    let res = client
        .post(format!("{base}/api/client-log"))
        .json(&json!({ "events": too_many }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = client
        .post(format!("{base}/api/client-log"))
        .json(&json!({ "events": [{ "t": 1, "event": "not a name", "fields": {} }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = client
        .post(format!("{base}/api/client-log"))
        .json(&json!({ "events": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn client_log_requires_a_token() {
    let base = boot(test_config()).await;
    let res = reqwest::Client::new()
        .post(format!("{base}/api/client-log"))
        .json(&json!({ "events": [{ "t": 1, "event": "x", "fields": {} }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

const SESSION: &str = "00000000-0000-0000-0000-000000000001";

fn trace(n: usize) -> serde_json::Value {
    let events: Vec<_> = (0..n)
        .map(|i| json!({ "t": 1000 + i, "k": "ws", "v": 64 }))
        .collect();
    json!({
        "session": SESSION, "note": "typing lags", "started": 1000, "sent": 2000,
        "events": events, "facts": { "dpr": 2 }
    })
}

#[tokio::test]
async fn client_diag_stores_a_trace_and_reads_it_back() {
    let base = boot(test_config()).await;
    let client = auth_client();
    let res = client
        .post(format!("{base}/api/client-diag"))
        .json(&trace(5))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let body: serde_json::Value = client
        .get(format!("{base}/api/sessions/{SESSION}/client-diag"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let traces = body["traces"].as_array().unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0]["trace"]["note"], "typing lags");
    assert_eq!(traces[0]["trace"]["events"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn client_diag_caps_traces_per_session_and_rejects_bad_input() {
    let base = boot(test_config()).await;
    let client = auth_client();
    for _ in 0..12 {
        let res = client
            .post(format!("{base}/api/client-diag"))
            .json(&trace(1))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let body: serde_json::Value = client
        .get(format!(
            "{base}/api/sessions/{SESSION}/client-diag?limit=50"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["traces"].as_array().unwrap().len(), 10);

    let mut bad = trace(1);
    bad["session"] = json!("../../etc");
    let res = client
        .post(format!("{base}/api/client-diag"))
        .json(&bad)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = client
        .post(format!("{base}/api/client-diag"))
        .json(&trace(4001))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = reqwest::Client::new()
        .post(format!("{base}/api/client-diag"))
        .json(&trace(1))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}
