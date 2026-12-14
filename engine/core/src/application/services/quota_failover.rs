//! Fail over `quota_paused` worker sessions onto another provider pool with
//! headroom (WI-5061, completing WI-5057's failover seam).
//!
//! When the engine detects a provider quota/usage-limit message on a session's
//! screen (WI-5057), it sets `quota_paused` with `resumes_at` and stops
//! autopilot nudging. If deployment config declares `provider_pools` and
//! another eligible pool has headroom, `settle_quota_paused` hands the work
//! item off to a replacement session on that pool, hibernates the paused
//! session as `superseded_by` the replacement, and audits the failover.
//!
//! If no alternative pool has headroom, the paused session is left alone so
//! the engine wakes it at `resumes_at`.
//!
//! Idempotent by construction: a second pass finds the newer session (or the
//! hibernated/superseded state) and does nothing.

use serde_json::json;

use super::budget_handoff::{git_state_handoff, read_git_state};
use super::now_of;
use super::sessions::{
    hibernate, pools, start_session, HibernateParams, SessionBudget, StartSessionParams,
};
use super::work::comment_json;
use crate::adapters::engine::EngineSession;
use crate::application::context::{write_of, AppContext};
use crate::application::writes::audited_action;
use crate::core::pool_dispatch::{self, PoolDecision, PoolRequest};
use crate::core::{Clock, IdFactory};
use crate::errors::VogtError;
use crate::storage::interface::{DeclaredStore, ReadView};

/// Prefix of the work-item note written after a quota failover.
pub const FAILOVER_NOTE: &str = "[vogt] quota failover:";
pub const REASON: &str = "quota_paused failover: move work item to a pool with headroom (WI-5061)";
const FAILOVER_OP: &str = "session.quota_failover";
const MAX_FAILOVERS_PER_ITEM: i64 = 3;

/// One completed failover recorded by a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverAction {
    pub work_item: String,
    pub from_session: String,
    pub to_session: String,
    pub from_pool: String,
    pub to_pool: String,
}

/// What one pass of `settle_quota_paused` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuotaFailoverSettlement {
    pub handoffs_written: Vec<String>,
    pub failed_over: Vec<FailoverAction>,
    pub skipped: Vec<(String, String)>,
}

fn budget_from_row(row: &EngineSession) -> Option<SessionBudget> {
    let budget = row.budget.as_ref()?;
    let limit = |key: &str| {
        budget
            .get(key)
            .filter(|v| !v.is_boolean())
            .and_then(serde_json::Value::as_i64)
            .filter(|v| *v > 0)
    };
    let limits = SessionBudget {
        turns: limit("turns"),
        context_tokens: limit("context_tokens"),
        wall_clock_minutes: limit("wall_clock_minutes"),
        session_wall_clock_minutes: limit("session_wall_clock_minutes"),
    };
    (limits != SessionBudget::default()).then_some(limits)
}

/// Inspect live sessions for `quota_paused` workers and fail each over to an
/// alternative pool with headroom when `provider_pools` is configured.
pub fn settle_quota_paused<C, I>(
    ctx: &AppContext<C, I>,
) -> Result<QuotaFailoverSettlement, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let mut done = QuotaFailoverSettlement::default();
    if ctx.config.provider_pools.is_empty() {
        return Ok(done);
    }
    let Some(engine) = ctx.engine.as_ref() else {
        return Ok(done);
    };
    let rows = match engine.list_sessions() {
        Ok(rows) => rows,
        Err(VogtError::EngineUnavailable(message)) => {
            tracing::info!("quota failover pass skipped: {message}");
            return Ok(done);
        }
        Err(error) => return Err(error),
    };
    let now = now_of(&ctx.clock);
    let paused: Vec<&EngineSession> = rows
        .iter()
        .filter(|row| {
            row.alive
                && !row.hibernated()
                && row.quota_paused.as_ref().is_some_and(|pause| {
                    chrono::DateTime::parse_from_rfc3339(&pause.resumes_at)
                        .map(|at| at.timestamp() > now.unix_seconds())
                        .unwrap_or(true)
                })
        })
        .collect();
    if paused.is_empty() {
        return Ok(done);
    }

    let specs = pools::pool_specs(&ctx.config.provider_pools);
    let mut telemetry = pools::gather_pool_telemetry(ctx, &specs, &rows, now);

    for row in paused {
        let Some(pause) = row.quota_paused.as_ref() else {
            continue;
        };
        let (link, item, comments, later) = {
            let view = ctx.declared.read()?;
            let Some(link) = view.session_by_engine_id(&row.id)? else {
                continue;
            };
            let Some(work_item_id) = link.work_item_id.clone() else {
                continue;
            };
            let Some(item) = view.work_item_by_id(&work_item_id)? else {
                continue;
            };
            let comments = view.comments_for(&item.id, 200, true)?;
            let later = view
                .list_sessions(None, Some(&item.id), true, 50, 0)?
                .into_iter()
                .any(|one| one.id != link.id && one.started_at > link.started_at);
            (link, item, comments, later)
        };

        // Already superseded by a newer session on this item.
        if later {
            continue;
        }
        let prior_failovers = comments
            .iter()
            .filter(|one| one.kind == "note" && one.body.starts_with(FAILOVER_NOTE))
            .count() as i64;
        if prior_failovers >= MAX_FAILOVERS_PER_ITEM {
            done.skipped.push((
                item.reference.clone(),
                format!("failover cap ({MAX_FAILOVERS_PER_ITEM}) reached"),
            ));
            continue;
        }

        let from_pool = pools::pool_for_session(row, &specs)
            .map(|pool| pool.name.clone())
            .unwrap_or_else(|| pause.pool.clone());
        let exclude = vec![from_pool.clone()];
        let author_family = if link.purpose.as_deref() == Some("review") {
            pools::author_family_for_work_item(ctx, &item.reference)?
        } else {
            None
        };
        let request = PoolRequest {
            purpose: link.purpose.clone(),
            role: row.role.clone(),
            explicit_template: None,
            explicit_model: None,
            explicit_account: None,
            author_family,
            exclude_pools: exclude,
            now,
        };
        let selected = match pool_dispatch::select_pool(&specs, &telemetry, &request) {
            PoolDecision::Selected(sel) => *sel,
            PoolDecision::NoPoolAvailable { reason, .. } => {
                tracing::info!(
                    target: "vogt.sessions",
                    work_item = %item.reference,
                    from_pool = %from_pool,
                    "quota failover skipped (leaving session paused until reset): {reason}"
                );
                done.skipped.push((item.reference.clone(), reason));
                continue;
            }
        };

        // Ensure a hand-off exists before spawning the replacement.
        let handed_off = comments
            .iter()
            .any(|one| one.created_at >= link.started_at && one.kind == "handoff");
        if !handed_off {
            let cwd = if row.cwd.is_empty() {
                &link.cwd
            } else {
                &row.cwd
            };
            let state = read_git_state(cwd);
            let why = format!("quota_paused on pool {from_pool}: {}", pause.message);
            let (body, fields) = git_state_handoff(&row.id, Some(&why), state.as_ref());
            if let Err(error) = comment_json(
                ctx,
                json!({
                    "ref": item.reference,
                    "body": body,
                    "kind": "handoff",
                    "handoff": fields,
                    "reason": REASON,
                }),
            ) {
                tracing::warn!(
                    "quota failover hand-off on {} refused: {}",
                    item.reference,
                    error.message()
                );
                continue;
            }
            done.handoffs_written.push(item.reference.clone());
        }

        let account = if matches!(selected.provider.as_str(), "claude" | "agy") {
            selected.account.clone()
        } else {
            None
        };
        let task = format!(
            "Continue {} from its latest hand-off: the previous session hit quota on pool '{}' \
             ({}). Read the hand-off, carry on, and hand off when the gates are green.",
            item.reference, from_pool, pause.message
        );
        let start_params = StartSessionParams {
            project: None,
            work_item: None,
            name: None,
            template: Some(selected.template.clone()),
            placement: None,
            task: Some(task),
            reason: format!("{REASON} ({from_pool} -> {})", selected.pool),
            model: selected.model.clone(),
            effort: if selected.provider == "opencode" {
                None
            } else {
                link.effort.clone()
            },
            resume: None,
            permission_mode: "default".to_string(),
            autopilot: Some(row.autopilot),
            role: "worker".to_string(),
            purpose: link.purpose.clone(),
            review_of: None,
            from_handoff: Some(item.reference.clone()),
            budget: budget_from_row(row),
            worktree: None,
            repo_map: None,
            mcp_set: None,
            pod_placement: None,
            cold_wake_opt_out: false,
            wake_on: Vec::new(),
            explicit_null: Vec::new(),
            override_reason: None,
            account,
        };
        let started = match start_session(ctx, &start_params) {
            Ok(started) => started,
            Err(error) => {
                tracing::warn!(
                    "quota failover start for {} on pool {} refused: {}",
                    item.reference,
                    selected.pool,
                    error.message()
                );
                done.skipped
                    .push((item.reference.clone(), error.message().to_string()));
                continue;
            }
        };

        // Update local concurrency count so another paused session in this
        // same pass cannot overrun the failover pool's `max_concurrent`.
        if let Some(obs) = telemetry
            .iter_mut()
            .find(|obs| obs.pool_name == selected.pool)
        {
            obs.active_sessions += 1;
        }

        // Hibernate the paused session and mark it superseded so the engine's
        // wake timer will not revive it alongside the replacement.
        if let Err(error) = hibernate(
            ctx,
            &HibernateParams {
                id: link.id.clone(),
                reason: format!("{REASON} ({from_pool} -> {})", selected.pool),
                allow_shell: true,
                cold_wake_opt_out: None,
                superseded_by: Some(started.session.id.clone()),
            },
        ) {
            tracing::warn!(
                session = %link.id,
                error = %error.message(),
                "could not hibernate quota-paused session after failover"
            );
        }

        // Audit the failover action explicitly.
        let mut writing = write_of(ctx);
        let payload = json!({
            "work_item": item.reference,
            "from_session": link.id,
            "from_engine_session": row.id,
            "to_session": started.session.id,
            "to_engine_session": started.session.engine_session_id,
            "from_pool": from_pool,
            "to_pool": selected.pool,
            "quota_message": pause.message,
            "quota_resumes_at": pause.resumes_at,
            "pool_decision": selected,
        });
        let _ = audited_action(
            &mut writing,
            FAILOVER_OP,
            &format!("{REASON} ({from_pool} -> {})", selected.pool),
            "session",
            &started.session.id,
            &payload,
            FAILOVER_OP,
            Some(&payload),
        );

        let _ = comment_json(
            ctx,
            json!({
                "ref": item.reference,
                "body": format!(
                    "{FAILOVER_NOTE} moved from pool '{}' ({}) to pool '{}' ({}) after quota pause ({}).",
                    from_pool,
                    row.id,
                    selected.pool,
                    started.session.engine_session_id,
                    pause.message
                ),
                "reason": REASON,
            }),
        );

        done.failed_over.push(FailoverAction {
            work_item: item.reference.clone(),
            from_session: link.id.clone(),
            to_session: started.session.id.clone(),
            from_pool,
            to_pool: selected.pool.clone(),
        });
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::engine::EngineClient;
    use crate::application::context::{build_context, Built};
    use crate::config::{ProviderPool, VogtConfig};
    use crate::core::{
        Actor, ActorKind, CodingSession, Moment, Origin, Principal, Priority, Project,
        SequentialIds, StepClock, TrustState, WorkItem, WorkKind,
    };
    use crate::storage::interface::{ObservedStore, WriteTxn};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    fn unique() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    fn moment() -> Moment {
        Moment::from_unix(1_700_000_000, 0)
    }

    fn two_agy_pools() -> Vec<ProviderPool> {
        vec![
            ProviderPool {
                name: "agy-1".into(),
                provider: "agy".into(),
                account: Some("agy1".into()),
                template: None,
                family: None,
                models: vec!["gemini-2.5-flash".into(), "gemini-2.5-pro".into()],
                tiers: BTreeMap::new(),
                limit_5h_tokens: None,
                limit_7d_tokens: None,
                max_concurrent: Some(1),
                purposes: Vec::new(),
                priority: 0,
            },
            ProviderPool {
                name: "agy-2".into(),
                provider: "agy".into(),
                account: Some("agy2".into()),
                template: None,
                family: None,
                models: vec!["gemini-2.5-flash".into(), "gemini-2.5-pro".into()],
                tiers: BTreeMap::new(),
                limit_5h_tokens: None,
                limit_7d_tokens: None,
                max_concurrent: Some(1),
                purposes: Vec::new(),
                priority: 0,
            },
        ]
    }

    fn seed_paused_item(answers: Vec<(u16, String)>) -> (Built, Arc<Mutex<Vec<String>>>) {
        let dir =
            std::env::temp_dir().join(format!("vogt-qfo-{}-{}", std::process::id(), unique()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let queue = Arc::new(Mutex::new(answers));
        let transport: crate::adapters::engine::Transport =
            Arc::new(move |url, _headers, body, method| {
                seen_c
                    .lock()
                    .unwrap()
                    .push(format!("{method} {url} {}", String::from_utf8_lossy(body)));
                queue
                    .lock()
                    .unwrap()
                    .pop()
                    .map(|(s, b)| (s, b.into_bytes()))
                    .unwrap_or((200, b"{}".to_vec()))
            });
        let client = EngineClient::new("http://engine", Some("tok".into()), Some(transport));
        let principal =
            Principal::new("service:vogt-scheduler", ActorKind::Agent, "sched").unwrap();
        let config = VogtConfig {
            data_dir: dir,
            provider_pools: two_agy_pools(),
            ..VogtConfig::default()
        };
        let built = build_context(
            config,
            Some(principal.clone()),
            Some(StepClock::new(moment())),
            Some(SequentialIds::new(None).unwrap()),
            None,
            Some(client),
            None,
            None,
        )
        .unwrap();
        let Built::StepSequential(ctx) = &built else {
            unreachable!();
        };
        ctx.declared.migrate().unwrap();
        ctx.declared.bootstrap(&principal).unwrap();
        ctx.observed.migrate().unwrap();

        let mut txn = ctx.declared.write().unwrap();
        let project = Project::new("prj-1", "vogt", "Vogt", "/nonexistent/tree", moment());
        txn.insert_project(&project).unwrap();
        let item = WorkItem {
            id: "wrk-1".into(),
            reference: "WI-1".into(),
            project_id: Some("prj-1".into()),
            project_slug: Some("vogt".into()),
            kind: WorkKind::Feature,
            title: "feature".into(),
            body: String::new(),
            state: "open".into(),
            priority: Priority::P1,
            effort: None,
            origin: Origin::Created,
            trust_state: TrustState::Unverified,
            initiative_id: None,
            assignee_actor_id: None,
            assignee_identity_ref: None,
            labels: Vec::new(),
            relations: Vec::new(),
            superseded_by: None,
            created_at: moment(),
            updated_at: moment(),
        };
        txn.insert_work_item(&item).unwrap();
        let actor = Actor {
            id: "act-ses-1".into(),
            kind: ActorKind::Agent,
            display_name: "Session ses-1".into(),
            identity_ref: "agent:session:ses-1".into(),
            disabled: false,
            created_at: moment(),
        };
        txn.insert_actor(&actor).unwrap();
        let ses = CodingSession {
            id: "ses-1".into(),
            engine_session_id: "eng-paused".into(),
            project_id: "prj-1".into(),
            work_item_id: Some("wrk-1".into()),
            actor_id: "act-ses-1".into(),
            cwd: "/nonexistent/tree".into(),
            template: Some("agy".into()),
            model: Some("gemini-2.5-pro".into()),
            effort: None,
            reason: "initial".into(),
            purpose: Some("implement".into()),
            started_by_session: None,
            started_by_kind: Some("person".into()),
            started_at: moment(),
            stopped_at: None,
        };
        txn.insert_session(&ses).unwrap();
        txn.commit().unwrap();
        (built, seen)
    }

    #[test]
    fn quota_paused_worker_fails_over_to_pool_with_headroom_and_is_idempotent() {
        let paused_list = json!({
            "sessions": [{
                "id": "eng-paused",
                "name": "paused",
                "activity": "idle",
                "cwd": "/nonexistent/tree",
                "alive": true,
                "autopilot": true,
                "role": "worker",
                "template": "agy",
                "account": "agy1",
                "quota_paused": {
                    "message": "Individual quota reached",
                    "pool": "agy",
                    "resumes_at": "2099-01-01T00:00:00Z",
                    "since": "2026-01-03T00:00:00Z"
                }
            }],
            "hidden_count": 0
        })
        .to_string();
        // LIFO answers:
        // 1. settle_quota_paused -> GET /api/sessions (paused_list)
        // 2. start_session -> POST /api/sessions (eng-replacement)
        // 3. hibernate -> POST /api/sessions/eng-paused/hibernate
        // 4. second pass -> GET /api/sessions (paused_list) -> skipped because newer session exists
        let (built, seen) = seed_paused_item(vec![
            (200, paused_list.clone()),
            (
                200,
                r#"{"id":"eng-paused","name":"paused","activity":"hibernated","cwd":"/nonexistent/tree","alive":false}"#.to_string(),
            ),
            (
                200,
                r#"{"id":"eng-replacement","name":"rep","cwd":"/nonexistent/tree"}"#.to_string(),
            ),
            (200, paused_list),
        ]);
        let Built::StepSequential(ctx) = &built else {
            unreachable!();
        };

        let first = settle_quota_paused(ctx).expect("failover pass");
        assert_eq!(first.handoffs_written, ["WI-1"]);
        assert_eq!(first.failed_over.len(), 1);
        assert_eq!(first.failed_over[0].from_pool, "agy-1");
        assert_eq!(first.failed_over[0].to_pool, "agy-2");

        let sent = seen.lock().unwrap().join("\n");
        assert!(sent.contains(r#""account":"agy2""#), "{sent}");
        assert!(sent.contains("/hibernate"), "{sent}");

        let events = ctx
            .declared
            .read()
            .unwrap()
            .list_events(0, 50, None)
            .unwrap();
        assert!(
            events.iter().any(|ev| ev.kind == FAILOVER_OP),
            "expected audited {FAILOVER_OP} event"
        );

        // Second pass is idempotent: does nothing.
        let second = settle_quota_paused(ctx).expect("second pass");
        assert!(second.failed_over.is_empty());
        assert!(second.handoffs_written.is_empty());
    }

    #[test]
    fn quota_paused_worker_is_skipped_when_no_alternative_pool_has_headroom() {
        let all_busy = json!({
            "sessions": [
                {
                    "id": "eng-paused",
                    "name": "paused",
                    "activity": "idle",
                    "cwd": "/nonexistent/tree",
                    "alive": true,
                    "role": "worker",
                    "template": "agy",
                    "account": "agy1",
                    "quota_paused": {
                        "message": "Individual quota reached",
                        "pool": "agy",
                        "resumes_at": "2099-01-01T00:00:00Z",
                        "since": "2026-01-03T00:00:00Z"
                    }
                },
                {
                    "id": "eng-busy",
                    "name": "busy",
                    "activity": "running",
                    "cwd": "/nonexistent/tree",
                    "alive": true,
                    "role": "worker",
                    "template": "agy",
                    "account": "agy2"
                }
            ],
            "hidden_count": 0
        })
        .to_string();
        let (built, _seen) = seed_paused_item(vec![(200, all_busy)]);
        let Built::StepSequential(ctx) = &built else {
            unreachable!();
        };
        let settled = settle_quota_paused(ctx).expect("failover pass");
        assert!(settled.failed_over.is_empty());
        assert_eq!(settled.skipped.len(), 1);
        assert!(settled.skipped[0].1.contains("agy-2"));
        assert!(settled.skipped[0].1.contains("max_concurrent"));
    }
}
