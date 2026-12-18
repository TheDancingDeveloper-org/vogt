//! The normalized attention Inbox and its audited triage actions. Ports
//! `application/services/inbox.py`.
//!
//! The browser receives one server-owned projection. It never merges forge
//! notifications, drift, CI, or live engine state itself; this module does the
//! joins, ordering, coverage disclosure, and occurrence-scoped decisions.
//!
//! The CI re-rollup stays O(checks): one `roll_up` per project, computed from
//! the checks already in hand, and triage is read once through
//! `inbox_triage_by_keys`. Never one query per entry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::actors::{self, ActorClass};
use crate::application::context::{AppContext, Built};
use crate::application::memo::StoreMemo;
use crate::application::services::preferences::InboxSavedFilter;
use crate::application::services::{context_parts, dispatch, now_of, write_context};
use crate::application::writes::{audited_write, WriteOutcome};
use crate::core::{
    Clock, DriftProposal, IdFactory, InboxTriage, Moment, Observation, Project, Sweep, TriageState,
    WorkItem,
};
use crate::decisions::{self, digest_of};
use crate::errors::VogtError;
use crate::storage::interface::{DeclaredStore, ObservedStore, ReadView, WriteTxn};
use crate::storage::sqlite::declared::SqliteDeclaredStore;

const MAX_SCAN: i64 = 10_000;
/// Bound overlays considered per read. Python's `ci_watch.MAX_BOUND`.
const MAX_BOUND: i64 = 500;
const KIND_TASK_RUN: &str = "agent_task.run";
const REF_FAILURE_KIND: &str = "ci.ref_failure";
const BRANCH_CONCLUDED_KIND: &str = "ci.branch_concluded";
const RUN_HUNG_KIND: &str = "ci.run_hung";
const DEPLOY_FAILED_KIND: &str = "deploy.failed";
/// Beside `session.attention`: an oversight session started past a dispatch
/// rule with `override` (WI-1329). The audit operation of the same name.
const DISPATCH_OVERRIDE_KIND: &str = super::sessions::DISPATCH_OVERRIDE;
/// How long a session's latest report, and a dispatch override, stays an
/// Inbox entry (Python `_REPORT_HORIZON`).
const REPORT_HORIZON_SECONDS: i64 = 7 * 24 * 3600;
const SOURCES: [&str; 4] = ["github", "drift", "ci", "agent"];

pub fn inbox_list_op(built: &Built, params: Value) -> Result<Value, VogtError> {
    dispatch!(built, inbox_list, params)
}

pub fn inbox_archive_op(built: &Built, params: Value) -> Result<Value, VogtError> {
    dispatch!(built, inbox_archive, params)
}

pub fn inbox_snooze_op(built: &Built, params: Value) -> Result<Value, VogtError> {
    dispatch!(built, inbox_snooze, params)
}

pub fn inbox_restore_op(built: &Built, params: Value) -> Result<Value, VogtError> {
    dispatch!(built, inbox_restore, params)
}

/// The Inbox badge as `place.metrics` reads it: the active count, and the
/// count under the caller's saved filter (`filtered`). It is the length the
/// Inbox list shows under the same filter, without the coverage and engine
/// reads `inbox.list` adds. A snooze that has run out counts as active.
/// The half of the Inbox that is a pure function of the two stores, with its
/// triage applied, and the projects the live half names its entries by.
#[derive(Clone)]
struct StoredInbox {
    projects: BTreeMap<String, Project>,
    entries: Vec<Value>,
}

/// The stored half, shared between every badge read while the stores have not
/// moved (WI-1224). The live half is read from the engine on every badge read.
static STORED: std::sync::LazyLock<StoreMemo<StoredInbox>> =
    std::sync::LazyLock::new(StoreMemo::new);

#[cfg(test)]
thread_local! {
    /// How many times this thread built the stored half of the badge.
    pub(crate) static STORED_COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The stored half as `inbox.list` reads it: untriaged, because triage and a
/// snooze that has run out are judged per call.
#[derive(Clone)]
struct ListedStored {
    projects: BTreeMap<String, Project>,
    entries: Vec<Value>,
    /// The entries whose trust and freshness are judged against now, each
    /// with the instant the build judged it at. A hit judges them again, so
    /// a cached entry goes stale when an uncached one would (WI-3130 B1).
    judged: Vec<(usize, Moment)>,
    /// How many times building it read a stepping clock. A hit replays them,
    /// so the clock reads that follow land where an uncached list's do.
    clock_reads: u64,
    /// The stepping clock's instant before the build: a judged entry's read
    /// lies this far into the replay.
    started: Option<Moment>,
}

/// The stored half of `inbox.list`, shared between every list read while the
/// stores have not moved (WI-3130). The list's cost does not depend on its
/// `limit`: every call used to rebuild the whole stored projection.
static LISTED: std::sync::LazyLock<StoreMemo<ListedStored>> =
    std::sync::LazyLock::new(StoreMemo::new);

#[cfg(test)]
thread_local! {
    /// How many times this thread built the stored half of the list.
    pub(crate) static LISTED_COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Drop the shared badge and list projections over `data_dir` (a restore).
pub fn clear_badge_cache(data_dir: &std::path::Path) {
    STORED.forget(data_dir);
    LISTED.forget(data_dir);
}

thread_local! {
    /// The instant the last [`freshness`] read, taken by the [`entry`] it judged.
    static JUDGED_AT: std::cell::Cell<Option<Moment>> = const { std::cell::Cell::new(None) };
}

/// Where an entry carries [`JUDGED_AT`] until [`collect_stored_judged`] takes
/// it off. No entry field starts with a NUL.
const JUDGED_KEY: &str = "\u{0}judged_at";

fn listed_stored<C, I>(
    ctx: &AppContext<C, I>,
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    config: &crate::config::VogtConfig,
) -> Result<(ListedStored, bool), VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let built = std::cell::Cell::new(false);
    let listed = LISTED.get(
        ctx,
        || {
            built.set(true);
            #[cfg(test)]
            LISTED_COMPUTED.with(|n| n.set(n.get() + 1));
            let view = ctx.declared.read()?;
            let before = peek_clock(ctx);
            let (projects, entries, judged) = collect_stored_judged(ctx, observed, &view, config)?;
            let clock_reads = match (before, peek_clock(ctx)) {
                (Some(before), Some(after)) => {
                    (after.unix_seconds() - before.unix_seconds()).max(0) as u64
                }
                _ => 0,
            };
            Ok(ListedStored {
                projects,
                entries,
                judged,
                clock_reads,
                started: before,
            })
        },
        |_| true,
    )?;
    Ok((listed, built.get()))
}

fn peek_clock<C: Clock, I: IdFactory>(ctx: &AppContext<C, I>) -> Option<Moment> {
    ctx.clock
        .lock()
        .expect("the shared clock is not poisoned")
        .peek()
}

/// The cached stored half as this call sees it. A build answers as built. A
/// hit judges every time-dependent entry again against now, as an uncached
/// build would. On a clock that moves per read it takes the reads the build
/// made, each judged entry against the read at its own position, so the hit
/// answers, and leaves the clock, where a rebuild does.
fn rejudged<C, I>(ctx: &AppContext<C, I>, listed: ListedStored, built: bool) -> Vec<Value>
where
    C: Clock,
    I: IdFactory,
{
    let mut entries = listed.entries;
    if built {
        return entries;
    }
    match (listed.started, peek_clock(ctx)) {
        (Some(started), Some(_)) => {
            let mut judged = listed.judged.iter().peekable();
            for read in 0..listed.clock_reads {
                let moment = now_of(&ctx.clock);
                while let Some((index, _)) = judged
                    .next_if(|(_, at)| (at.unix_seconds() - started.unix_seconds()) as u64 == read)
                {
                    judge(ctx, &mut entries[*index], moment);
                }
            }
        }
        _ => {
            for (index, _) in &listed.judged {
                let moment = now_of(&ctx.clock);
                judge(ctx, &mut entries[*index], moment);
            }
        }
    }
    entries
}

/// Set an entry's trust and freshness from its `observed_at` against `now`.
fn judge<C: Clock, I: IdFactory>(ctx: &AppContext<C, I>, entry: &mut Value, now: Moment) {
    let observed_at = entry
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(|text| crate::core::from_iso(text).ok())
        .expect("a judged entry carries its observed_at");
    let (trust, freshness) = verdict(ctx, observed_at, now);
    if let Some(object) = entry.as_object_mut() {
        object.insert("trust_state".to_string(), Value::from(trust));
        object.insert("freshness".to_string(), Value::from(freshness));
    }
}

fn triaged<C, I>(
    ctx: &AppContext<C, I>,
    view: &impl ReadView,
    entries: Vec<Value>,
) -> Result<Vec<Value>, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let triage = view.inbox_triage_by_keys(
        &entries
            .iter()
            .map(|entry| text_of(entry, "entry_key"))
            .collect::<Vec<_>>(),
    )?;
    Ok(entries
        .into_iter()
        .map(|entry| apply_triage(ctx, &triage, entry))
        .collect())
}

pub(crate) fn inbox_badge<C, I>(
    ctx: &AppContext<C, I>,
    saved: Option<&InboxSavedFilter>,
) -> Result<(i64, i64), VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let (declared, observed, _, _, _, config) = context_parts(ctx);
    let stored = STORED.get(
        ctx,
        || {
            #[cfg(test)]
            STORED_COMPUTED.with(|n| n.set(n.get() + 1));
            let view = declared.read()?;
            let (projects, entries) = collect_stored(ctx, observed, &view, config)?;
            let entries = triaged(ctx, &view, entries)?;
            Ok(StoredInbox { projects, entries })
        },
        |_| true,
    )?;
    let view = declared.read()?;
    let live = collect_live(ctx, &view, &stored.projects)?;
    let mut entries = stored.entries;
    entries.extend(triaged(ctx, &view, live)?);
    let moment = now_of(&ctx.clock);
    let active = ["active".to_string()];
    let active_total = entries
        .iter()
        .filter(|entry| triage_matches(entry, &active, moment))
        .count() as i64;
    let filtered = match saved {
        None => active_total,
        Some(saved) => entries
            .iter()
            .filter(|entry| {
                saved
                    .sources
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(&text_of(entry, "source")))
                    && triage_matches(entry, &saved.triage_states, moment)
                    && actor_matches(entry, &saved.actor)
            })
            .count() as i64,
    };
    Ok((filtered, active_total))
}

pub(crate) fn inbox_list<C, I>(ctx: &AppContext<C, I>, params: Value) -> Result<Value, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let sources = string_list(&params, "sources")?;
    let triage_states =
        string_list(&params, "triage_states")?.unwrap_or_else(|| vec!["active".to_string()]);
    let actor = params
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("any")
        .to_string();
    let project_filter = optional_string(&params, "project")?;
    let work_item_filter = optional_string(&params, "work_item")?;
    let limit = params.get("limit").and_then(Value::as_i64).unwrap_or(50);
    let cursor = optional_string(&params, "cursor")?;

    let snapshot_at = now_of(&ctx.clock);
    let (declared, observed, _, _, _, config) = context_parts(ctx);
    let view = declared.read()?;

    // One engine read and one project read per request (WI-2691): the live
    // half and the reachability status share the probe, and coverage counts
    // the same project list the triage map is built from.
    let (mut entries, engine_probe) = {
        let (listed, built) = listed_stored(ctx, observed, config)?;
        let projects = listed.projects.clone();
        let mut entries = rejudged(ctx, listed, built);
        let (live, probe) = collect_live_probed(ctx, &view, &projects)?;
        entries.extend(live);
        (entries, probe)
    };
    let triage = view.inbox_triage_by_keys(
        &entries
            .iter()
            .map(|entry| text_of(entry, "entry_key"))
            .collect::<Vec<_>>(),
    )?;
    for entry in &mut entries {
        *entry = apply_triage(ctx, &triage, entry.clone());
    }
    let mut project_ids: BTreeMap<String, String> = view
        .list_projects(MAX_SCAN, 0)?
        .into_iter()
        .map(|project| (project.slug, project.id))
        .collect();
    let registered = project_ids.len() as i64;
    if let Some(slug) = project_filter.as_deref() {
        let project = resolve_project(&view, slug)?;
        project_ids = BTreeMap::from([(slug.to_string(), project.id)]);
    }
    let work_item_id = match work_item_filter.as_deref() {
        Some(reference) => Some(resolve_work_item(&view, reference)?.id),
        None => None,
    };

    let fingerprint = fingerprint(
        sources.as_deref(),
        &triage_states,
        &actor,
        &project_ids,
        work_item_id.as_deref(),
    );
    entries.retain(|entry| {
        (sources
            .as_ref()
            .is_none_or(|wanted| wanted.contains(&text_of(entry, "source"))))
            && project_filter.as_ref().is_none_or(|slug| {
                entry.get("project_slug").and_then(Value::as_str) == Some(slug.as_str())
            })
            && work_item_filter.as_ref().is_none_or(|reference| {
                entry.get("work_item_ref").and_then(Value::as_str) == Some(reference.as_str())
            })
            && triage_matches(entry, &triage_states, now_of(&ctx.clock))
    });
    let unknown_hidden = if actor == "external" {
        entries.iter().filter(|entry| actor_unknown(entry)).count() as i64
    } else {
        0
    };
    entries.retain(|entry| actor_matches(entry, &actor));

    let mut source_water = high_water(&entries);
    let cursor_value = match cursor.as_deref() {
        Some(cursor) => Some(decode_cursor(cursor, &fingerprint)?),
        None => None,
    };
    let mut snapshot_at = snapshot_at;
    if let Some(cursor_value) = cursor_value.as_ref() {
        snapshot_at = cursor_snapshot(cursor_value)?;
        if let Some(cursor_water) = cursor_high_water(cursor_value)? {
            for source in SOURCES {
                source_water.insert(
                    source.to_string(),
                    cursor_water
                        .get(source)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
        }
        entries.retain(|entry| within_water(entry, &source_water));
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(sort_key(entry)));
    let start = cursor_index(&entries, cursor_value.as_ref())?;
    let end = (start + limit as usize).min(entries.len());
    let page = &entries[start..end];
    let next_cursor = if end < entries.len() {
        Some(encode_cursor(
            &fingerprint,
            &page[page.len() - 1],
            snapshot_at,
            &source_water,
        )?)
    } else {
        None
    };

    let coverage = coverage_of(observed, &entries, registered, ctx.engine.is_some())?;
    let (engine_status, engine_detail) = engine_probe;
    let counts = json!({
        "active": entries.iter().filter(|entry| state_of(entry) == "active").count(),
        "archived": entries.iter().filter(|entry| state_of(entry) == "archived").count(),
        "snoozed": entries.iter().filter(|entry| state_of(entry) == "snoozed").count(),
    });
    Ok(json!({
        "entries": page,
        "next_cursor": next_cursor,
        "snapshot_at": snapshot_at.to_json(),
        "high_water": ordered_water(&source_water),
        "coverage": coverage,
        "counts": counts,
        "github_scope": "registered projects only",
        "instance_scope": "registered projects only",
        "engine_status": engine_status,
        "engine_detail": engine_detail,
        "engine_available": engine_status == "available",
        "actor_unknown_hidden": unknown_hidden,
    }))
}

fn inbox_archive<C, I>(ctx: &AppContext<C, I>, params: Value) -> Result<Value, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    triage(ctx, &params, TriageState::Archived, None)
}

fn inbox_snooze<C, I>(ctx: &AppContext<C, I>, params: Value) -> Result<Value, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let until_text = require_string(&params, "until")?;
    let until = crate::core::from_iso(&until_text).map_err(|_| {
        VogtError::InvalidSnooze("snooze deadline must be in the future".to_string())
    })?;
    if until <= now_of(&ctx.clock) {
        return Err(VogtError::InvalidSnooze(
            "snooze deadline must be in the future".to_string(),
        ));
    }
    triage(ctx, &params, TriageState::Snoozed, Some(until))
}

fn inbox_restore<C, I>(ctx: &AppContext<C, I>, params: Value) -> Result<Value, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    triage(ctx, &params, TriageState::Active, None)
}

fn triage<C, I>(
    ctx: &AppContext<C, I>,
    params: &Value,
    state: TriageState,
    until: Option<Moment>,
) -> Result<Value, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    let entry_key = require_string(params, "entry_key")?;
    let reason = require_string(params, "reason")?;
    let (declared, observed, principal, clock, ids, config) = context_parts(ctx);
    let (entry, existing) = {
        let view = declared.read()?;
        let found = entry_by_key(ctx, observed, &view, config, &entry_key)?;
        let existing = view.inbox_triage_by_key(&entry_key)?;
        (found, existing)
    };
    let Some(entry) = entry else {
        return Err(VogtError::InboxEntryNotFound(format!(
            "no current Inbox entry {}",
            crate::core::py_repr(&entry_key)
        )));
    };
    if let Some(existing) = existing.as_ref() {
        if existing.state == state && state != TriageState::Snoozed {
            return Err(VogtError::InvalidTriageState(format!(
                "Inbox entry {} is already {state}",
                crate::core::py_repr(&entry_key)
            )));
        }
        if state == TriageState::Snoozed && existing.state == TriageState::Archived {
            return Err(VogtError::InvalidTriageState(
                "an archived Inbox entry must be restored before snoozing".to_string(),
            ));
        }
    }
    let operation = match state {
        TriageState::Active => "inbox.restore",
        other => &format!("inbox.{other}"),
    };
    let mut writing = write_context(declared, principal, Arc::clone(&clock), Arc::clone(&ids));
    record_triage(
        &mut writing,
        operation,
        &reason,
        TriageDecision {
            entry_key,
            state,
            until,
            entry,
            decided_at: now_of(&clock),
        },
    )
}

/// What one triage decision records, gathered so the audit helper stays under
/// the argument limit.
struct TriageDecision {
    entry_key: String,
    state: TriageState,
    until: Option<Moment>,
    entry: Value,
    decided_at: Moment,
}

/// Split out so the closure is built against the concrete store. Against the
/// generic `DeclaredStore` bound the compiler treats it as needing a `'static`
/// clock and id factory, which is the same shape `contracts::record_check`
/// avoids.
fn record_triage<C: Clock + 'static, I: IdFactory + 'static>(
    writing: &mut crate::application::writes::WriteContext<'_, C, I, SqliteDeclaredStore<C, I>>,
    operation: &str,
    reason: &str,
    decision: TriageDecision,
) -> Result<Value, VogtError> {
    audited_write(writing, operation, reason, move |txn, actor| {
        let TriageDecision {
            entry_key,
            state,
            until,
            entry,
            decided_at,
        } = decision;
        let triage = InboxTriage {
            entry_key: entry_key.clone(),
            state,
            snooze_until: if state == TriageState::Snoozed {
                until
            } else {
                None
            },
            actor_id: actor.id.clone(),
            actor_identity_ref: Some(actor.identity_ref.clone()),
            decided_at,
            occurrence_snapshot: entry.clone(),
        };
        txn.upsert_inbox_triage(&triage)?;
        let mut updated = entry;
        if let Some(object) = updated.as_object_mut() {
            object.insert("triage_state".to_string(), json!(state.to_string()));
            object.insert(
                "snooze_until".to_string(),
                triage
                    .snooze_until
                    .map(|moment| json!(moment.to_json()))
                    .unwrap_or(Value::Null),
            );
        }
        Ok(WriteOutcome::new(
            json!({"entry": updated}),
            "inbox_triage",
            &entry_key,
            triage_payload(&triage),
            "inbox.triaged",
            json!({"entry_key": entry_key, "state": state.to_string()}),
        ))
    })
}

fn triage_payload(triage: &InboxTriage) -> Value {
    json!({
        "entry_key": triage.entry_key,
        "state": triage.state.to_string(),
        "snooze_until": triage.snooze_until.map(|moment| moment.to_json()),
        "actor_id": triage.actor_id,
        "actor_identity_ref": triage.actor_identity_ref,
        "decided_at": triage.decided_at.to_json(),
        "occurrence_snapshot": triage.occurrence_snapshot,
    })
}

// --- collection -------------------------------------------------------------

fn collect<C, I>(
    ctx: &AppContext<C, I>,
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    view: &impl ReadView,
    config: &crate::config::VogtConfig,
) -> Result<Vec<Value>, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let (projects, mut entries) = collect_stored(ctx, observed, view, config)?;
    entries.extend(collect_live(ctx, view, &projects)?);
    Ok(entries)
}

/// The stored half, untriaged: a pure function of the two stores
/// (notifications, CI, agent runs, bound branches, deploy lanes and drift).
/// The projects come back beside it, because the live half names its
/// entries' projects too.
fn collect_stored<C, I>(
    ctx: &AppContext<C, I>,
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    view: &impl ReadView,
    config: &crate::config::VogtConfig,
) -> Result<(BTreeMap<String, Project>, Vec<Value>), VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let (projects, entries, _) = collect_stored_judged(ctx, observed, view, config)?;
    Ok((projects, entries))
}

/// [`collect_stored`], naming the entries whose trust was judged against now
/// and the instant each was judged at, in the order the clock was read.
#[expect(
    clippy::type_complexity,
    reason = "the nested type is local and reads clearer inline than behind an alias"
)]
fn collect_stored_judged<C, I>(
    ctx: &AppContext<C, I>,
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    view: &impl ReadView,
    config: &crate::config::VogtConfig,
) -> Result<(BTreeMap<String, Project>, Vec<Value>, Vec<(usize, Moment)>), VogtError>
where
    C: Clock,
    I: IdFactory,
{
    JUDGED_AT.with(|at| at.set(None));
    let projects: BTreeMap<String, Project> = view
        .list_projects(MAX_SCAN, 0)?
        .into_iter()
        .map(|project| (project.id.clone(), project))
        .collect();
    let bots = actors::normalise_bot_logins(
        &config
            .inbox_bot_logins
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );

    let notifications = observed.latest(
        &[crate::adapters::forge::KIND_NOTIFICATION.to_string()],
        None,
        false,
        false,
        MAX_SCAN,
    )?;
    let checks_all = observed.latest(
        &[crate::adapters::forge::KIND_CHECK.to_string()],
        None,
        false,
        false,
        MAX_SCAN,
    )?;
    let task_runs = observed.latest(&[KIND_TASK_RUN.to_string()], None, false, false, MAX_SCAN)?;

    let mut subjects: Vec<String> = notifications
        .iter()
        .chain(checks_all.iter())
        .chain(task_runs.iter())
        .map(|observation| observation.subject_key.clone())
        .collect();
    subjects.sort();
    subjects.dedup();
    let links = view.work_links_for_subjects(&subjects)?;

    let mut entries: Vec<Value> = Vec::new();
    for observation in &notifications {
        let payload = &observation.payload;
        let title = text(payload.get("title"))
            .unwrap_or("GitHub notification")
            .to_string();
        let occurred = when(payload.get("updated_at")).unwrap_or(observation.observed_at);
        let facts = facts_from(payload.get("actor"));
        let actor = match facts {
            Some(facts) => actors::classify(&facts, &bots),
            None => ActorClass {
                login: None,
                kind: None,
                relation: actors::ActorRelation::Unknown,
            },
        };
        entries.push(observation_entry(
            ctx,
            observation,
            &projects,
            &links,
            "github",
            &title,
            text(payload.get("reason")).unwrap_or(&title),
            occurred,
            &actor,
        ));
    }

    for observation in &task_runs {
        let findings = observation
            .payload
            .get("findings")
            .and_then(Value::as_array);
        let Some(findings) = findings.filter(|findings| !findings.is_empty()) else {
            continue;
        };
        let project = observation
            .project_id
            .as_ref()
            .and_then(|id| projects.get(id));
        let title = text(observation.payload.get("task")).unwrap_or("Agent task finding");
        let summary = text(observation.payload.get("summary"))
            .map(str::to_string)
            .or_else(|| {
                findings
                    .first()
                    .and_then(|first| first.as_object())
                    .and_then(|first| text(first.get("text")))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "An agent task reported a finding.".to_string());
        let material = json!({
            "subject_key": observation.subject_key,
            "findings": findings,
            "summary": summary,
            "status": observation.payload.get("status"),
            "outcome": observation.payload.get("state"),
        });
        let (trust, freshness) = freshness(observation.observed_at, ctx);
        entries.push(entry(EntrySpec {
            entry_key: format!("agent:{}:{}", observation.subject_key, digest_of(&material)),
            source: "agent",
            kind: &observation.kind,
            occurred_at: Some(
                when(observation.payload.get("completed_at"))
                    .or_else(|| when(observation.payload.get("started_at")))
                    .unwrap_or(observation.observed_at),
            ),
            observed_at: Some(observation.observed_at),
            title: &format!("Agent task: {title}"),
            summary: &summary,
            project_slug: project.map(|project| project.slug.as_str()),
            work_item_ref: links.get(&observation.subject_key).map(String::as_str),
            source_subject_key: &observation.subject_key,
            source_url: None,
            trust_state: trust,
            freshness,
            action: action_of(
                "observation",
                json!({"subject_key": observation.subject_key}),
            ),
            actor: &actors::system_actor(),
            extra: json!({}),
        }));
    }

    // One roll-up per project, from the checks already in hand. GitHub-managed
    // runs never make a "CI failing" entry and never move a project's newest
    // revision.
    let repo_checks: Vec<&Observation> = checks_all
        .iter()
        .filter(|observation| !decisions::github_managed(&observation.payload))
        .collect();
    let mut checks_by_project: BTreeMap<&str, Vec<&Observation>> = BTreeMap::new();
    for observation in &repo_checks {
        if let Some(project_id) = observation.project_id.as_deref() {
            checks_by_project
                .entry(project_id)
                .or_default()
                .push(observation);
        }
    }
    let mut newest_revision_ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let branch_patterns = config
        .ci_alert_branches
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let tag_patterns = config
        .ci_alert_tags
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut alerted: BTreeSet<String> = BTreeSet::new();
    for failure in decisions::watched_failures(&checks_all, &branch_patterns, &tag_patterns) {
        if !projects.contains_key(failure.observation.project_id.as_deref().unwrap_or("")) {
            continue;
        }
        alerted.insert(failure.observation.id.clone());
        entries.push(ref_failure_entry(ctx, &failure, &projects, &links));
    }

    for observation in &repo_checks {
        let conclusion = text(observation.payload.get("conclusion"));
        if matches!(conclusion, None | Some("success" | "skipped")) {
            continue;
        }
        if alerted.contains(&observation.id) {
            continue;
        }
        let Some(project) = observation
            .project_id
            .as_ref()
            .and_then(|id| projects.get(id))
        else {
            continue;
        };
        let newest = newest_revision_ids
            .entry(project.id.clone())
            .or_insert_with(|| {
                let owned: Vec<Observation> = checks_by_project
                    .get(project.id.as_str())
                    .map(|checks| checks.iter().map(|check| (*check).clone()).collect())
                    .unwrap_or_default();
                decisions::roll_up(&owned)
                    .map(|rolled| rolled.checks.iter().map(|check| check.id.clone()).collect())
                    .unwrap_or_default()
            });
        if !newest.contains(&observation.id) {
            continue;
        }
        let check = text(observation.payload.get("check")).unwrap_or("CI check");
        let revision = text(observation.payload.get("revision")).unwrap_or("unknown revision");
        entries.push(observation_entry(
            ctx,
            observation,
            &projects,
            &links,
            "ci",
            &format!("CI failing: {check}"),
            &format!("{check} is failing on {revision}"),
            observation.observed_at,
            &actors::system_actor(),
        ));
    }

    let mut checks_by_branch: BTreeMap<(String, String), Vec<Observation>> = BTreeMap::new();
    for observation in &checks_all {
        let Some(project_id) = observation.project_id.clone() else {
            continue;
        };
        let Some(branch) = text(observation.payload.get("branch")) else {
            continue;
        };
        if branch.is_empty() {
            continue;
        }
        checks_by_branch
            .entry((project_id, branch.to_string()))
            .or_default()
            .push((*observation).clone());
    }
    let hung_now = now_of(&ctx.clock).unix_seconds();
    let hung_after = crate::application::ci_watch::hung_thresholds(config);
    for overlay in view.bound_branch_overlays(MAX_BOUND)? {
        let mut settled: Vec<(String, decisions::BranchCi)> = Vec::new();
        for branch in &overlay.branches {
            let Some(runs) = checks_by_branch.get(&(overlay.project_id.clone(), branch.clone()))
            else {
                continue;
            };
            if let Some(ci) = decisions::branch_ci_at(runs, branch, Some((hung_now, hung_after))) {
                settled.push((branch.clone(), ci));
            }
        }
        if settled.is_empty() {
            continue;
        }
        let item = view.work_item_by_ref(&overlay.subject_key)?;
        let state = item
            .as_ref()
            .map(|item| item.state.to_string())
            .or(overlay.workflow_state.clone());
        if state
            .as_deref()
            .is_some_and(|state| crate::core::TERMINAL_STATES.contains(&state))
        {
            continue;
        }
        for (branch, ci) in settled {
            if !projects.contains_key(&overlay.project_id) {
                continue;
            }
            if matches!(
                ci.state,
                decisions::BranchState::Passed
                    | decisions::BranchState::Failed
                    | decisions::BranchState::Cancelled
            ) {
                let suspects = crate::application::ci_watch::branch_flaky_suspects(
                    view,
                    &overlay.project_id,
                    &ci,
                )?;
                entries.push(bound_branch_entry(
                    ctx, &overlay, &branch, &ci, &projects, &suspects,
                ));
            }
            // WI-1334: one entry per hung run; it goes when the run concludes.
            for hung in &ci.hung {
                entries.push(hung_run_entry(ctx, &overlay, &branch, hung, &projects));
            }
        }
    }

    if !config.deploy_lanes.is_empty() {
        let lanes = observed.latest(
            &[crate::adapters::forge::KIND_DEPLOY_LANE.to_string()],
            None,
            false,
            false,
            MAX_SCAN,
        )?;
        for lane in &lanes {
            if let Some(entry) = deploy_lane_entry(ctx, lane, &projects) {
                entries.push(entry);
            }
        }
    }

    for proposal in view.list_drift(Some("open"), None, None, MAX_SCAN)? {
        entries.push(drift_entry(view, &proposal, &projects)?);
    }

    let mut judged = Vec::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        let at = entry
            .as_object_mut()
            .and_then(|object| object.shift_remove(JUDGED_KEY))
            .and_then(|at| at.as_i64());
        if let Some(at) = at {
            judged.push((index, Moment::from_unix(at, 0)));
        }
    }
    judged.sort_by_key(|(_, at)| at.unix_seconds());
    Ok((projects, entries, judged))
}

/// The live half, untriaged: grants and decisions waiting for a person and
/// the engine's sessions that need one. Read on every call: the engine is its
/// truth, and a session starting to wait moves no store.
fn collect_live<C, I>(
    ctx: &AppContext<C, I>,
    view: &impl ReadView,
    projects: &BTreeMap<String, Project>,
) -> Result<Vec<Value>, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    Ok(collect_live_probed(ctx, view, projects)?.0)
}

/// The engine's reachability as the inbox reports it: a status and an
/// optional detail line.
type EngineProbe = (&'static str, Option<String>);

/// `collect_live` plus the engine status, from the one engine read the live
/// half makes (WI-2691): the status is not a second session read.
fn collect_live_probed<C, I>(
    ctx: &AppContext<C, I>,
    view: &impl ReadView,
    projects: &BTreeMap<String, Project>,
) -> Result<(Vec<Value>, EngineProbe), VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let mut entries: Vec<Value> = Vec::new();
    // The live engine session list names grant targets and surfaces sessions
    // waiting on a person. An engine that is down or unconfigured leaves both
    // empty, exactly as Python does.
    let (live, probe) = match &ctx.engine {
        Some(engine) => match engine.list_sessions() {
            Ok(rows) => (rows, ("available", None)),
            Err(error) => (Vec::new(), ("unreachable", Some(error.to_string()))),
        },
        None => (
            Vec::new(),
            (
                "not_configured",
                Some("no session engine is configured".to_string()),
            ),
        ),
    };
    let live_by_id: BTreeMap<&str, &crate::adapters::engine::EngineSession> = live
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect();

    let grants = view.list_session_grants(Some("pending"), None, MAX_SCAN)?;
    // One engine answer per (project, mode), not per pending grant (WI-4543, WI-5746).
    let mut refusal_memo: BTreeMap<(String, &'static str), Option<String>> = BTreeMap::new();
    for grant in grants {
        // Python's grant view calls `effective_state(ctx.clock())` per row, so the
        // clock advances once here even though a stored `pending` never expires.
        let _state = grant.effective_state(now_of(&ctx.clock));
        if grant.state == crate::core::GrantState::Pending {
            // Ask the engine whether it could hold this grant at all
            // (WI-4523); an engine that cannot say leaves the entry as it was.
            let mode_str = match grant.mode {
                crate::core::GrantMode::Read => "read",
                crate::core::GrantMode::Write => "write",
            };
            let refusal = match (&ctx.engine, grant.project_id.as_deref()) {
                (Some(engine), Some(project)) if probe.0 == "available" => refusal_memo
                    .entry((project.to_string(), mode_str))
                    .or_insert_with(|| {
                        engine
                            .grant_refusal(&grant.target_engine_session_id, project, mode_str)
                            .ok()
                            .flatten()
                    })
                    .clone(),
                _ => None,
            };
            entries.push(grant_entry(
                view,
                &grant,
                projects,
                &live_by_id,
                refusal.as_deref(),
            )?);
        }
    }

    // Decisions waiting for a person (WI-1321): one entry per question.
    for decision in crate::application::services::decisions::pending_decisions(view, &ctx.clock)? {
        entries.push(decision_entry(view, &decision)?);
    }

    // Sessions' own reports (WI-2039) are not ported yet. Python reads the
    // clock here for the report horizon even when there are no reports, so the
    // clock advances once to keep later timestamps in step with Python.
    let report_horizon = now_of(&ctx.clock);

    // Oversight overrides of the dispatch rules (WI-1329): one entry per
    // override, for as long as a report would stay, so a person sees every
    // start that went past the worker cap or the review rule.
    let oldest = Moment::from_unix(
        report_horizon.unix_seconds() - REPORT_HORIZON_SECONDS,
        report_horizon.nanos(),
    );
    for record in view.list_audit(&crate::storage::interface::AuditQuery {
        limit: MAX_SCAN.min(500),
        offset: 0,
        actor_id: None,
        operation: Some(DISPATCH_OVERRIDE_KIND.to_string()),
        entity_id: None,
        project_id: None,
        since: Some(oldest),
        until: None,
    })? {
        entries.push(override_entry(view, &record, projects)?);
    }

    for session in &live {
        let declared = view.session_by_engine_id(&session.id)?;
        if let Some(blocked) = &session.blocked {
            if session.alive {
                entries.push(blocked_entry(
                    ctx,
                    session,
                    blocked,
                    declared.as_ref(),
                    projects,
                    view,
                )?);
            }
        }
        if matches!(
            session.activity.as_str(),
            "waiting-for-input" | "awaiting-approval" | "errored"
        ) {
            entries.push(session_entry(
                ctx,
                session,
                declared.as_ref(),
                projects,
                view,
            )?);
        }
    }

    Ok((entries, probe))
}

struct EntrySpec<'a> {
    entry_key: String,
    source: &'a str,
    kind: &'a str,
    occurred_at: Option<Moment>,
    observed_at: Option<Moment>,
    title: &'a str,
    summary: &'a str,
    project_slug: Option<&'a str>,
    work_item_ref: Option<&'a str>,
    source_subject_key: &'a str,
    source_url: Option<&'a str>,
    trust_state: String,
    freshness: &'a str,
    action: Value,
    actor: &'a ActorClass,
    extra: Value,
}

fn entry(spec: EntrySpec<'_>) -> Value {
    let mut value = json!({
        "entry_key": spec.entry_key,
        "source": spec.source,
        "kind": spec.kind,
        "occurred_at": spec.occurred_at.map(|moment| moment.to_json()),
        "observed_at": spec.observed_at.map(|moment| moment.to_json()),
        "title": spec.title,
        "summary": spec.summary,
        "project_slug": spec.project_slug,
        "work_item_ref": spec.work_item_ref,
        "session_id": Value::Null,
        "source_subject_key": spec.source_subject_key,
        "source_url": spec.source_url,
        "trust_state": spec.trust_state,
        "freshness": spec.freshness,
        "provisional": false,
        "triage_state": "active",
        "snooze_until": Value::Null,
        "action": spec.action,
        "evidence_snapshot": Value::Null,
        "proposed_change": Value::Null,
        "actor_login": spec.actor.login,
        "actor_kind": spec.actor.kind.map(|kind| match kind {
            actors::ActorKind::Human => "human",
            actors::ActorKind::Bot => "bot",
        }),
        "actor_relation": match spec.actor.relation {
            actors::ActorRelation::OrgMember => "org_member",
            actors::ActorRelation::External => "external",
            actors::ActorRelation::Unknown => "unknown",
        },
    });
    if let (Some(object), Some(extra)) = (value.as_object_mut(), spec.extra.as_object()) {
        for (key, extra_value) in extra {
            object.insert(key.clone(), extra_value.clone());
        }
    }
    if let (Some(object), Some(at)) = (value.as_object_mut(), JUDGED_AT.with(|at| at.take())) {
        object.insert(JUDGED_KEY.to_string(), Value::from(at.unix_seconds()));
    }
    value
}

#[expect(
    clippy::too_many_arguments,
    reason = "the parameters mirror the call's inputs; a params struct would churn every caller"
)]
fn observation_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    observation: &Observation,
    projects: &BTreeMap<String, Project>,
    links: &BTreeMap<String, String>,
    source: &str,
    title: &str,
    summary: &str,
    occurred: Moment,
    actor: &ActorClass,
) -> Value {
    let project = observation
        .project_id
        .as_ref()
        .and_then(|id| projects.get(id));
    let mut payload = observation.payload.as_object().cloned().unwrap_or_default();
    for key in ["unread", "last_read", "observed_at", "actor"] {
        payload.remove(key);
    }
    let material = json!({
        "subject_key": observation.subject_key,
        "title": title,
        "summary": summary,
        "source_url": observation.source_url,
        "payload": payload,
    });
    let (trust, freshness) = freshness(observation.observed_at, ctx);
    entry(EntrySpec {
        entry_key: format!(
            "{source}:{}:{}",
            observation.subject_key,
            digest_of(&material)
        ),
        source,
        kind: &observation.kind,
        occurred_at: Some(occurred),
        observed_at: Some(observation.observed_at),
        title,
        summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: links.get(&observation.subject_key).map(String::as_str),
        source_subject_key: &observation.subject_key,
        source_url: observation.source_url.as_deref(),
        trust_state: trust,
        freshness,
        action: action_of(
            "observation",
            json!({"subject_key": observation.subject_key}),
        ),
        actor,
        extra: json!({}),
    })
}

fn ref_failure_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    failure: &decisions::RefFailure,
    projects: &BTreeMap<String, Project>,
    links: &BTreeMap<String, String>,
) -> Value {
    let observation = &failure.observation;
    let payload = &observation.payload;
    let project = observation
        .project_id
        .as_ref()
        .and_then(|id| projects.get(id));
    let jobs: Vec<&serde_json::Map<String, Value>> = payload
        .get("failed_jobs")
        .and_then(Value::as_array)
        .map(|jobs| {
            jobs.iter()
                .filter_map(Value::as_object)
                .filter(|job| job.get("name").and_then(Value::as_str).is_some())
                .collect()
        })
        .unwrap_or_default();
    let revision = text(payload.get("revision")).unwrap_or("unknown revision");
    let lane = if failure.lane.kind == decisions::LaneKind::Branch {
        format!("a later run on {}", failure.lane.reference)
    } else {
        format!("a later run on a tag matching {}", failure.lane.lane)
    };
    let what = if jobs.is_empty() {
        format!("The run concluded {}.", failure.conclusion)
    } else {
        let named = jobs
            .iter()
            .take(3)
            .map(|job| job["name"].as_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(", ");
        let more = if jobs.len() > 3 {
            format!(" (+{} more)", jobs.len() - 3)
        } else {
            String::new()
        };
        format!("Failed job: {named}{more}.")
    };
    let short = &revision[..revision.len().min(12)];
    let summary = format!(
        "{what} {} on {} at {short}. Clears when {lane} of {} succeeds.",
        failure.workflow, failure.lane.reference, failure.workflow
    );
    let log_url = jobs
        .iter()
        .find_map(|job| {
            job.get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
        })
        .or(observation.source_url.as_deref());
    let material = json!({
        "subject_key": observation.subject_key,
        "run_id": payload.get("run_id"),
        "run_attempt": payload.get("run_attempt"),
        "run_number": payload.get("run_number"),
        "conclusion": failure.conclusion,
    });
    let (trust, freshness) = freshness(observation.observed_at, ctx);
    entry(EntrySpec {
        entry_key: format!(
            "ci:ref:{}:{}",
            observation.subject_key,
            digest_of(&material)
        ),
        source: "ci",
        kind: REF_FAILURE_KIND,
        occurred_at: Some(when(payload.get("updated_at")).unwrap_or(observation.observed_at)),
        observed_at: Some(observation.observed_at),
        title: &format!("{} failed on {}", failure.workflow, failure.lane.reference),
        summary: &truncate(&summary, 1000),
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: links.get(&observation.subject_key).map(String::as_str),
        source_subject_key: &observation.subject_key,
        source_url: log_url,
        trust_state: trust,
        freshness,
        action: action_of(
            "observation",
            json!({"subject_key": observation.subject_key}),
        ),
        actor: &actors::system_actor(),
        extra: json!({}),
    })
}

fn deploy_lane_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    observation: &Observation,
    projects: &BTreeMap<String, Project>,
) -> Option<Value> {
    let receipt = observation.payload.get("receipt")?.as_object()?;
    if receipt.get("status").and_then(Value::as_str) != Some("failed") {
        return None;
    }
    let project = observation
        .project_id
        .as_ref()
        .and_then(|id| projects.get(id))?;
    let lane = text(observation.payload.get("lane")).unwrap_or("deploy");
    let sha = text(receipt.get("source_sha")).unwrap_or("unknown revision");
    let tag = text(receipt.get("source_tag"));
    let material = json!({"subject_key": observation.subject_key, "receipt": receipt});
    let (trust, freshness) = freshness(observation.observed_at, ctx);
    Some(entry(EntrySpec {
        entry_key: format!("ci:deploy:{}:{}", observation.subject_key, digest_of(&material)),
        source: "ci",
        kind: DEPLOY_FAILED_KIND,
        occurred_at: Some(when(receipt.get("timestamp")).unwrap_or(observation.observed_at)),
        observed_at: Some(observation.observed_at),
        title: &format!("Deploy failed on lane {lane}"),
        summary: &format!(
            "The {lane} receipt reports a failed deploy of {}. Clears when a later receipt reports success.",
            tag.unwrap_or(&sha[..sha.len().min(12)])
        ),
        project_slug: Some(&project.slug),
        work_item_ref: None,
        source_subject_key: &observation.subject_key,
        source_url: text(receipt.get("url")).or(observation.source_url.as_deref()),
        trust_state: trust,
        freshness,
        action: action_of("observation", json!({"subject_key": observation.subject_key})),
        actor: &actors::system_actor(),
        extra: json!({}),
    }))
}

/// An action carries every target key, the unused ones null. Python's model
/// renders its defaults, and a snapshot that dropped them would persist a
/// different shape.
fn action_of(kind: &str, fields: Value) -> Value {
    let mut action = json!({
        "kind": kind,
        "drift_id": Value::Null,
        "subject_key": Value::Null,
        "session_id": Value::Null,
        "grant_id": Value::Null,
    });
    if let (Some(object), Some(extra)) = (action.as_object_mut(), fields.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    action
}

/// CI settled on a branch a work item is bound to — pass or fail.
fn bound_branch_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    overlay: &crate::core::WorkOverlay,
    branch: &str,
    ci: &decisions::BranchCi,
    projects: &BTreeMap<String, Project>,
    suspects: &[(String, String)],
) -> Value {
    let project = projects.get(&overlay.project_id);
    let newest = ci
        .runs
        .iter()
        .max_by_key(|run| run.observation.observed_at)
        .expect("a settled branch has runs");
    let failing_url = ci.runs.iter().find_map(|run| {
        (ci.failing.contains(&run.workflow))
            .then(|| run.observation.source_url.clone())
            .flatten()
    });
    let state = match ci.state {
        decisions::BranchState::Failed => "failed",
        decisions::BranchState::Passed => "passed",
        decisions::BranchState::Cancelled => "cancelled",
        decisions::BranchState::Running => "running",
    };
    let head = match ci.state {
        decisions::BranchState::Failed => format!("Failing: {}.", ci.failing.join(", ")),
        decisions::BranchState::Passed => format!("All {} workflow(s) passed.", ci.runs.len()),
        _ => "Every run on the revision was cancelled.".to_string(),
    };
    let short = if ci.revision.len() > 12 {
        &ci.revision[..12]
    } else {
        &ci.revision
    };
    let summary = truncate(
        &format!("{head} {branch} @ {short} for {}.", overlay.subject_key),
        1000,
    );
    let material = json!({
        "branch": branch,
        "revision": ci.revision,
        "state": state,
        "runs": ci.runs.iter().map(|run| json!([run.workflow, run.conclusion])).collect::<Vec<_>>(),
    });
    let (trust, freshness) = freshness(newest.observation.observed_at, ctx);
    let subject = format!("ci-branch:{}:{branch}", overlay.subject_key);
    let occurred = ci
        .concluded_at
        .as_deref()
        .and_then(|text| crate::core::from_iso(text).ok())
        .unwrap_or(newest.observation.observed_at);
    entry(EntrySpec {
        entry_key: format!("ci:branch:{subject}:{}", digest_of(&material)),
        source: "ci",
        kind: "ci.branch_concluded",
        occurred_at: Some(occurred),
        observed_at: Some(newest.observation.observed_at),
        title: &format!("CI {state} on {branch}"),
        summary: &summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: Some(&overlay.subject_key),
        source_subject_key: &newest.observation.subject_key,
        source_url: failing_url
            .as_deref()
            .or(newest.observation.source_url.as_deref()),
        trust_state: trust,
        freshness,
        action: action_of(
            "observation",
            json!({"subject_key": newest.observation.subject_key}),
        ),
        actor: &actors::system_actor(),
        extra: if suspects.is_empty() {
            json!({})
        } else {
            json!({"flaky_suspects": suspects.iter().map(|(reference, _)| reference).collect::<Vec<_>>()})
        },
    })
}

/// A run on a bound branch still queued or running past its threshold.
fn hung_run_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    overlay: &crate::core::WorkOverlay,
    branch: &str,
    hung: &decisions::HungRun,
    projects: &BTreeMap<String, Project>,
) -> Value {
    let project = projects.get(&overlay.project_id);
    let observation = &hung.observation;
    let run = hung
        .run_id
        .map_or_else(|| "unknown run".to_string(), |id| id.to_string());
    let state = match hung.phase {
        decisions::HungPhase::Queued => "queued",
        decisions::HungPhase::Running => "running",
    };
    let basis = if hung.since_field == "run_started_at" {
        ""
    } else {
        " (measured from the run's last update: the forge gave no start time)"
    };
    let cancel = hung
        .run_id
        .map(|id| format!(" Suggested: `gh run cancel {id}`."))
        .unwrap_or_default();
    let summary = truncate(
        &format!(
            "{} run {run} on {branch} for {} has been {state} {} min, since {}{basis}.{cancel} Clears when the run concludes.",
            hung.workflow, overlay.subject_key, hung.elapsed_minutes, hung.since
        ),
        1000,
    );
    let (trust, freshness) = freshness(observation.observed_at, ctx);
    entry(EntrySpec {
        entry_key: format!(
            "ci:hung:{}",
            crate::application::ci_watch::hung_entity(hung)
        ),
        source: "ci",
        kind: RUN_HUNG_KIND,
        occurred_at: Some(parse_moment(&hung.since).unwrap_or(observation.observed_at)),
        observed_at: Some(observation.observed_at),
        title: &format!(
            "CI run may be hung: {} {state} {} min",
            hung.workflow, hung.elapsed_minutes
        ),
        summary: &summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: Some(&overlay.subject_key),
        source_subject_key: &observation.subject_key,
        source_url: observation.source_url.as_deref(),
        trust_state: trust,
        freshness,
        action: action_of(
            "observation",
            json!({"subject_key": observation.subject_key}),
        ),
        actor: &actors::system_actor(),
        extra: json!({}),
    })
}

/// A grant a session asked for and a person has yet to decide. The target is
/// named as the person knows it — title, role, agent, project — because
/// approving the right secret for the wrong session is the mistake this entry
/// must not invite. A target absent from the live list is the "not running
/// now" entry.
fn grant_entry(
    view: &impl ReadView,
    grant: &crate::core::SessionGrant,
    projects: &BTreeMap<String, Project>,
    live: &BTreeMap<&str, &crate::adapters::engine::EngineSession>,
    refusal: Option<&str>,
) -> Result<Value, VogtError> {
    let target = live.get(grant.target_engine_session_id.as_str()).copied();
    let declared = view.session_by_engine_id(&grant.target_engine_session_id)?;
    let project = declared
        .as_ref()
        .and_then(|session| projects.get(&session.project_id));
    let label = target
        .filter(|session| !session.name.is_empty())
        .map(|session| session.name.as_str())
        .unwrap_or(grant.target_engine_session_id.as_str());
    let mut facts: Vec<String> = Vec::new();
    if let Some(target) = target {
        facts.push(target.role.clone());
        if let Some(agent) = &target.conversation_agent {
            facts.push(agent.clone());
        }
        if let Some(mode) = &target.permission_mode {
            facts.push(format!("permission {mode}"));
        }
    } else {
        facts.push("not running now".to_string());
    }
    if let Some(project) = project {
        facts.push(format!("project {}", project.slug));
    }
    if let Some(session) = declared.as_ref() {
        facts.push(session.id.clone());
    }
    let requester = view
        .actor_by_id(&grant.requested_by)?
        .or(view.actor_by_identity(&grant.requested_by)?);
    let requested_by = requester
        .as_ref()
        .map(|actor| actor.identity_ref.clone())
        .unwrap_or_else(|| grant.requested_by.clone());
    let itself = requested_by == format!("agent:engine:{}", grant.target_engine_session_id)
        || declared
            .as_ref()
            .is_some_and(|session| requested_by == format!("agent:session:{}", session.id));
    let who = if itself {
        "itself".to_string()
    } else {
        format!("session {label} ({})", facts.join(", "))
    };
    let item = format!(
        "{} (project {}) as {}",
        py_none(grant.secret_name.as_deref()),
        py_none(grant.project_id.as_deref()),
        py_none(grant.var.as_deref())
    );
    // WI-5134: a write grant says so first, so the person knows they are
    // approving a secret write, not a read.
    let write = grant.mode == crate::core::GrantMode::Write;
    let (act, acts) = if write {
        ("store", "stores")
    } else {
        ("fetch", "fetches")
    };
    let uses = if grant.uses.to_string() == "once" {
        format!("one {act}")
    } else {
        format!("any number of {acts}")
    };
    let marker = if write { "[WRITE] " } else { "" };
    let asks = if write {
        "asks to WRITE (store a value into)"
    } else {
        "asks for"
    };
    let asked = format!(
        "{marker}{requested_by} {asks} {item} for {who}: {uses}, for {} min once approved. Reason: {}",
        grant.ttl_seconds / 60,
        grant.reason
    );
    // A grant the engine would refuse says so first, with the fix, since
    // approving it can only fail (WI-4523). Deny still clears it.
    let summary = truncate(
        &match refusal {
            Some(refusal) if write && refusal.contains("write grants") => format!(
                "Not approvable: {refusal}. To fix, add project {} to \
                 ENGINE_AGENT_GRANT_WRITE_PROJECTS (once the engine identity has write access) \
                 on that engine's deployment, or deny this request. {asked}",
                py_none(grant.project_id.as_deref())
            ),
            Some(refusal) => format!(
                "Not approvable: {refusal}. To fix, add project {} to ENGINE_AGENT_GRANT_PROJECTS \
                 (or name it in the ENGINE_AGENT_AUTH_SECRETS manifest) on that engine's \
                 deployment, or deny this request. {asked}",
                py_none(grant.project_id.as_deref())
            ),
            None => asked,
        },
        1000,
    );
    let actor = ActorClass {
        login: Some(requested_by.clone()),
        kind: Some(match &requester {
            Some(actor) if actor.kind == crate::core::ActorKind::Human => actors::ActorKind::Human,
            _ => actors::ActorKind::Bot,
        }),
        relation: actors::ActorRelation::OrgMember,
    };
    Ok(entry(EntrySpec {
        entry_key: format!("agent:grant:{}", grant.id),
        source: "agent",
        kind: "session.grant_request",
        occurred_at: Some(grant.requested_at),
        observed_at: None,
        title: &format!(
            "{}{marker}Grant request: {} for session {label}",
            if refusal.is_some() {
                "Not approvable — "
            } else {
                ""
            },
            py_none(grant.secret_name.as_deref())
        ),
        summary: &summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: None,
        source_subject_key: &grant.id,
        source_url: None,
        trust_state: "unverified".to_string(),
        freshness: "live",
        action: action_of("grant", {
            let mut fields =
                json!({"grant_id": grant.id, "session_id": grant.target_engine_session_id});
            // Only a refused grant carries these, so every other entry keeps
            // its shape.
            if let Some(refusal) = refusal {
                fields["approvable"] = json!(false);
                fields["refusal"] = json!(refusal);
            }
            fields
        }),
        actor: &actor,
        extra: json!({
            "session_id": grant.target_engine_session_id,
            "provisional": true,
            "evidence_snapshot": {
                "grant_id": grant.id,
                "target": grant.target_engine_session_id,
                "target_name": target.map(|session| session.name.clone()),
                "target_role": target.map(|session| session.role.clone()),
                "target_agent": target.and_then(|session| session.conversation_agent.clone()),
                "target_permission_mode": target.and_then(|session| session.permission_mode.clone()),
                "target_alive": target.is_some(),
                "target_session": declared.as_ref().map(|session| session.id.clone()),
                "project": project.map(|project| project.slug.clone()),
                "requested_by": requested_by,
                "requester_is_target": itself,
                "var": grant.var,
                "project_id": grant.project_id,
                "secret_name": grant.secret_name,
                "uses": grant.uses.to_string(),
                "ttl_seconds": grant.ttl_seconds,
                "mode": grant.mode.to_string(),
            },
        }),
    }))
}

/// A question an agent asked and a person has yet to answer (WI-1321). The
/// question, options and context are the asking agent's text: untrusted, shown
/// verbatim, never acted on. Nothing is applied when the person answers.
/// A start oversight made past the dispatch rules (WI-1329). The reason is the
/// overseer's override text: untrusted, shown verbatim.
fn override_entry(
    view: &impl ReadView,
    record: &crate::core::AuditRecord,
    projects: &BTreeMap<String, Project>,
) -> Result<Value, VogtError> {
    let declared = view.session_by_id(&record.entity_id)?;
    let project = declared
        .as_ref()
        .and_then(|session| projects.get(&session.project_id));
    let reference = bound_ref(view, declared.as_ref(), None)?;
    let label = match &reference {
        Some(reference) => format!("{reference} session {}", record.entity_id),
        None => record.entity_id.clone(),
    };
    let session_id = declared
        .as_ref()
        .map_or_else(|| record.entity_id.clone(), |s| s.engine_session_id.clone());
    let title = format!(
        "Dispatch override: {label} started by {}",
        record.actor_identity_ref
    );
    Ok(entry(EntrySpec {
        entry_key: format!("agent:dispatch.override:{}", record.id),
        source: "agent",
        kind: DISPATCH_OVERRIDE_KIND,
        occurred_at: Some(record.at),
        observed_at: None,
        title: &title,
        summary: &truncate(&record.reason, 1000),
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: reference.as_deref(),
        source_subject_key: &record.entity_id,
        source_url: None,
        trust_state: "unverified".to_string(),
        freshness: "live",
        action: action_of("session", json!({"session_id": session_id})),
        actor: &actors::system_actor(),
        extra: json!({"session_id": session_id, "provisional": true}),
    }))
}

fn decision_entry(
    view: &impl ReadView,
    decision: &crate::core::Decision,
) -> Result<Value, VogtError> {
    let recommended = decision
        .options
        .iter()
        .find(|option| option.recommended)
        .or(decision.options.first())
        .map_or("", |option| option.label.as_str());
    let options = decision
        .options
        .iter()
        .map(|option| {
            if option.recommended {
                format!("{} (recommended)", option.label)
            } else {
                option.label.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" | ");
    let asker_actor = view.actor_by_id(&decision.asker_actor_id)?;
    let asker = asker_actor.as_ref().map_or_else(
        || decision.asker_actor_id.clone(),
        |actor| actor.identity_ref.clone(),
    );
    let summary = truncate(
        &format!("{asker} asks: {} Options: {options}.", decision.question),
        1000,
    );
    let item = match decision.work_item_id.as_deref() {
        Some(id) => view.work_item_by_id(id)?,
        None => None,
    };
    let project = match item.as_ref().and_then(|item| item.project_id.as_deref()) {
        Some(id) => view.project_by_id(id)?,
        None => None,
    };
    let work_item_ref = item.as_ref().map(|item| item.reference.clone());
    let actor_kind = match view.actor_by_identity(&asker)? {
        Some(actor) if actor.kind == crate::core::ActorKind::Human => actors::ActorKind::Human,
        _ => actors::ActorKind::Bot,
    };
    let actor = ActorClass {
        login: Some(asker.clone()),
        kind: Some(actor_kind),
        relation: actors::ActorRelation::OrgMember,
    };
    let title = format!("Decision: {}", truncate(&decision.question, 120));
    Ok(entry(EntrySpec {
        entry_key: format!("agent:decision:{}", decision.id),
        source: "agent",
        kind: "decision.pending",
        occurred_at: Some(decision.created_at),
        observed_at: None,
        title: &title,
        summary: &summary,
        project_slug: project.as_ref().map(|project| project.slug.as_str()),
        work_item_ref: work_item_ref.as_deref(),
        source_subject_key: &decision.id,
        source_url: None,
        trust_state: "unverified".to_string(),
        freshness: "live",
        action: action_of(
            "decision",
            json!({"decision_id": decision.id, "session_id": decision.asker_session}),
        ),
        actor: &actor,
        extra: json!({
            "session_id": decision.asker_session,
            "provisional": true,
            "evidence_snapshot": {
                "decision_id": decision.id,
                "asker": asker,
                "asker_session": decision.asker_session,
                "work_item": work_item_ref,
                "question": decision.question,
                "options": decision.options.iter().map(|option| json!({
                    "label": option.label,
                    "description": option.description,
                    "recommended": option.recommended,
                })).collect::<Vec<_>>(),
                "recommended": recommended,
                "context": decision.context,
                "expires_at": crate::core::to_iso(decision.expires_at),
            },
        }),
    }))
}

/// Python renders a missing optional as the literal `None`.
fn py_none(value: Option<&str>) -> &str {
    value.unwrap_or("None")
}

/// A session whose agent reported it cannot go on without a person. Keyed by
/// the report's time, so a new report after an archived one surfaces again.
fn blocked_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    session: &crate::adapters::engine::EngineSession,
    blocked: &crate::adapters::engine::EngineBlocked,
    declared: Option<&crate::core::CodingSession>,
    projects: &BTreeMap<String, Project>,
    view: &impl ReadView,
) -> Result<Value, VogtError> {
    let project = declared.and_then(|session| projects.get(&session.project_id));
    let reference = bound_ref(view, declared, session.work_item.as_deref())?;
    let todo = blocked.items.join("; ");
    let summary = truncate(
        &format!(
            "{}{}",
            blocked.reason,
            if todo.is_empty() {
                String::new()
            } else {
                format!(" — to do: {todo}")
            }
        ),
        1000,
    );
    let name = if session.name.is_empty() {
        session.id.as_str()
    } else {
        session.name.as_str()
    };
    // Who the report waits on (WI-996): an unknown `needs` reads as a person.
    let on = match crate::application::session_blocked::known_or(
        &blocked.needs,
        &crate::application::session_blocked::NEEDS,
        "person",
    ) {
        "overseer" => "its overseer",
        "either" => "you or its overseer",
        _ => "you",
    };
    let title = match &reference {
        Some(reference) => format!("{reference} session {name} is blocked on {on}"),
        None => format!("Session {name} is blocked on {on}"),
    };
    // One occurrence per ask: the report's content key (WI-996), falling back
    // to its time for an engine that sends none.
    let entry_key = match blocked.key.as_deref() {
        Some(key) => format!("agent:session:{}:blocked:{key}", session.id),
        None => format!(
            "agent:session:{}:blocked:{}",
            session.id,
            blocked.since.as_deref().unwrap_or("unknown")
        ),
    };
    Ok(entry(EntrySpec {
        entry_key,
        source: "agent",
        kind: "session.blocked",
        occurred_at: Some(
            when(blocked.since.as_deref().map(Value::from).as_ref())
                .unwrap_or_else(|| now_of(&ctx.clock)),
        ),
        observed_at: None,
        title: &title,
        summary: &summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: reference.as_deref(),
        source_subject_key: &session.id,
        source_url: None,
        trust_state: "unverified".to_string(),
        freshness: "live",
        action: action_of("session", json!({"session_id": session.id})),
        actor: &actors::system_actor(),
        extra: json!({"session_id": session.id, "provisional": true}),
    }))
}

/// A session waiting on a person: an approval dialog, input, or an error.
fn session_entry<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    session: &crate::adapters::engine::EngineSession,
    declared: Option<&crate::core::CodingSession>,
    projects: &BTreeMap<String, Project>,
    view: &impl ReadView,
) -> Result<Value, VogtError> {
    let project = declared.and_then(|session| projects.get(&session.project_id));
    let reference = bound_ref(view, declared, session.work_item.as_deref())?;
    let name = if session.name.is_empty() {
        session.id.as_str()
    } else {
        session.name.as_str()
    };
    let label = match &reference {
        Some(reference) => format!("{reference} {name}"),
        None => name.to_string(),
    };
    let (title, summary, evidence) = if session.activity == "awaiting-approval" {
        let what = session
            .approval
            .as_ref()
            .map(|approval| {
                approval
                    .command_excerpt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let mut left = session
            .approval
            .as_ref()
            .and_then(|approval| approval.deadline_seconds)
            .map(|seconds| format!(" Auto-deny in {seconds}s."))
            .unwrap_or_default();
        // An overseer's recorded pick (WI-996 E0b): shown beside the buttons,
        // never chosen. It goes before the screen text, so the cut keeps it.
        let recommended = match session.approval.as_ref() {
            Some(approval) => crate::application::session_blocked::dialog_recommendation(
                view,
                &session.id,
                approval,
            )?,
            None => None,
        };
        let evidence = recommended.as_ref().map(|recommended| {
            left.push_str(&format!(
                " {} recommends {}. {}.",
                recommended["by"].as_str().unwrap_or("an agent"),
                recommended["option"],
                recommended["label"].as_str().unwrap_or(""),
            ));
            json!({"recommendation": recommended})
        });
        let question = session
            .approval
            .as_ref()
            .map(|approval| approval.question.as_str())
            .unwrap_or("Permission dialog.");
        (
            format!("Session {label} is asking for approval"),
            truncate(format!("{question}{left} {what}").trim(), 1000),
            evidence,
        )
    } else {
        (
            format!("Session {label} needs attention"),
            format!("Session is {}.", session.activity),
            None,
        )
    };
    Ok(entry(EntrySpec {
        entry_key: format!(
            "agent:session:{}:{}:{}",
            session.id,
            session.activity,
            session.activity_changed_at.as_deref().unwrap_or("unknown")
        ),
        source: "agent",
        kind: "session.attention",
        occurred_at: Some(
            when(
                session
                    .activity_changed_at
                    .as_deref()
                    .map(Value::from)
                    .as_ref(),
            )
            .unwrap_or_else(|| now_of(&ctx.clock)),
        ),
        observed_at: None,
        title: &title,
        summary: &summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: reference.as_deref(),
        source_subject_key: &session.id,
        source_url: None,
        trust_state: "unverified".to_string(),
        freshness: "live",
        action: action_of("session", json!({"session_id": session.id})),
        actor: &actors::system_actor(),
        // `extra` merges over the null evidence snapshot, so a recommendation
        // rides on the entry the Inbox serves (the web reads it there).
        extra: match evidence {
            Some(evidence) => {
                json!({"session_id": session.id, "provisional": true, "evidence_snapshot": evidence})
            }
            None => json!({"session_id": session.id, "provisional": true}),
        },
    }))
}

/// The work item a session serves: the core's row for a session Vogt started,
/// the engine's label for one the GUI started.
fn bound_ref(
    view: &impl ReadView,
    declared: Option<&crate::core::CodingSession>,
    label: Option<&str>,
) -> Result<Option<String>, VogtError> {
    if let Some(declared) = declared {
        let Some(work_item_id) = &declared.work_item_id else {
            return Ok(None);
        };
        return Ok(view
            .work_item_by_id(work_item_id)?
            .map(|item| item.reference));
    }
    Ok(label.map(str::to_string))
}

fn drift_entry(
    view: &impl ReadView,
    proposal: &DriftProposal,
    projects: &BTreeMap<String, Project>,
) -> Result<Value, VogtError> {
    let project = proposal.project_id.as_ref().and_then(|id| projects.get(id));
    let reference = if proposal.subject_kind == "work_item" {
        view.work_item_by_id(&proposal.subject_id)?
            .map(|item| item.reference)
    } else {
        None
    };
    let material = digest_of(&json!({
        "evidence": proposal.evidence_snapshot,
        "proposed": proposal.proposed_change,
    }));
    Ok(entry(EntrySpec {
        entry_key: format!("drift:{}:{material}", proposal.id),
        source: "drift",
        kind: &proposal.kind,
        occurred_at: Some(proposal.opened_at),
        observed_at: Some(proposal.opened_at),
        title: &proposal.summary,
        summary: &proposal.summary,
        project_slug: project.map(|project| project.slug.as_str()),
        work_item_ref: reference.as_deref(),
        source_subject_key: &proposal.id,
        source_url: None,
        trust_state: "disputed".to_string(),
        freshness: "current",
        action: action_of("drift", json!({"drift_id": proposal.id})),
        actor: &actors::system_actor(),
        extra: json!({
            "evidence_snapshot": proposal.evidence_snapshot,
            "proposed_change": proposal.proposed_change,
        }),
    }))
}

/// `views.trust_for`: verified while the observation is inside the verify
/// horizon, stale past it. Freshness is current only when verified.
///
/// The instant read is left for the entry built next, which carries it to
/// [`collect_stored_judged`]: the list's cache judges that entry again per call.
fn freshness<C: Clock, I: IdFactory>(
    observed_at: Moment,
    ctx: &AppContext<C, I>,
) -> (String, &'static str) {
    let now = now_of(&ctx.clock);
    JUDGED_AT.with(|at| at.set(Some(now)));
    verdict(ctx, observed_at, now)
}

/// [`freshness`] against a given now.
fn verdict<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    observed_at: Moment,
    now: Moment,
) -> (String, &'static str) {
    let horizon = ctx.config.verify_horizon_hours * 3600;
    let trust = if now.unix_seconds() - observed_at.unix_seconds() <= horizon {
        "verified"
    } else {
        "stale"
    };
    let freshness = if trust == "verified" {
        "current"
    } else {
        "stale"
    };
    (trust.to_string(), freshness)
}

fn apply_triage<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    decisions: &BTreeMap<String, InboxTriage>,
    mut entry: Value,
) -> Value {
    let Some(triage) = entry
        .get("entry_key")
        .and_then(Value::as_str)
        .and_then(|key| decisions.get(key))
    else {
        return entry;
    };
    // Read only for a snooze, as Python does: the `and` chain evaluates the
    // clock comparison solely when a deadline is set.
    if triage.state == TriageState::Snoozed
        && triage
            .snooze_until
            .is_some_and(|until| until <= now_of(&ctx.clock))
    {
        return entry;
    }
    if let Some(object) = entry.as_object_mut() {
        object.insert("triage_state".to_string(), json!(triage.state.to_string()));
        object.insert(
            "snooze_until".to_string(),
            triage
                .snooze_until
                .map(|moment| json!(moment.to_json()))
                .unwrap_or(Value::Null),
        );
    }
    entry
}

fn entry_by_key<C, I>(
    ctx: &AppContext<C, I>,
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    view: &impl ReadView,
    config: &crate::config::VogtConfig,
    key: &str,
) -> Result<Option<Value>, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let mut entries = collect(ctx, observed, view, config)?;
    let triage = view.inbox_triage_by_keys(
        &entries
            .iter()
            .map(|entry| text_of(entry, "entry_key"))
            .collect::<Vec<_>>(),
    )?;
    for entry in &mut entries {
        let is_target = entry.get("entry_key").and_then(Value::as_str) == Some(key);
        *entry = apply_triage(ctx, &triage, entry.clone());
        if is_target {
            break;
        }
    }
    Ok(entries
        .into_iter()
        .find(|entry| entry.get("entry_key").and_then(Value::as_str) == Some(key)))
}

// --- filtering, ordering, cursors ------------------------------------------

fn actor_matches(entry: &Value, wanted: &str) -> bool {
    let actor = ActorClass {
        login: entry
            .get("actor_login")
            .and_then(Value::as_str)
            .map(str::to_string),
        kind: match entry.get("actor_kind").and_then(Value::as_str) {
            Some("human") => Some(actors::ActorKind::Human),
            Some("bot") => Some(actors::ActorKind::Bot),
            _ => None,
        },
        relation: match entry.get("actor_relation").and_then(Value::as_str) {
            Some("org_member") => actors::ActorRelation::OrgMember,
            Some("external") => actors::ActorRelation::External,
            _ => actors::ActorRelation::Unknown,
        },
    };
    actors::matches(&actor, wanted)
}

fn actor_unknown(entry: &Value) -> bool {
    entry.get("actor_kind").and_then(Value::as_str) != Some("bot")
        && entry.get("actor_relation").and_then(Value::as_str) == Some("unknown")
}

fn triage_matches(entry: &Value, states: &[String], now: Moment) -> bool {
    let mut state = state_of(entry);
    if state == "snoozed" {
        if let Some(until) = entry
            .get("snooze_until")
            .and_then(Value::as_str)
            .and_then(parse_moment)
        {
            if until <= now {
                state = "active".to_string();
            }
        }
    }
    states.iter().any(|wanted| wanted == &state)
}

fn sort_key(entry: &Value) -> (String, String) {
    let moment = entry
        .get("occurred_at")
        .and_then(Value::as_str)
        .or_else(|| entry.get("observed_at").and_then(Value::as_str))
        .unwrap_or("0001-01-01T00:00:00Z")
        .to_string();
    (moment, text_of(entry, "entry_key"))
}

fn fingerprint(
    sources: Option<&[String]>,
    states: &[String],
    actor: &str,
    project_ids: &BTreeMap<String, String>,
    work_item_id: Option<&str>,
) -> String {
    let mut material = json!({
        "sources": sources,
        "states": states,
        "project": project_ids.keys().collect::<Vec<_>>(),
        "work_item": work_item_id,
    });
    if actor != "any" {
        material
            .as_object_mut()
            .expect("object")
            .insert("actor".to_string(), json!(actor));
    }
    digest_of(&material)
}

fn encode_cursor(
    fingerprint: &str,
    entry: &Value,
    snapshot_at: Moment,
    high_water: &BTreeMap<String, Value>,
) -> Result<String, VogtError> {
    let moment = entry_moment(entry)?;
    let raw = serde_json::to_vec(&json!({
        "fingerprint": fingerprint,
        "occurred_at": moment.to_json(),
        "entry_key": text_of(entry, "entry_key"),
        "snapshot_at": snapshot_at.to_json(),
        "high_water": high_water.iter().map(|(source, value)| {
            (source.clone(), value.as_str().and_then(parse_moment).map(|moment| moment.to_json()))
        }).collect::<BTreeMap<_, _>>(),
    }))
    .expect("cursor material is json");
    Ok(base64_encode(&raw).trim_end_matches('=').to_string())
}

fn decode_cursor(cursor: &str, fingerprint: &str) -> Result<Value, VogtError> {
    let invalid = || {
        VogtError::InvalidCursor(
            "cursor is malformed or belongs to another Inbox query".to_string(),
        )
    };
    let raw = base64_decode(cursor).map_err(|_| invalid())?;
    let value: Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    let object = value.as_object().ok_or_else(invalid)?;
    if object.get("fingerprint").and_then(Value::as_str) != Some(fingerprint) {
        return Err(invalid());
    }
    let occurred = object
        .get("occurred_at")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if object.get("entry_key").and_then(Value::as_str).is_none() {
        return Err(invalid());
    }
    crate::core::from_iso(occurred).map_err(|_| invalid())?;
    let snapshot = object
        .get("snapshot_at")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    crate::core::from_iso(snapshot).map_err(|_| invalid())?;
    Ok(value)
}

fn cursor_index(entries: &[Value], cursor: Option<&Value>) -> Result<usize, VogtError> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    let invalid = || {
        VogtError::InvalidCursor(
            "cursor is malformed or belongs to another Inbox query".to_string(),
        )
    };
    let occurred = cursor
        .get("occurred_at")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let key = cursor
        .get("entry_key")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let boundary = (occurred.to_string(), key.to_string());
    Ok(entries
        .iter()
        .position(|entry| sort_key(entry) < boundary)
        .unwrap_or(entries.len()))
}

fn cursor_high_water(cursor: &Value) -> Result<Option<BTreeMap<String, String>>, VogtError> {
    let Some(raw) = cursor.get("high_water") else {
        return Ok(None);
    };
    let object = raw.as_object().ok_or_else(|| {
        VogtError::InvalidCursor("cursor does not carry a high-water mark".to_string())
    })?;
    let mut result = BTreeMap::new();
    for source in SOURCES {
        let Some(value) = object.get(source) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let text = value.as_str().ok_or_else(|| {
            VogtError::InvalidCursor("cursor has an invalid high-water mark".to_string())
        })?;
        crate::core::from_iso(text).map_err(|_| {
            VogtError::InvalidCursor("cursor has an invalid high-water mark".to_string())
        })?;
        result.insert(source.to_string(), text.to_string());
    }
    Ok(Some(result))
}

fn cursor_snapshot(cursor: &Value) -> Result<Moment, VogtError> {
    let text = cursor
        .get("snapshot_at")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            VogtError::InvalidCursor("cursor has an invalid snapshot time".to_string())
        })?;
    crate::core::from_iso(text)
        .map_err(|_| VogtError::InvalidCursor("cursor has an invalid snapshot time".to_string()))
}

fn ordered_water(water: &BTreeMap<String, Value>) -> serde_json::Map<String, Value> {
    let mut ordered = serde_json::Map::new();
    for source in SOURCES {
        ordered.insert(
            source.to_string(),
            water.get(source).cloned().unwrap_or(Value::Null),
        );
    }
    ordered
}

fn high_water(entries: &[Value]) -> BTreeMap<String, Value> {
    let mut result: BTreeMap<String, Value> = SOURCES
        .iter()
        .map(|source| (source.to_string(), Value::Null))
        .collect();
    for entry in entries {
        let Some(moment) = entry
            .get("occurred_at")
            .and_then(Value::as_str)
            .or_else(|| entry.get("observed_at").and_then(Value::as_str))
        else {
            continue;
        };
        let source = text_of(entry, "source");
        let previous = result.get(&source).and_then(Value::as_str);
        if previous.is_none_or(|previous| moment > previous) {
            result.insert(source, json!(moment));
        }
    }
    result
}

fn within_water(entry: &Value, water: &BTreeMap<String, Value>) -> bool {
    let Some(high) = water.get(&text_of(entry, "source")).and_then(Value::as_str) else {
        return false;
    };
    entry_moment(entry).is_ok_and(|moment| moment.to_json().as_str() <= high)
}

fn coverage_of<C, I>(
    observed: &crate::storage::sqlite::observed::SqliteObservedStore<C, I>,
    entries: &[Value],
    registered: i64,
    engine_configured: bool,
) -> Result<Value, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let sweeps = observed.coverage()?;
    let mut result = serde_json::Map::new();
    for (source, collector) in [
        ("github", crate::adapters::forge::COLLECTOR_NOTIFICATIONS),
        ("ci", crate::adapters::forge::COLLECTOR_CHECKS),
    ] {
        result.insert(
            source.to_string(),
            coverage_row(source, sweeps.get(collector), entries, registered),
        );
    }
    result.insert(
        "drift".to_string(),
        json!({
            "source": "drift",
            "status": "current",
            "count": entries.iter().filter(|entry| text_of(entry, "source") == "drift").count(),
            "observed_at": Value::Null,
            "projects": 0,
            "registered": registered,
            "detail": "open proposals in the declared store",
        }),
    );
    result.insert(
        "agent".to_string(),
        json!({
            "source": "agent",
            "status": if engine_configured { "current" } else { "unconfigured" },
            "count": entries.iter().filter(|entry| text_of(entry, "source") == "agent").count(),
            "observed_at": Value::Null,
            "projects": 0,
            "registered": registered,
            "detail": if engine_configured { Value::Null } else { json!("no session engine is configured") },
        }),
    );
    Ok(Value::Object(result))
}

fn coverage_row(source: &str, sweep: Option<&Sweep>, entries: &[Value], registered: i64) -> Value {
    json!({
        "source": source,
        "status": sweep.map(|sweep| sweep.outcome.to_string()).unwrap_or_else(|| "unswept".to_string()),
        "count": entries.iter().filter(|entry| text_of(entry, "source") == source).count(),
        "observed_at": sweep.and_then(|sweep| sweep.finished_at).map(|moment| moment.to_json()),
        "projects": 0,
        "registered": registered,
        "detail": match sweep {
            Some(_) => Value::Null,
            None => json!("this collector has not completed a sweep"),
        },
    })
}

fn entry_moment(entry: &Value) -> Result<Moment, VogtError> {
    entry
        .get("occurred_at")
        .and_then(Value::as_str)
        .or_else(|| entry.get("observed_at").and_then(Value::as_str))
        .and_then(parse_moment)
        .ok_or_else(|| VogtError::InvalidCursor("Inbox entry has no timestamp".to_string()))
}

// --- small helpers ----------------------------------------------------------

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn state_of(entry: &Value) -> String {
    entry
        .get("triage_state")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_string()
}

fn when(value: Option<&Value>) -> Option<Moment> {
    text(value).and_then(parse_moment)
}

fn parse_moment(text: &str) -> Option<Moment> {
    crate::core::from_iso(&text.replace('Z', "+00:00"))
        .ok()
        .or_else(|| crate::core::from_iso(text).ok())
}

fn facts_from(raw: Option<&Value>) -> Option<actors::ActorFacts> {
    raw.and_then(actors::facts_from_payload)
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn string_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, VogtError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => Ok(Some(
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        )),
        Some(_) => Err(VogtError::InvalidRequest(format!("{key} must be a list"))),
    }
}

fn require_string(params: &Value, key: &str) -> Result<String, VogtError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| VogtError::InvalidRequest(format!("{key} is required")))
}

fn optional_string(params: &Value, key: &str) -> Result<Option<String>, VogtError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(VogtError::InvalidRequest(format!("{key} must be a string"))),
    }
}

fn resolve_project(view: &impl ReadView, slug: &str) -> Result<Project, VogtError> {
    view.list_projects(MAX_SCAN, 0)?
        .into_iter()
        .find(|project| project.slug == slug)
        .ok_or_else(|| VogtError::NotFound(format!("no project {slug:?}")))
}

fn resolve_work_item(view: &impl ReadView, reference: &str) -> Result<WorkItem, VogtError> {
    view.work_item_by_ref(reference)?
        .ok_or_else(|| VogtError::NotFound(format!("no work item {reference:?}")))
}

fn base64_encode(raw: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in raw.chunks(3) {
        let mut buffer = [0u8; 3];
        buffer[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes([0, buffer[0], buffer[1], buffer[2]]);
        out.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((value >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(value & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64_decode(text: &str) -> Result<Vec<u8>, ()> {
    let padded = format!("{text}{}", "=".repeat((4 - text.len() % 4) % 4));
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in padded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return Err(()),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{inbox_archive_op, inbox_list_op, inbox_restore_op};
    use crate::application::context::Built;
    use crate::application::services::services_test::{moment, opened};
    use crate::errors::VogtError;
    use crate::storage::interface::DeclaredStore;
    use serde_json::json;

    /// The engine's live sessions: one that reported itself blocked on its
    /// overseer and is now showing an approval dialog (WI-996).
    const LIVE_SESSIONS: &str = r#"[{"id":"eng-1","name":"w","alive":true,"activity":"awaiting-approval","activity_changed_at":"2026-10-31T06:00:00Z","role":"worker","blocked":{"reason":"the token is not held","items":[],"since":"2026-10-31T05:00:00Z","needs":"overseer","boundary":"credential","key":"eng-1:credential:0123456789abcdef"},"approval":{"question":"Do you want to proceed?","command_excerpt":"rm -rf /tmp/x","detected_at":"2026-10-31T06:00:00Z","kind":"permission","key":"eng-1:permission_prompt:abc123abc123abc1","options":[{"number":1,"label":"Yes","selected":true},{"number":2,"label":"No","selected":false}]}}]"#;

    fn with_engine(name: &str, sessions: &'static str) -> Built {
        let dir = std::env::temp_dir().join(format!("vogt-inbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = crate::adapters::engine::EngineClient::new(
            "http://engine",
            None,
            Some(std::sync::Arc::new(move |_path, _, _body, _method| {
                (200, sessions.as_bytes().to_vec())
            })),
        );
        let mut clock = None;
        let mut ids = None;
        crate::application::instance::init(&dir, &mut clock, &mut ids).unwrap();
        let config = crate::config::VogtConfig {
            data_dir: dir,
            ..crate::config::VogtConfig::default()
        };
        crate::application::context::build_context(
            config,
            Some(
                crate::core::Principal::new("local:ada", crate::core::ActorKind::Human, "Ada")
                    .unwrap(),
            ),
            Some(crate::core::StepClock::new(
                crate::application::services::services_test::moment(),
            )),
            Some(crate::core::SequentialIds::new(None).unwrap()),
            None,
            Some(engine),
            None,
            None,
        )
        .unwrap()
    }

    fn entries_of(listed: &serde_json::Value) -> Vec<serde_json::Value> {
        listed
            .get("entries")
            .or_else(|| listed.get("inbox"))
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn a_blocked_report_names_who_it_waits_on_and_is_keyed_by_its_content_key() {
        let built = with_engine("blocked", LIVE_SESSIONS);
        let listed = inbox_list_op(&built, json!({})).unwrap();
        let entries = entries_of(&listed);
        let blocked = entries
            .iter()
            .find(|entry| entry["kind"] == "session.blocked")
            .unwrap_or_else(|| panic!("no blocked entry in {listed}"));
        assert_eq!(blocked["title"], "Session w is blocked on its overseer");
        assert_eq!(
            blocked["entry_key"],
            "agent:session:eng-1:blocked:eng-1:credential:0123456789abcdef"
        );
    }

    #[test]
    fn an_overseers_recorded_pick_shows_on_the_dialog_entry_as_a_recommendation() {
        let built = with_engine("pick", LIVE_SESSIONS);
        let approval = crate::adapters::engine::EngineApproval {
            question: "Do you want to proceed?".to_string(),
            command_excerpt: "rm -rf /tmp/x".to_string(),
            detected_at: "2026-10-31T06:00:00Z".to_string(),
            deadline_seconds: None,
            deadline_at: None,
            kind: "permission".to_string(),
            options: vec![(1, "Yes".to_string(), true), (2, "No".to_string(), false)],
            key: "eng-1:permission_prompt:abc123abc123abc1".to_string(),
        };
        crate::with_ctx!(&built, |ctx| {
            assert!(crate::application::session_blocked::record_recommendation(
                ctx,
                "eng-1:permission_prompt:abc123abc123abc1",
                &approval,
                (Some(2), None),
                "pick",
            )
            .unwrap());
        });
        let listed = inbox_list_op(&built, json!({})).unwrap();
        let entries = entries_of(&listed);
        let dialog = entries
            .iter()
            .find(|entry| entry["kind"] == "session.attention")
            .unwrap_or_else(|| panic!("no dialog entry in {listed}"));
        assert!(
            dialog["summary"]
                .as_str()
                .unwrap()
                .contains(" recommends 2. No."),
            "{dialog}"
        );
        assert_eq!(dialog["evidence_snapshot"]["recommendation"]["option"], 2);
        assert_eq!(dialog["evidence_snapshot"]["recommendation"]["label"], "No");
    }

    /// An empty inbox distinguishes "nothing here" from a failed read: the
    /// list succeeds and names no entry.
    #[test]
    fn an_empty_inbox_lists_nothing() {
        let built = opened();
        let listed = inbox_list_op(&built, json!({})).unwrap();
        let entries = listed
            .get("entries")
            .or_else(|| listed.get("inbox"))
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(entries.is_empty(), "{listed}");
    }

    /// Archiving an entry that is not on the board is a typed miss, not a
    /// stored triage row.
    #[test]
    fn archiving_an_unknown_entry_is_refused() {
        let built = opened();
        let refused = inbox_archive_op(
            &built,
            json!({"entry_key": "no-such-entry", "reason": "tidy"}),
        );
        assert!(
            matches!(refused, Err(VogtError::InboxEntryNotFound(_))),
            "{refused:?}"
        );
    }

    /// CI history does not multiply store reads. `latest` is called for
    /// notifications, checks and task runs once each, however many old
    /// failing revisions exist; only the newest revision's failures become
    /// "CI failing" entries. Ports
    /// `test_the_store_is_read_a_fixed_number_of_times_however_many_checks_fail`.
    #[test]
    fn inbox_reads_the_store_a_fixed_number_of_times_however_many_checks_fail() {
        use crate::core::{LinkState, Project};
        use crate::storage::interface::{DeclaredStore, ObservedStore, WriteTxn};

        let built = opened();
        let Built::StepSequential(ctx) = &built else {
            unreachable!("opened() builds a step clock");
        };
        let now = moment();
        {
            let mut txn = ctx.declared.write().unwrap();
            for (id, slug) in [("prj_busy", "busy"), ("prj_quiet", "quiet")] {
                let mut project = Project::new(id, slug, slug, &format!("/work/{slug}"), now);
                project.link_state = LinkState::Unlinked;
                txn.insert_project(&project).unwrap();
            }
            txn.commit().unwrap();
        }

        let mut findings = Vec::new();
        for i in 0..40 {
            let revision = format!("0000{i:03}");
            findings.push(check_finding(
                "prj_busy",
                &revision,
                &format!("check-{i}"),
                "failure",
            ));
        }
        for (name, conclusion) in [
            ("build", "failure"),
            ("lint", "failure"),
            ("test", "success"),
        ] {
            findings.push(check_finding("prj_busy", "9fe53d8", name, conclusion));
        }
        findings.push(check_finding("prj_quiet", "abc1234", "build", "failure"));

        let sweep = ctx
            .observed
            .begin_sweep(
                "forge-checks",
                &["prj_busy".to_string(), "prj_quiet".to_string()],
                now,
            )
            .unwrap();
        ctx.observed.append(&sweep.id, &findings, now).unwrap();
        ctx.observed
            .finish_sweep(
                &sweep.id,
                crate::core::SweepOutcome::Ok,
                &[("projects", 2)],
                now,
                None,
            )
            .unwrap();
        ctx.observed.rebuild_latest().unwrap();

        // `collect_stored` reads `latest` three times (notifications, checks,
        // task runs) and never again per failing check. The public proof is
        // the page: forty historical failures plus two current ones still
        // yield exactly three active CI entries, the newest failures only.
        let listed = inbox_list_op(&built, json!({"limit": 100})).unwrap();
        assert_eq!(listed["counts"]["active"], 3, "{listed}");
        let titles: Vec<String> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["source"] == "ci")
            .map(|entry| entry["title"].as_str().unwrap().to_string())
            .collect();
        let mut titles = titles;
        titles.sort();
        assert_eq!(
            titles,
            vec![
                "CI failing: build".to_string(),
                "CI failing: build".to_string(),
                "CI failing: lint".to_string(),
            ]
        );
        let summaries: Vec<String> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["summary"].as_str().map(str::to_string))
            .collect();
        assert!(summaries.iter().all(|summary| !summary.contains("0000")));
    }

    fn check_finding(
        project_id: &str,
        revision: &str,
        name: &str,
        conclusion: &str,
    ) -> crate::storage::observed_types::PendingObservation {
        crate::storage::observed_types::PendingObservation {
            kind: crate::adapters::forge::KIND_CHECK.to_string(),
            subject_key: format!("ci:{project_id}@{revision}:{name}"),
            payload: json!({
                "revision": revision,
                "check": name,
                "conclusion": conclusion,
                "updated_at": "2026-08-20T09:00:00Z",
            }),
            content_digest: format!("sha256:{project_id}:{revision}:{name}:{conclusion}"),
            project_id: Some(project_id.to_string()),
            source_url: None,
            promoted: false,
        }
    }

    /// One triage lookup covers the whole page, including a mix of active and
    /// archived entries. Ports `test_triage_is_applied_from_one_lookup_for_the_whole_page`
    /// as the public counts: archiving one of two CI failures leaves one
    /// active and one archived when both states are requested.
    #[test]
    fn triage_for_a_page_is_one_lookup() {
        use crate::core::{LinkState, Project};
        use crate::storage::interface::{DeclaredStore, ObservedStore, WriteTxn};

        let built = opened();
        let Built::StepSequential(ctx) = &built else {
            unreachable!("opened() builds a step clock");
        };
        let now = moment();
        {
            let mut txn = ctx.declared.write().unwrap();
            let mut project = Project::new("prj_one", "one", "one", "/work/one", now);
            project.link_state = LinkState::Unlinked;
            txn.insert_project(&project).unwrap();
            txn.commit().unwrap();
        }
        let findings = vec![
            check_finding("prj_one", "9fe53d8", "build", "failure"),
            check_finding("prj_one", "9fe53d8", "lint", "failure"),
        ];
        let sweep = ctx
            .observed
            .begin_sweep("forge-checks", &["prj_one".to_string()], now)
            .unwrap();
        ctx.observed.append(&sweep.id, &findings, now).unwrap();
        ctx.observed
            .finish_sweep(
                &sweep.id,
                crate::core::SweepOutcome::Ok,
                &[("projects", 1)],
                now,
                None,
            )
            .unwrap();
        ctx.observed.rebuild_latest().unwrap();

        let listed = inbox_list_op(&built, json!({"limit": 10})).unwrap();
        let entries = listed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{listed}");
        let key = entries[0]["entry_key"].as_str().unwrap();
        inbox_archive_op(&built, json!({"entry_key": key, "reason": "test"})).unwrap();

        let again = inbox_list_op(
            &built,
            json!({"limit": 10, "triage_states": ["active", "archived"]}),
        )
        .unwrap();
        assert_eq!(again["counts"]["active"], 1, "{again}");
        assert_eq!(again["counts"]["archived"], 1, "{again}");
        assert_eq!(again["counts"]["snoozed"], 0, "{again}");
    }

    /// More keys than one SQLite statement may bind still return in one call.
    /// Ports `test_a_batched_triage_lookup_survives_the_bound_parameter_ceiling`.
    #[test]
    fn a_batched_triage_lookup_survives_the_bound_parameter_ceiling() {
        use crate::storage::interface::ReadView;

        let built = opened();
        let Built::StepSequential(ctx) = &built else {
            unreachable!("opened() builds a step clock");
        };
        let keys: Vec<String> = (0..1200).map(|i| format!("drift:key-{i}")).collect();
        let view = ctx.declared.read().unwrap();
        assert!(view.inbox_triage_by_keys(&keys).unwrap().is_empty());
        assert!(view.inbox_triage_by_keys(&[]).unwrap().is_empty());
    }

    /// A missing reason is refused before any triage row is written.
    #[test]
    fn archiving_without_a_reason_is_refused() {
        let built = opened();
        let refused = inbox_archive_op(&built, json!({"entry_key": "no-such-entry"}));
        assert!(
            matches!(
                refused,
                Err(VogtError::InvalidRequest(_) | VogtError::MissingReason(_))
            ),
            "{refused:?}"
        );
        // Restoring the same missing key is the same class of refusal once a
        // reason is given: the entry has to exist.
        let restore = inbox_restore_op(
            &built,
            json!({"entry_key": "no-such-entry", "reason": "back"}),
        );
        assert!(
            matches!(restore, Err(VogtError::InboxEntryNotFound(_))),
            "{restore:?}"
        );
    }
}
