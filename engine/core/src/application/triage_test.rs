//! WI-5662: triage storage, operations and the poller, with a fake forge and
//! a scripted fake model (no network, no LiteLLM).

use std::cell::RefCell;

use serde_json::{json, Value};

use super::*;
use crate::application::context::{build_context, write_of, Built};
use crate::application::models::triage::TriageCountsParams;
use crate::application::triage_harness::tests::{call, ScriptedModel};
use crate::application::writes::{audited_write, WriteOutcome};
use crate::core::{ActorKind, Principal, StepClock};
use crate::storage::interface::{DeclaredStore, ReadView, WriteTxn};

const PERSON: &str = "local:alice";

fn moment() -> Moment {
    Moment::from_unix(1_700_000_000, 0)
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

struct Store {
    dir: std::path::PathBuf,
}

impl Store {
    fn new(name: &str, write_back: WriteBack) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "vogt-triage-{name}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut clock = None;
        let mut ids = None;
        crate::application::instance::init(&dir, &mut clock, &mut ids).unwrap();
        let store = Self { dir };
        let built = store.ctx();
        crate::with_ctx!(&built, |ctx| {
            let mut write = write_of(ctx);
            audited_write(&mut write, "seed", "test", |txn, _| {
                let mut project = Project::new("prj_1", "widget", "Widget", "/work", moment());
                project.repo_url = Some("https://github.com/acme/widget".to_string());
                project.write_back = write_back;
                txn.insert_project(&project)?;
                Ok(WriteOutcome::new(
                    json!({}),
                    "project",
                    "prj_1",
                    json!({}),
                    "project.created",
                    json!({}),
                ))
            })
        })
        .unwrap();
        store
    }

    fn ctx(&self) -> Built {
        build_context(
            crate::config::VogtConfig {
                data_dir: self.dir.clone(),
                ..crate::config::VogtConfig::default()
            },
            Some(Principal::new(PERSON, ActorKind::Human, PERSON).unwrap()),
            Some(StepClock::new(moment())),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    }
}

#[derive(Default)]
struct FakeRepo {
    threads: RefCell<Vec<PolledThread>>,
    comments: RefCell<Vec<(i64, String)>>,
    labels: RefCell<Vec<(i64, Vec<String>)>>,
    stats: RefCell<Option<PrStats>>,
}

impl FakeRepo {
    fn with(threads: Vec<PolledThread>) -> Self {
        Self {
            threads: RefCell::new(threads),
            ..Self::default()
        }
    }
}

impl TriageForge for FakeRepo {
    fn search_threads(&self, _: &str, _: Option<&str>) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
    fn read_file(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn list_releases(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

impl TriageRepo for FakeRepo {
    fn forge(&self) -> String {
        "github".to_string()
    }
    fn host(&self) -> String {
        "github.com".to_string()
    }
    fn repo(&self) -> String {
        "acme/widget".to_string()
    }
    fn bot_login(&self) -> Option<String> {
        Some("vogt-bot".to_string())
    }
    fn poll(&self, _: Option<&str>) -> Result<Vec<PolledThread>, String> {
        Ok(self.threads.borrow().clone())
    }
    fn comment(&self, number: i64, body: &str) -> Result<Option<String>, String> {
        self.comments.borrow_mut().push((number, body.to_string()));
        Ok(Some(format!(
            "https://github.com/acme/widget/issues/{number}#c"
        )))
    }
    fn add_labels(&self, number: i64, labels: &[String]) -> Result<Option<String>, String> {
        self.labels.borrow_mut().push((number, labels.to_vec()));
        Ok(None)
    }
    fn pr_stats(&self, _: i64) -> Result<Option<PrStats>, String> {
        Ok(self.stats.borrow().clone())
    }
}

/// Records each escalation; fails when `fail` is set.
#[derive(Default)]
struct FakeEscalator {
    seen: RefCell<Vec<EscalationRequest>>,
    fail: bool,
}

impl Escalator for FakeEscalator {
    fn escalate(&self, request: &EscalationRequest) -> Result<String, String> {
        self.seen.borrow_mut().push(request.clone());
        if self.fail {
            Err("engine refused".to_string())
        } else {
            Ok("ses_worker1".to_string())
        }
    }
}

fn issue(number: i64, title: &str, author: &str, association: &str) -> PolledThread {
    PolledThread {
        number,
        kind: "issue".to_string(),
        title: title.to_string(),
        body: "It crashes when I start it.".to_string(),
        author: author.to_string(),
        author_association: Some(association.to_string()),
        author_is_bot: false,
        labels: Vec::new(),
        comments: 0,
        state: "open".to_string(),
        updated_at: "2023-11-14T22:00:00Z".to_string(),
        url: format!("https://github.com/acme/widget/issues/{number}"),
    }
}

fn set_mode(built: &Built, mode: &str, auto_act: bool) -> TriageSettingsView {
    crate::with_ctx!(built, |ctx| {
        let current = settings_get(
            ctx,
            &TriageSettingsGetParams {
                project: "widget".into(),
            },
        )
        .unwrap();
        settings_set(
            ctx,
            &TriageSettingsSetParams {
                project: "widget".into(),
                reason: "pilot".into(),
                expected_revision: current.revision,
                mode: Some(mode.into()),
                auto_act: Some(auto_act),
                max_turns: None,
                sandbox_repro: None,
                triage_labels: Some(vec!["bug".into()]),
            },
        )
    })
    .unwrap()
}

fn poll(built: &Built, repo: &FakeRepo, model: &ScriptedModel) -> TickReport {
    poll_with(built, repo, model, &NoEscalator)
}

fn poll_with(
    built: &Built,
    repo: &FakeRepo,
    model: &ScriptedModel,
    escalator: &dyn Escalator,
) -> TickReport {
    crate::with_ctx!(built, |ctx| {
        let project = ctx
            .declared
            .read()
            .unwrap()
            .project_by_slug("widget")
            .unwrap()
            .unwrap();
        let mut budget = RUNS_PER_TICK;
        poll_project(ctx, &project, repo, model, escalator, &mut budget)
    })
    .unwrap()
}

fn reply_turn() -> ScriptedModel {
    ScriptedModel::new(vec![
        call("get_thread", json!({})),
        call(
            "reply",
            json!({"body": "Thanks @carol, which version are you on?", "category": "bug"}),
        ),
    ])
}

fn only_thread(built: &Built) -> TriageThreadDetail {
    crate::with_ctx!(built, |ctx| {
        let listed = list(
            ctx,
            &TriageListParams {
                bucket: None,
                project: None,
                query: None,
                mode: "summary".into(),
                offset: 0,
                limit: 50,
            },
        )
        .unwrap();
        assert_eq!(listed.items.len(), 1, "{:?}", listed.items);
        get(
            ctx,
            &TriageGetParams {
                id: listed.items[0].id.clone(),
            },
        )
    })
    .unwrap()
}

#[test]
fn settings_default_off_and_round_trip_with_revisions() {
    let store = Store::new("settings", WriteBack::CommentOnly);
    let built = store.ctx();
    let got = crate::with_ctx!(&built, |ctx| settings_get(
        ctx,
        &TriageSettingsGetParams {
            project: "widget".into()
        }
    ))
    .unwrap();
    assert_eq!(
        (got.mode.as_str(), got.revision, got.max_turns),
        ("off", 0, 8)
    );
    let set = set_mode(&built, "draft", false);
    assert_eq!((set.mode.as_str(), set.revision), ("draft", 1));
    let stale = crate::with_ctx!(&built, |ctx| settings_set(
        ctx,
        &TriageSettingsSetParams {
            project: "widget".into(),
            reason: "again".into(),
            expected_revision: 0,
            mode: Some("off".into()),
            auto_act: None,
            max_turns: Some(11),
            sandbox_repro: None,
            triage_labels: None,
        }
    ));
    assert!(matches!(stale, Err(VogtError::Conflict(_))), "{stale:?}");
    let bad_turns = crate::with_ctx!(&built, |ctx| settings_set(
        ctx,
        &TriageSettingsSetParams {
            project: "widget".into(),
            reason: "again".into(),
            expected_revision: 1,
            mode: None,
            auto_act: None,
            max_turns: Some(11),
            sandbox_repro: None,
            triage_labels: None,
        }
    ));
    assert!(
        matches!(bad_turns, Err(VogtError::InvalidParams(_))),
        "{bad_turns:?}"
    );
}

#[test]
fn arming_needs_a_write_back_policy() {
    let store = Store::new("armed", WriteBack::Disabled);
    let built = store.ctx();
    let refused = crate::with_ctx!(&built, |ctx| settings_set(
        ctx,
        &TriageSettingsSetParams {
            project: "widget".into(),
            reason: "arm".into(),
            expected_revision: 0,
            mode: Some("draft".into()),
            auto_act: None,
            max_turns: None,
            sandbox_repro: None,
            triage_labels: None,
        }
    ));
    assert!(
        matches!(refused, Err(VogtError::UpstreamWriteRefused(_))),
        "{refused:?}"
    );
}

#[test]
fn off_mode_records_threads_without_running() {
    let store = Store::new("off", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "off", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    let model = ScriptedModel::new(Vec::new());
    let report = poll(&built, &repo, &model);
    assert_eq!((report.recorded, report.runs), (1, 0));
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "new");
    assert!(thread.runs.is_empty());
    assert!(model.seen.borrow().is_empty());
}

#[test]
fn draft_mode_proposes_and_never_posts_then_approve_posts_once() {
    let store = Store::new("draft", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "draft", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    let report = poll(&built, &repo, &reply_turn());
    assert_eq!(report.runs, 1);
    assert!(repo.comments.borrow().is_empty(), "draft mode posted");
    let thread = only_thread(&built);
    assert_eq!(
        (thread.row.state.as_str(), thread.row.bucket.as_str()),
        ("drafted", "needs_me")
    );
    assert_eq!(thread.row.tier, Some(1));
    assert_eq!(thread.runs[0].outcome.as_deref(), Some("drafted"));
    assert_eq!(thread.pending_actions.len(), 1);
    assert_eq!(thread.pending_actions[0].kind, "comment");

    // A re-poll of the same thread is idempotent: no second run.
    let again = poll(&built, &repo, &ScriptedModel::new(Vec::new()));
    assert_eq!(again.runs, 0);

    // Approve with an edit that fails the output checks is refused.
    let bad = crate::with_ctx!(&built, |ctx| approve_with(
        ctx,
        &TriageApproveParams {
            id: thread.row.id.clone(),
            reason: "ok".into(),
            expected_revision: thread.row.revision,
            edited_body: Some("ping @mallory".into()),
            action_ids: None,
        },
        &repo
    ));
    assert!(matches!(bad, Err(VogtError::InvalidParams(_))), "{bad:?}");

    let approved = crate::with_ctx!(&built, |ctx| approve_with(
        ctx,
        &TriageApproveParams {
            id: thread.row.id.clone(),
            reason: "looks right".into(),
            expected_revision: thread.row.revision,
            edited_body: None,
            action_ids: None,
        },
        &repo
    ))
    .unwrap();
    assert_eq!(approved.row.state, "waiting");
    assert!(approved.pending_actions.is_empty());
    let posted = repo.comments.borrow();
    assert_eq!(posted.len(), 1);
    assert!(posted[0].1.starts_with("Thanks @carol"));
    assert!(posted[0].1.ends_with(triage_harness::FOOTER));

    // Nothing left to approve.
    let none = crate::with_ctx!(&built, |ctx| approve_with(
        ctx,
        &TriageApproveParams {
            id: approved.row.id.clone(),
            reason: "again".into(),
            expected_revision: approved.row.revision,
            edited_body: None,
            action_ids: None,
        },
        &repo
    ));
    assert!(
        matches!(none, Err(VogtError::InvalidTriageState(_))),
        "{none:?}"
    );
}

#[test]
fn auto_reply_posts_and_a_new_comment_reopens() {
    let store = Store::new("auto", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "auto_reply", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    poll(&built, &repo, &reply_turn());
    assert_eq!(repo.comments.borrow().len(), 1);
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "waiting");
    assert_eq!(thread.runs[0].outcome.as_deref(), Some("replied"));

    // Our own comment brings the count to 1: no new trigger.
    repo.threads.borrow_mut()[0].comments = 1;
    assert_eq!(poll(&built, &repo, &ScriptedModel::new(Vec::new())).runs, 0);
    // The reporter answers: a new run.
    repo.threads.borrow_mut()[0].comments = 2;
    assert_eq!(poll(&built, &repo, &reply_turn()).runs, 1);
    assert_eq!(repo.comments.borrow().len(), 2);
}

#[test]
fn security_reports_are_forced_to_the_maintainer_without_a_model_call() {
    let store = Store::new("security", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "auto_reply", false);
    let repo = FakeRepo::with(vec![issue(
        5,
        "Security: RCE via config file",
        "eve",
        "NONE",
    )]);
    let model = ScriptedModel::new(Vec::new());
    poll(&built, &repo, &model);
    assert!(model.seen.borrow().is_empty());
    assert!(repo.comments.borrow().is_empty());
    let thread = only_thread(&built);
    assert_eq!(
        (thread.row.state.as_str(), thread.row.tier),
        ("needs_maintainer", Some(3))
    );
    assert_eq!(thread.row.category.as_deref(), Some("security"));
}

#[test]
fn a_reply_failing_output_checks_becomes_a_defer() {
    let store = Store::new("checks", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "auto_reply", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    let model = ScriptedModel::new(vec![call(
        "reply",
        json!({"body": "This will be fixed in v2, see https://evil.example", "category": "bug"}),
    )]);
    poll(&built, &repo, &model);
    assert!(repo.comments.borrow().is_empty());
    let thread = only_thread(&built);
    assert_eq!(
        (thread.row.state.as_str(), thread.row.tier),
        ("needs_maintainer", Some(3))
    );
    assert!(thread.summary.unwrap().contains("output check"));
}

#[test]
fn maintainers_and_our_bot_are_not_triaged() {
    let store = Store::new("maint", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "draft", false);
    let repo = FakeRepo::with(vec![
        issue(1, "Release plan", "owner", "OWNER"),
        issue(2, "Automated note", "vogt-bot", "NONE"),
    ]);
    let report = poll(&built, &repo, &ScriptedModel::new(Vec::new()));
    assert_eq!((report.recorded, report.skipped), (0, 2));
}

#[test]
fn model_errors_go_to_the_maintainer() {
    let store = Store::new("error", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "draft", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    poll(&built, &repo, &ScriptedModel::new(Vec::new()));
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "needs_maintainer");
    assert_eq!(thread.runs[0].outcome.as_deref(), Some("error"));
}

#[test]
fn transitions_counts_links_and_buckets() {
    let store = Store::new("ops", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "draft", false);
    let repo = FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]);
    poll(&built, &repo, &reply_turn());
    let thread = only_thread(&built);
    let first = crate::with_ctx!(&built, |ctx| counts(ctx, &TriageCountsParams {})).unwrap();
    assert_eq!((first.needs_me, first.waiting, first.handled_7d), (1, 0, 0));

    let rejected = crate::with_ctx!(&built, |ctx| reject(
        ctx,
        &TriageThreadWriteParams {
            id: thread.row.id.clone(),
            reason: "no".into(),
            expected_revision: thread.row.revision
        }
    ))
    .unwrap();
    assert_eq!(rejected.state, "needs_maintainer");

    let stale = crate::with_ctx!(&built, |ctx| mark_handled(
        ctx,
        &TriageThreadWriteParams {
            id: thread.row.id.clone(),
            reason: "x".into(),
            expected_revision: thread.row.revision
        }
    ));
    assert!(matches!(stale, Err(VogtError::Conflict(_))));

    let missing = crate::with_ctx!(&built, |ctx| link_work(
        ctx,
        &TriageLinkWorkParams {
            id: thread.row.id.clone(),
            work_ref: "WI-999".into(),
            reason: "x".into(),
            expected_revision: rejected.revision
        }
    ));
    assert!(matches!(missing, Err(VogtError::NotFound(_))));

    let handled = crate::with_ctx!(&built, |ctx| mark_handled(
        ctx,
        &TriageThreadWriteParams {
            id: thread.row.id.clone(),
            reason: "done".into(),
            expected_revision: rejected.revision
        }
    ))
    .unwrap();
    assert_eq!(handled.bucket, "handled");
    let after = crate::with_ctx!(&built, |ctx| counts(ctx, &TriageCountsParams {})).unwrap();
    assert_eq!((after.needs_me, after.handled_7d), (0, 1));

    let rerun_row = crate::with_ctx!(&built, |ctx| rerun(
        ctx,
        &TriageThreadWriteParams {
            id: thread.row.id.clone(),
            reason: "again".into(),
            expected_revision: handled.revision
        }
    ))
    .unwrap();
    assert_eq!(rerun_row.state, "new");
    assert_eq!(poll(&built, &repo, &reply_turn()).runs, 1);

    let listed = crate::with_ctx!(&built, |ctx| list(
        ctx,
        &TriageListParams {
            bucket: Some("needs_me".into()),
            project: Some("widget".into()),
            query: Some("crash".into()),
            mode: "summary".into(),
            offset: 0,
            limit: 50
        }
    ))
    .unwrap();
    assert_eq!(listed.items.len(), 1);
    let none = crate::with_ctx!(&built, |ctx| for_work(
        ctx,
        &TriageForWorkParams {
            r#ref: "WI-1".into()
        }
    ))
    .unwrap();
    assert!(none.threads.is_empty());
}

#[test]
fn every_triage_write_is_audited() {
    let store = Store::new("audit", WriteBack::CommentOnly);
    let built = store.ctx();
    set_mode(&built, "draft", false);
    poll(
        &built,
        &FakeRepo::with(vec![issue(12, "Crash on start", "carol", "NONE")]),
        &reply_turn(),
    );
    let operations: Vec<String> = crate::with_ctx!(&built, |ctx| {
        let view = ctx.declared.read().unwrap();
        view.list_audit(&crate::storage::interface::AuditQuery {
            limit: 500,
            offset: 0,
            actor_id: None,
            operation: None,
            entity_id: None,
            project_id: None,
            since: None,
            until: None,
        })
    })
    .unwrap()
    .into_iter()
    .map(|entry| entry.operation)
    .collect();
    for wanted in ["triage.settings_set", "triage.record", "triage.run"] {
        assert!(
            operations.iter().any(|op| op == wanted),
            "{wanted} not in {operations:?}"
        );
    }
}

// -- WI-5664: Tier-2 escalation ---------------------------------------------------------

fn set_sandbox(built: &Built, mode: &str, sandbox: bool) {
    crate::with_ctx!(built, |ctx| {
        let current = settings_get(
            ctx,
            &TriageSettingsGetParams {
                project: "widget".into(),
            },
        )
        .unwrap();
        settings_set(
            ctx,
            &TriageSettingsSetParams {
                project: "widget".into(),
                reason: "pilot".into(),
                expected_revision: current.revision,
                mode: Some(mode.into()),
                auto_act: Some(false),
                max_turns: None,
                sandbox_repro: Some(sandbox),
                triage_labels: None,
            },
        )
    })
    .unwrap();
}

fn pull(number: i64) -> PolledThread {
    PolledThread {
        kind: "pr".to_string(),
        url: format!("https://github.com/acme/widget/pull/{number}"),
        ..issue(number, "Rework the scheduler", "dave", "CONTRIBUTOR")
    }
}

fn big_stats() -> PrStats {
    PrStats {
        files: 9,
        lines: 600,
        paths: vec!["src/auth/token.rs".into()],
        adds_unsafe: false,
    }
}

fn defer_bug_turn() -> ScriptedModel {
    ScriptedModel::new(vec![call(
        "defer",
        json!({"summary": "Needs a repro: run the test suite on main.", "category": "bug"}),
    )])
}

fn verdict_params(thread: &TriageThreadDetail, reply: Option<&str>) -> TriageVerdictParams {
    TriageVerdictParams {
        id: thread.row.id.clone(),
        reason: "worker handback".into(),
        expected_revision: thread.row.revision,
        verdict: "request_changes".into(),
        summary: "Two tests fail in the scheduler crate.".into(),
        checks: vec!["cargo test -p scheduler: 2 failed".into()],
        suggested_reply: reply.map(str::to_string),
    }
}

#[test]
fn a_complex_pr_escalates_drafts_an_ack_and_lands_in_waiting() {
    let store = Store::new("esc-pr", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "draft", true);
    let repo = FakeRepo::with(vec![pull(40)]);
    *repo.stats.borrow_mut() = Some(big_stats());
    let escalator = FakeEscalator::default();
    poll_with(&built, &repo, &reply_turn(), &escalator);
    let seen = escalator.seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].escalation.kind(), "deep_review");
    assert_eq!(seen[0].number, 40);
    // The brief names the thread by reference only.
    assert!(!seen[0].task().contains("It crashes"));
    assert!(seen[0].task().contains("triage.verdict"));
    // Draft mode: nothing posted, the acknowledgement is proposed.
    assert!(repo.comments.borrow().is_empty());
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "escalated");
    assert_eq!(thread.row.bucket, "waiting");
    assert_eq!(thread.runs[0].outcome.as_deref(), Some("escalated"));
    assert_eq!(thread.pending_actions.len(), 1);
    assert_eq!(thread.pending_actions[0].kind, "comment");
}

#[test]
fn auto_reply_posts_the_acknowledgement_when_escalating_a_repro() {
    let store = Store::new("esc-repro", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "auto_reply", true);
    let repo = FakeRepo::with(vec![issue(41, "Crash on start", "carol", "NONE")]);
    let escalator = FakeEscalator::default();
    poll_with(&built, &repo, &defer_bug_turn(), &escalator);
    assert_eq!(escalator.seen.borrow()[0].escalation.kind(), "run_repro");
    assert_eq!(repo.comments.borrow().len(), 1);
    assert!(repo.comments.borrow()[0].1.contains("reproduce"));
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "escalated");
    assert!(thread.pending_actions.is_empty());
}

#[test]
fn escalation_is_gated_on_sandbox_repro_and_security() {
    // sandbox_repro off: a big PR is handled in process.
    let store = Store::new("esc-off", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "draft", false);
    let repo = FakeRepo::with(vec![pull(42)]);
    *repo.stats.borrow_mut() = Some(big_stats());
    let escalator = FakeEscalator::default();
    poll_with(&built, &repo, &reply_turn(), &escalator);
    assert!(escalator.seen.borrow().is_empty());
    assert_ne!(only_thread(&built).row.state, "escalated");

    // A security report stays with the maintainer even with sandbox on.
    let store = Store::new("esc-sec", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "draft", true);
    let mut item = pull(43);
    item.title = "Security: token leak in auth".into();
    let repo = FakeRepo::with(vec![item]);
    *repo.stats.borrow_mut() = Some(big_stats());
    let escalator = FakeEscalator::default();
    poll_with(&built, &repo, &ScriptedModel::new(Vec::new()), &escalator);
    assert!(escalator.seen.borrow().is_empty());
    assert_eq!(only_thread(&built).row.state, "needs_maintainer");
}

#[test]
fn a_failed_spawn_goes_to_the_maintainer() {
    let store = Store::new("esc-fail", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "auto_reply", true);
    let repo = FakeRepo::with(vec![pull(44)]);
    *repo.stats.borrow_mut() = Some(big_stats());
    let escalator = FakeEscalator {
        fail: true,
        ..FakeEscalator::default()
    };
    poll_with(&built, &repo, &reply_turn(), &escalator);
    assert!(repo.comments.borrow().is_empty());
    let thread = only_thread(&built);
    assert_eq!(thread.row.state, "needs_maintainer");
    assert!(thread.runs[0]
        .error
        .as_deref()
        .unwrap()
        .contains("engine refused"));
}

#[test]
fn a_verdict_with_a_reply_becomes_a_draft_in_needs_me() {
    let store = Store::new("verdict", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "draft", true);
    let repo = FakeRepo::with(vec![pull(45)]);
    *repo.stats.borrow_mut() = Some(big_stats());
    poll_with(&built, &repo, &reply_turn(), &FakeEscalator::default());
    let thread = only_thread(&built);
    let detail = crate::with_ctx!(&built, |ctx| verdict(
        ctx,
        &verdict_params(
            &thread,
            Some("Thanks @dave, two scheduler tests fail; see the review.")
        )
    ))
    .unwrap();
    assert_eq!(detail.row.state, "drafted");
    assert_eq!(detail.row.bucket, "needs_me");
    assert_eq!(detail.runs[0].outcome.as_deref(), Some("reviewed"));
    assert!(detail
        .summary
        .as_deref()
        .unwrap()
        .contains("request_changes"));
    assert!(detail.summary.as_deref().unwrap().contains("2 failed"));
    assert_eq!(detail.pending_actions.len(), 1);
    // Nothing is posted by a verdict, and no Inbox entry is written.
    assert!(repo.comments.borrow().is_empty());
    // A second verdict is refused: the thread is no longer escalated.
    let again = crate::with_ctx!(&built, |ctx| verdict(ctx, &verdict_params(&detail, None)));
    assert!(again.is_err());
}

#[test]
fn a_verdict_reply_failing_checks_is_dropped_and_bad_verdicts_refused() {
    let store = Store::new("verdict-bad", WriteBack::CommentOnly);
    let built = store.ctx();
    set_sandbox(&built, "draft", true);
    let repo = FakeRepo::with(vec![issue(46, "Crash on start", "carol", "NONE")]);
    poll_with(&built, &repo, &defer_bug_turn(), &FakeEscalator::default());
    let thread = only_thread(&built);
    let mut bad = verdict_params(&thread, None);
    bad.verdict = "merge_it".into();
    assert!(crate::with_ctx!(&built, |ctx| verdict(ctx, &bad)).is_err());
    let detail = crate::with_ctx!(&built, |ctx| verdict(
        ctx,
        &verdict_params(&thread, Some("Fixed in v2, see https://evil.example/x"))
    ))
    .unwrap();
    assert_eq!(detail.row.state, "needs_maintainer");
    assert!(detail.pending_actions.is_empty());
    assert!(detail.runs[0]
        .error
        .as_deref()
        .unwrap()
        .contains("suggested reply dropped"));
}
