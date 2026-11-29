use super::*;

#[tokio::test]
async fn push_subscribe_list_unsubscribe() {
    let (base, _h) = boot().await;
    let client = reqwest::Client::builder()
        .default_headers(auth())
        .build()
        .unwrap();

    // VAPID public key is reachable without auth and non-empty.
    let pk: Value = reqwest::get(format!("{base}/api/push/public-key"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!pk["vapid_public_key"].as_str().unwrap_or("").is_empty());

    // Subscribe a fake FCM token.
    let r: Value = client
        .post(format!("{base}/api/push/subscribe"))
        .json(&json!({
            "kind": "fcm",
            "token": "fake-test-token-12345",
            "label": "test-device",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = r["id"].as_str().unwrap().to_string();

    let list: Vec<Value> = client
        .get(format!("{base}/api/push/list"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.iter().any(|s| s["id"] == id));

    // Re-subscribing the same token is idempotent (same id).
    let r2: Value = client
        .post(format!("{base}/api/push/subscribe"))
        .json(&json!({"kind":"fcm","token":"fake-test-token-12345"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r2["id"], r["id"]);

    let r: Value = client
        .post(format!("{base}/api/push/unsubscribe"))
        .json(&json!({"id": id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ok"], true);
}

#[tokio::test]
async fn push_preferences_and_quiet_hour_digest_queue_are_exposed() {
    let (base, _h) = boot().await;
    let client = reqwest::Client::builder()
        .default_headers(auth())
        .build()
        .unwrap();

    let r: Value = client
        .post(format!("{base}/api/push/subscribe"))
        .json(&json!({
            "kind": "fcm",
            "token": "fake-digest-token-12345",
            "label": "quiet-device",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = r["id"].as_str().unwrap().to_string();

    let now = OffsetDateTime::now_utc();
    let minute = (u16::from(now.hour()) * 60) + u16::from(now.minute());
    let start = minute.saturating_sub(1);
    let end = (minute + 2) % (24 * 60);

    let updated: Value = client
        .post(format!("{base}/api/push/update"))
        .json(&json!({
            "id": id,
            "prefs": {
                "waiting_for_input": true,
                "agent_task_started": false,
                "agent_task_notify": false,
                "quiet_hours": {
                    "enabled": true,
                    "start_minute": start,
                    "end_minute": end,
                    "utc_offset_minutes": 0,
                    "digest": true
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["prefs"]["quiet_hours"]["enabled"], true);

    let queued: Value = client
        .post(format!("{base}/api/push/test"))
        .json(&json!({"title": "Queued test"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(queued["ok"], 0);
    assert_eq!(queued["fail"], 0);
    assert_eq!(queued["queued"], 1);

    let list: Vec<Value> = client
        .get(format!("{base}/api/push/list"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = list
        .iter()
        .find(|sub| sub["id"] == id)
        .expect("subscription listed");
    assert_eq!(entry["pending_digest_count"], 1);

    let flush: Value = client
        .post(format!("{base}/api/push/flush-digests"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(flush["ok"], 0);
    assert_eq!(flush["fail"], 0);

    let _updated: Value = client
        .post(format!("{base}/api/push/update"))
        .json(&json!({
            "id": id,
            "prefs": {
                "waiting_for_input": true,
                "agent_task_started": false,
                "agent_task_notify": false,
                "quiet_hours": {
                    "enabled": false,
                    "start_minute": start,
                    "end_minute": end,
                    "utc_offset_minutes": 0,
                    "digest": true
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let flush_after_disable: Value = client
        .post(format!("{base}/api/push/flush-digests"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(flush_after_disable["ok"], 0);
    assert_eq!(flush_after_disable["fail"], 1);

    let r: Value = client
        .post(format!("{base}/api/push/unsubscribe"))
        .json(&json!({"id": id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ok"], true);
}

/// A loopback stand-in for Google: the OAuth token exchange and FCM's HTTP v1
/// send, recording every message it is asked to send (WI-4951 T).
async fn fake_fcm() -> (String, Arc<parking_lot::Mutex<Vec<Value>>>) {
    use axum::{routing::post, Json, Router};
    let sent = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
    let log = Arc::clone(&sent);
    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token": "fake-access", "expires_in": 3600})) }),
        )
        .route(
            "/v1/projects/test-project/messages:send",
            post(move |Json(body): Json<Value>| {
                let log = Arc::clone(&log);
                async move {
                    log.lock().push(body);
                    Json(json!({"name": "projects/test-project/messages/1"}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), sent)
}

/// A blocked report the person must answer reaches their FCM device; one
/// only oversight can resolve does not (WI-4951 1a, T).
#[tokio::test]
async fn blocked_report_pushes_to_fcm_only_when_it_needs_the_person() {
    let (fcm, sent) = fake_fcm().await;
    let sa = json!({
        "project_id": "test-project",
        "private_key": include_str!("../fixtures/fcm-test-key.pem"),
        "client_email": "svc@test-project.iam.gserviceaccount.com",
        "token_uri": format!("{fcm}/token"),
        "fcm_api_base": fcm,
    });
    let (base, _h) = boot_with_config(Config {
        fcm_service_account_json: Some(sa.to_string()),
        ..test_config()
    })
    .await;
    let client = reqwest::Client::builder()
        .default_headers(auth())
        .build()
        .unwrap();
    let pk: Value = reqwest::get(format!("{base}/api/push/public-key"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pk["fcm_enabled"], true, "{pk}");
    client
        .post(format!("{base}/api/push/subscribe"))
        .json(&json!({"kind": "fcm", "token": "phone-token", "label": "phone"}))
        .send()
        .await
        .unwrap();

    let overseer = create_session_id(&client, &base, "wi4951-overseer").await;
    let r = client
        .post(format!("{base}/api/sessions/{overseer}/blocked"))
        .json(&json!({"blocked": true, "reason": "merge denied", "needs": "overseer", "boundary": "denied_action"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());

    let person = create_session_id(&client, &base, "wi4951-person").await;
    let blocked =
        json!({"blocked": true, "reason": "pick one", "needs": "person", "boundary": "decision"});
    for _ in 0..2 {
        // Reported twice: the same report pushes once (WI-4951 1b).
        let r = client
            .post(format!("{base}/api/sessions/{person}/blocked"))
            .json(&blocked)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.status());
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sent.lock().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = sent.lock().clone();
    let blocked_sends: Vec<&Value> = sent
        .iter()
        .filter(|m| m["message"]["data"]["kind"] == "session-blocked")
        .collect();
    assert_eq!(blocked_sends.len(), 1, "{sent:?}");
    let m = &blocked_sends[0]["message"];
    assert_eq!(m["token"], "phone-token");
    assert_eq!(m["data"]["session_id"], person.as_str());
    assert_eq!(m["data"]["url"], format!("/#/t/{person}"));
    assert!(
        !sent
            .iter()
            .any(|m| m["message"]["data"]["session_id"] == overseer.as_str()),
        "an overseer-only report must not push: {sent:?}"
    );
}
