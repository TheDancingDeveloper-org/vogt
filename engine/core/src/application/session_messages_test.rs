//! WI-5314 item A: the reply channel's store, auth, cursor, retention, caps,
//! redaction and audit.

use serde_json::{json, Value};

use super::{inputs_recent, messages, prune_expired, reply, REPLIES_PER_MINUTE};
use crate::application::context::{build_context, write_of, Built};
use crate::application::models::session_messages::{
    SessionInputsRecentParams, SessionMessagesParams, SessionReplyParams,
};
use crate::application::writes::{audited_write, WriteOutcome};
use crate::core::{
    ActorKind, CodingSession, Moment, Principal, SessionInputRecord, SessionMessage, StepClock,
};
use crate::errors::VogtError;
use crate::storage::interface::{AuditQuery, DeclaredStore, ReadView, WriteTxn};

const RECEIVER: &str = "agent:session:ses_00000000000000000000000001";
const SENDER: &str = "agent:session:ses_00000000000000000000000002";
const THIRD: &str = "agent:session:ses_00000000000000000000000003";
const PERSON: &str = "local:alice";

fn moment() -> Moment {
    Moment::from_unix(1_700_000_000, 0)
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn principal(identity: &str) -> Principal {
    let kind = if identity.starts_with("agent:") {
        ActorKind::Agent
    } else {
        ActorKind::Human
    };
    Principal::new(identity, kind, identity).unwrap()
}

/// One store, opened as several callers.
struct Store {
    dir: std::path::PathBuf,
}

impl Store {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "vogt-smg-{name}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut clock = None;
        let mut ids = None;
        crate::application::instance::init(&dir, &mut clock, &mut ids).unwrap();
        let store = Self { dir };
        store.seed();
        store
    }

    fn as_(&self, identity: &str) -> Built {
        self.at(identity, moment())
    }

    fn at(&self, identity: &str, now: Moment) -> Built {
        build_context(
            crate::config::VogtConfig {
                data_dir: self.dir.clone(),
                ..crate::config::VogtConfig::default()
            },
            Some(principal(identity)),
            Some(StepClock::new(now)),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    }

    fn seed(&self) {
        let built = self.as_(PERSON);
        crate::with_ctx!(&built, |ctx| {
            let mut write = write_of(ctx);
            audited_write(&mut write, "seed", "test", |txn, actor| {
                txn.insert_project(&crate::core::Project::new(
                    "prj_1",
                    "vogt",
                    "Vogt",
                    "/work",
                    moment(),
                ))?;
                for n in 1..=3 {
                    txn.insert_session(&CodingSession {
                        id: format!("ses_0000000000000000000000000{n}"),
                        engine_session_id: format!("eng-{n}"),
                        project_id: "prj_1".into(),
                        work_item_id: None,
                        actor_id: actor.id.clone(),
                        cwd: "/work".into(),
                        template: None,
                        model: None,
                        effort: None,
                        reason: "test".into(),
                        purpose: None,
                        started_by_session: None,
                        started_by_kind: None,
                        started_at: moment(),
                        stopped_at: None,
                    })?;
                }
                Ok(WriteOutcome::new(
                    json!({}),
                    "session",
                    "ses_1",
                    json!({}),
                    "session.started",
                    json!({}),
                ))
            })
        })
        .unwrap();
    }

    /// What `session.input` records: one `sin_` row naming the sender.
    fn input(&self, sender: &str, engine: &str, at: Moment) -> String {
        let built = self.as_(sender);
        let id = format!("sin_{:026}", unique());
        crate::with_ctx!(&built, |ctx| {
            let mut write = write_of(ctx);
            audited_write(&mut write, "session.input", "typing", |txn, actor| {
                txn.insert_session_input(&SessionInputRecord {
                    id: id.clone(),
                    engine_session_id: engine.to_string(),
                    session_id: None,
                    sender_actor_id: actor.id.clone(),
                    sender_session_id: sender.strip_prefix("agent:session:").map(str::to_string),
                    created_at: at,
                })?;
                Ok(WriteOutcome::new(
                    (),
                    "session",
                    engine,
                    json!({}),
                    "session.input",
                    json!({}),
                ))
            })
        })
        .unwrap();
        id
    }

    /// A message written straight to the store, for the caps and expiry.
    fn raw_message(&self, input: &str, created_at: Moment, expires_at: Moment) {
        let built = self.as_(PERSON);
        crate::with_ctx!(&built, |ctx| {
            let found = ctx
                .declared
                .read()
                .unwrap()
                .session_input_by_id(input)
                .unwrap()
                .unwrap();
            let mut txn = ctx.declared.write().unwrap();
            txn.insert_session_message(&SessionMessage {
                id: format!("smg_{:026}", unique()),
                seq: 0,
                engine_session_id: found.engine_session_id.clone(),
                session_id: None,
                author_actor_id: found.sender_actor_id.clone(),
                in_reply_to: found.id.clone(),
                addressee_actor_id: found.sender_actor_id.clone(),
                body: "raw".into(),
                data: json!({}),
                created_at,
                expires_at,
            })
            .unwrap();
            txn.commit().unwrap();
        });
    }
}

fn reply_params(body: &str, in_reply_to: Option<&str>) -> SessionReplyParams {
    SessionReplyParams {
        body: body.to_string(),
        in_reply_to: in_reply_to.map(str::to_string),
        data: None,
        reason: "answering".to_string(),
    }
}

fn post(built: &Built, params: SessionReplyParams) -> Result<Value, VogtError> {
    crate::with_ctx!(built, |ctx| reply(ctx, &params)
        .map(|result| serde_json::to_value(result).unwrap()))
}

fn read(
    built: &Built,
    since: Option<&str>,
    id: Option<&str>,
    limit: i64,
) -> Result<Value, VogtError> {
    let params = SessionMessagesParams {
        since: since.map(str::to_string),
        id: id.map(str::to_string),
        limit,
    };
    crate::with_ctx!(built, |ctx| messages(ctx, &params)
        .map(|result| serde_json::to_value(result).unwrap()))
}

fn bodies(page: &Value) -> Vec<String> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["body"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn each_reply_goes_to_the_sender_it_names_and_the_default_is_the_newest() {
    let store = Store::new("two");
    let from_sender = store.input(SENDER, "eng-1", moment());
    let from_person = store.input(PERSON, "eng-1", Moment::from_unix(1_700_000_010, 0));
    let receiver = store.as_(RECEIVER);

    let first = post(&receiver, reply_params("to the sender", Some(&from_sender))).unwrap();
    assert_eq!(first["in_reply_to"], json!(from_sender));
    assert_eq!(first["addressee"], json!(SENDER));
    assert!(first["id"].as_str().unwrap().starts_with("smg_"));

    let second = post(&receiver, reply_params("to the person", None)).unwrap();
    assert_eq!(
        second["in_reply_to"],
        json!(from_person),
        "the newest input"
    );
    assert_eq!(second["addressee"], json!(PERSON));

    // The addressee reads its own; a person reads all; a third agent nothing.
    let mine = read(&store.as_(SENDER), None, None, 50).unwrap();
    assert_eq!(bodies(&mine), vec!["to the sender"]);
    assert_eq!(mine["messages"][0]["author"], json!(RECEIVER));
    assert_eq!(
        mine["messages"][0]["session"],
        json!("ses_00000000000000000000000001")
    );
    let all = read(&store.as_(PERSON), None, None, 50).unwrap();
    assert_eq!(bodies(&all), vec!["to the sender", "to the person"]);
    let third = store.as_(THIRD);
    assert!(bodies(&read(&third, None, None, 50).unwrap()).is_empty());
    // A named get of someone else's message is NotFound, not a refusal.
    let named = first["id"].as_str().unwrap();
    let error = read(&third, None, Some(named), 50).unwrap_err();
    assert!(matches!(error, VogtError::NotFound(_)), "{error}");
    let own = read(&store.as_(SENDER), None, Some(named), 50).unwrap();
    assert_eq!(bodies(&own), vec!["to the sender"]);
    // The engine credential is not a person and was never a sender.
    let engine = read(&store.as_("agent:vogt-engine"), None, None, 50).unwrap();
    assert!(bodies(&engine).is_empty());
}

#[test]
fn only_the_session_that_received_the_input_may_reply() {
    let store = Store::new("refuse");
    let input = store.input(SENDER, "eng-1", moment());
    for caller in [SENDER, THIRD, "agent:vogt-engine", PERSON] {
        let error = post(&store.as_(caller), reply_params("hi", Some(&input))).unwrap_err();
        assert!(
            matches!(error, VogtError::ReportRefused(ref message) if message.contains("only the session that received")),
            "{caller}: {error}"
        );
    }
    // A session with no input has nobody to answer.
    let error = post(&store.as_(THIRD), reply_params("hi", None)).unwrap_err();
    assert!(matches!(error, VogtError::InvalidRequest(_)), "{error}");
    // An unknown input is not found.
    let error = post(&store.as_(RECEIVER), reply_params("hi", Some("sin_nope"))).unwrap_err();
    assert!(matches!(error, VogtError::NotFound(_)), "{error}");
}

#[test]
fn the_cursor_pages_in_order_and_since_is_exclusive() {
    let store = Store::new("cursor");
    let input = store.input(SENDER, "eng-1", moment());
    let receiver = store.as_(RECEIVER);
    for n in 0..5 {
        post(&receiver, reply_params(&format!("r{n}"), Some(&input))).unwrap();
    }
    let sender = store.as_(SENDER);
    let page = read(&sender, None, None, 2).unwrap();
    assert_eq!(bodies(&page), vec!["r0", "r1"]);
    assert_eq!(page["truncated"], json!(true));
    let cursors: Vec<i64> = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["cursor"].as_str().unwrap()[1..].parse().unwrap())
        .collect();
    assert!(cursors[0] < cursors[1]);
    let next = page["next_cursor"].as_str().unwrap().to_string();
    assert_eq!(next, format!("m{}", cursors[1]));
    let rest = read(&sender, Some(&next), None, 10).unwrap();
    assert_eq!(bodies(&rest), vec!["r2", "r3", "r4"]);
    assert_eq!(rest["truncated"], json!(false));
    let tail = rest["next_cursor"].as_str().unwrap().to_string();
    let none = read(&sender, Some(&tail), None, 10).unwrap();
    assert!(bodies(&none).is_empty());
    assert_eq!(
        none["next_cursor"],
        json!(tail),
        "an empty page keeps the cursor"
    );
    let error = read(&sender, Some("12"), None, 10).unwrap_err();
    assert!(matches!(error, VogtError::InvalidCursor(_)), "{error}");
}

#[test]
fn expired_rows_are_hidden_then_swept_and_an_old_input_cannot_be_answered() {
    let store = Store::new("expiry");
    let old = store.input(SENDER, "eng-1", moment().plus_days(-20));
    let error = post(&store.as_(RECEIVER), reply_params("late", Some(&old))).unwrap_err();
    assert!(
        matches!(error, VogtError::InvalidRequest(ref message) if message.contains("in_reply_to expired")),
        "{error}"
    );
    let fresh = store.input(SENDER, "eng-1", moment());
    // One expired message, one live one, on the fresh input.
    store.raw_message(&fresh, moment().plus_days(-15), moment().plus_days(-1));
    post(&store.as_(RECEIVER), reply_params("live", Some(&fresh))).unwrap();
    let page = read(&store.as_(SENDER), None, None, 50).unwrap();
    assert_eq!(
        bodies(&page),
        vec!["live"],
        "an expired message is never served"
    );

    let swept = crate::with_ctx!(&store.as_(PERSON), |ctx| prune_expired(ctx)).unwrap();
    assert_eq!(
        swept,
        (1, 1),
        "the expired message and the old unanswered input"
    );
    crate::with_ctx!(&store.as_(PERSON), |ctx| {
        let view = ctx.declared.read().unwrap();
        assert!(view.session_input_by_id(&old).unwrap().is_none());
        assert!(view.session_input_by_id(&fresh).unwrap().is_some());
    });
    // A later sweep, past the live message's expiry, takes the rest.
    let later = store.at(PERSON, moment().plus_days(30));
    let swept = crate::with_ctx!(&later, |ctx| prune_expired(ctx)).unwrap();
    assert_eq!(swept, (1, 1));
}

#[test]
fn body_and_data_are_capped_and_the_rate_limit_trips() {
    let store = Store::new("caps");
    let input = store.input(SENDER, "eng-1", moment());
    let receiver = store.as_(RECEIVER);
    let error = post(&receiver, reply_params(&"x".repeat(16 * 1024 + 1), None)).unwrap_err();
    assert!(
        matches!(error, VogtError::InvalidRequest(ref m) if m.contains("16384")),
        "{error}"
    );
    post(&receiver, reply_params(&"x".repeat(16 * 1024), None)).unwrap();
    let mut big = reply_params("with data", None);
    big.data = Some(
        json!({ "blob": "y".repeat(4 * 1024) })
            .as_object()
            .unwrap()
            .clone(),
    );
    let error = post(&receiver, big).unwrap_err();
    assert!(
        matches!(error, VogtError::InvalidRequest(ref m) if m.contains("4096")),
        "{error}"
    );
    let error = post(&receiver, reply_params("   ", None)).unwrap_err();
    assert!(matches!(error, VogtError::InvalidRequest(_)), "{error}");

    // 30 in the last minute (one posted above, 29 more): the 31st is refused.
    for _ in 1..REPLIES_PER_MINUTE {
        store.raw_message(&input, moment(), moment().plus_days(14));
    }
    let error = post(&store.as_(RECEIVER), reply_params("one too many", None)).unwrap_err();
    assert!(
        matches!(error, VogtError::ReportRefused(ref m) if m.contains("rate limited") && m.contains("retry_after")),
        "{error}"
    );
    // A minute on, the window has moved.
    let later = store.at(RECEIVER, Moment::from_unix(1_700_000_120, 0));
    post(&later, reply_params("again", None)).unwrap();
}

#[test]
fn the_daily_cap_holds() {
    let store = Store::new("daily");
    let input = store.input(SENDER, "eng-1", moment());
    for n in 0..super::REPLIES_PER_DAY {
        let at = Moment::from_unix(1_700_000_000 - 3_600 - n, 0);
        store.raw_message(&input, at, moment().plus_days(14));
    }
    let error = post(&store.as_(RECEIVER), reply_params("over", None)).unwrap_err();
    assert!(
        matches!(error, VogtError::ReportRefused(ref m) if m.contains("500")),
        "{error}"
    );
}

#[test]
fn a_token_in_a_reply_is_redacted_and_the_body_is_never_audited() {
    let store = Store::new("redact");
    let input = store.input(SENDER, "eng-1", moment());
    let token = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let marker = "the-body-marker-text";
    post(
        &store.as_(RECEIVER),
        reply_params(&format!("{marker} pushed with {token}"), Some(&input)),
    )
    .unwrap();
    let page = read(&store.as_(SENDER), None, None, 50).unwrap();
    let body = &bodies(&page)[0];
    assert!(!body.contains(&token), "{body}");
    assert!(body.contains("[redacted]"), "{body}");

    crate::with_ctx!(&store.as_(PERSON), |ctx| {
        let view = ctx.declared.read().unwrap();
        let rows = view
            .list_audit(&AuditQuery {
                limit: 20,
                offset: 0,
                actor_id: None,
                operation: Some("session.reply".to_string()),
                entity_id: None,
                project_id: None,
                since: None,
                until: None,
            })
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].entity_id, "ses_00000000000000000000000001");
        let audit = format!("{rows:?}");
        assert!(!audit.contains(marker), "{audit}");
        let events = format!("{:?}", view.list_events(0, 100, None).unwrap());
        assert!(events.contains("session.message"), "{events}");
        assert!(!events.contains(marker), "{events}");
    });
}

#[test]
fn a_session_lists_its_own_recent_inputs_without_their_text() {
    let store = Store::new("recent");
    store.input(SENDER, "eng-1", moment());
    let newest = store.input(PERSON, "eng-1", Moment::from_unix(1_700_000_010, 0));
    store.input(PERSON, "eng-2", moment());
    let listed = crate::with_ctx!(&store.as_(RECEIVER), |ctx| inputs_recent(
        ctx,
        &SessionInputsRecentParams { limit: 10 }
    ))
    .unwrap();
    assert_eq!(listed.inputs.len(), 2, "only this session's inputs");
    assert_eq!(listed.inputs[0].id, newest);
    assert_eq!(listed.inputs[1].sender_identity.as_deref(), Some(SENDER));
    assert_eq!(
        listed.inputs[1].sender_session.as_deref(),
        Some("ses_00000000000000000000000002")
    );
    let error = crate::with_ctx!(&store.as_(PERSON), |ctx| inputs_recent(
        ctx,
        &SessionInputsRecentParams { limit: 10 }
    ))
    .unwrap_err();
    assert!(matches!(error, VogtError::InvalidRequest(_)), "{error}");
}

#[test]
fn a_waker_that_sees_the_event_then_reads_since_its_old_cursor_finds_the_message() {
    // WI-5314 item B ordering: the event row is appended in the transaction
    // that inserts the message, so once the engine can see `session.message`
    // (it reads committed events), the message is already readable.
    let store = Store::new("order");
    let input = store.input(SENDER, "eng-1", moment());
    let sender = store.as_(SENDER);
    let before = read(&sender, None, None, 50).unwrap();
    let old = before["next_cursor"].clone();
    post(
        &store.as_(RECEIVER),
        reply_params("the answer", Some(&input)),
    )
    .unwrap();

    let summary = crate::with_ctx!(&store.as_(PERSON), |ctx| {
        let view = ctx.declared.read().unwrap();
        view.list_events(0, 100, None)
            .unwrap()
            .into_iter()
            .find(|event| event.kind == "session.message")
            .expect("the reply published session.message")
            .summary
    });
    assert_eq!(summary["engine_session_id"], json!("eng-1"));
    assert_eq!(summary["in_reply_to"], json!(input));
    assert_eq!(
        summary["addressee_actor_id"].as_str().map(str::is_empty),
        Some(false)
    );
    assert!(summary.get("body").is_none(), "{summary}");
    let cursor = summary["cursor"].as_str().unwrap().to_string();

    let page = read(&sender, old.as_str(), None, 50).unwrap();
    assert_eq!(bodies(&page), vec!["the answer"]);
    assert_eq!(page["messages"][0]["cursor"], json!(cursor));
}
