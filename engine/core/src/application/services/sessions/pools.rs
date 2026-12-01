//! Pool telemetry gathering and budget-aware pool selection for session starts
//! and `quota_paused` failover (WI-5061).

use super::*;
use crate::application::services::now_of;
use crate::application::usage;
use crate::config::ProviderPool;
use crate::core::pool_dispatch::{
    self, PoolDecision, PoolRequest, PoolSpec, PoolTelemetry, SelectedPool,
};

/// Convert deployment `ProviderPool` config entries into pure `PoolSpec`s.
pub(crate) fn pool_specs(pools: &[ProviderPool]) -> Vec<PoolSpec> {
    pools
        .iter()
        .map(|pool| PoolSpec {
            name: pool.name.clone(),
            provider: pool.provider.clone(),
            account: pool.account.clone(),
            template: pool.template.clone(),
            family: pool.family.clone(),
            models: pool.models.clone(),
            tiers: pool.tiers.clone(),
            limit_5h_tokens: pool.limit_5h_tokens,
            limit_7d_tokens: pool.limit_7d_tokens,
            max_concurrent: pool.max_concurrent.map(|cap| cap as usize),
            purposes: pool.purposes.clone(),
            priority: pool.priority,
        })
        .collect()
}

/// Which agent/provider tag a live engine session runs (`claude`, `codex`,
/// `opencode`, `agy`).
pub(crate) fn session_agent_tag(session: &EngineSession) -> Option<String> {
    if let Some(agent) = session.conversation_agent.as_deref() {
        let tag = pool_dispatch::template_tag(agent);
        if !tag.is_empty() {
            return Some(tag);
        }
    }
    session
        .template
        .as_deref()
        .map(pool_dispatch::template_tag)
        .filter(|tag| !tag.is_empty())
}

/// Whether `session` belongs to `pool` for WIP concurrency and quota-pause
/// accounting.
pub(crate) fn session_matches_pool(session: &EngineSession, pool: &PoolSpec) -> bool {
    let Some(agent) = session_agent_tag(session) else {
        return false;
    };
    if agent != pool.provider {
        return false;
    }
    if matches!(pool.provider.as_str(), "claude" | "agy") {
        return session.account.as_deref() == pool.account.as_deref();
    }
    if let Some(acct) = session.account.as_deref() {
        return pool.account.as_deref() == Some(acct);
    }
    if !pool.models.is_empty() {
        if let Some(model) = session
            .economics
            .as_ref()
            .and_then(|econ| econ.get("model"))
            .and_then(Value::as_str)
        {
            return pool.serves_model(model);
        }
    }
    true
}

/// Find the pool name a live session is running on, if any declared pool matches.
pub(crate) fn pool_for_session<'a>(
    session: &EngineSession,
    pools: &'a [PoolSpec],
) -> Option<&'a PoolSpec> {
    pools
        .iter()
        .find(|pool| session_matches_pool(session, pool))
}

fn parse_rfc3339_moment(text: &str) -> Option<Moment> {
    let parsed = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(Moment::from_unix(
        parsed.timestamp(),
        parsed.timestamp_subsec_nanos(),
    ))
}

fn measured_session_tokens(session: &EngineSession) -> Option<i64> {
    let econ = session.economics.as_ref()?;
    if econ.get("usage_measured").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let get = |key: &str| econ.get(key).and_then(Value::as_i64).unwrap_or(0);
    Some(
        get("input_tokens")
            + get("output_tokens")
            + get("cache_read_tokens")
            + get("cache_creation_tokens"),
    )
}

/// Gather per-pool telemetry from live engine sessions and configured
/// `usage_accounts` transcripts.
pub(crate) fn gather_pool_telemetry<C, I>(
    ctx: &AppContext<C, I>,
    specs: &[PoolSpec],
    live_sessions: &[EngineSession],
    now: Moment,
) -> Vec<PoolTelemetry>
where
    C: Clock,
    I: IdFactory,
{
    let mut out = Vec::with_capacity(specs.len());
    for pool in specs {
        let mut obs = PoolTelemetry::empty(&pool.name);
        let mut live_tokens: i64 = 0;
        let mut live_measured = false;

        for session in live_sessions {
            if !session_matches_pool(session, pool) {
                continue;
            }
            if session.alive && !session.hibernated() {
                obs.active_sessions += 1;
            }
            if let Some(pause) = &session.quota_paused {
                let until = parse_rfc3339_moment(&pause.resumes_at)
                    .unwrap_or_else(|| Moment::from_unix(now.unix_seconds() + 3600, now.nanos()));
                if until.unix_seconds() > now.unix_seconds()
                    || (until.unix_seconds() == now.unix_seconds() && until.nanos() > now.nanos())
                {
                    let replace = obs.quota_paused_until.is_none_or(|cur| {
                        until.unix_seconds() > cur.unix_seconds()
                            || (until.unix_seconds() == cur.unix_seconds()
                                && until.nanos() > cur.nanos())
                    });
                    if replace {
                        obs.quota_paused_until = Some(until);
                        obs.quota_paused_message = Some(pause.message.clone());
                    }
                }
            }
            if let Some(tokens) = measured_session_tokens(session) {
                live_tokens += tokens;
                live_measured = true;
            }
        }

        let matched_account = ctx.config.usage_accounts.iter().find(|acct| {
            acct.agent == pool.provider
                && (pool.account.as_deref() == Some(acct.name.as_str())
                    || (pool.account.is_none() && acct.name == pool.name))
        });
        if let Some(acct) = matched_account {
            let reading = usage::account_telemetry(acct, now);
            obs.account_limited = reading.limited;
            obs.tokens_5h = reading.tokens_5h;
            obs.tokens_7d = reading.tokens_7d;
            obs.used_percent_5h = reading.used_percent_5h;
            obs.used_percent_7d = reading.used_percent_7d;
            obs.usage_source = reading.usage_source;
            obs.observed_at = reading.observed_at;
        }
        if obs.usage_source == "unknown" && live_measured {
            obs.tokens_5h = Some(live_tokens);
            obs.tokens_7d = Some(live_tokens);
            obs.usage_source = "live_sessions".to_string();
            obs.observed_at = Some(now);
        }
        out.push(obs);
    }
    out
}

/// Find the author's model/provider family for a work item so a `review` start
/// routes to a different family (WI-5061).
pub(crate) fn author_family_for_work_item<C, I>(
    ctx: &AppContext<C, I>,
    work_item_ref: &str,
) -> Result<Option<String>, VogtError>
where
    C: Clock,
    I: IdFactory,
{
    let view = ctx.declared.read()?;
    let Ok(item) = resolve::work_item(&view, work_item_ref) else {
        return Ok(None);
    };
    let sessions = view.list_sessions(None, Some(&item.id), true, 100, 0)?;
    // Prefer the session named in the latest hand-off comment when it matches a
    // recorded session on this item.
    if let Ok(comments) = view.comments_for(&item.id, 100, false) {
        if let Some(handoff_session) = comments.iter().find_map(|comment| {
            (comment.kind == "handoff")
                .then(|| {
                    comment
                        .handoff
                        .as_ref()
                        .and_then(|h| h.get("session"))
                        .and_then(Value::as_str)
                })
                .flatten()
        }) {
            if let Some(author) = sessions
                .iter()
                .find(|s| s.id == handoff_session || s.engine_session_id == handoff_session)
            {
                let fam = pool_dispatch::model_family(
                    author.template.as_deref(),
                    author.model.as_deref(),
                    None,
                );
                if fam != "unknown" {
                    return Ok(Some(fam));
                }
            }
        }
    }
    // Fall back to the newest non-review session on the item.
    for session in &sessions {
        if session.purpose.as_deref() == Some("review") {
            continue;
        }
        let fam = pool_dispatch::model_family(
            session.template.as_deref(),
            session.model.as_deref(),
            None,
        );
        if fam != "unknown" {
            return Ok(Some(fam));
        }
    }
    Ok(None)
}

/// Run the budget-aware pool selector for a session start when `provider_pools`
/// is configured and the caller did not specify both `template` and `model`
/// (and is not resuming an existing conversation).
pub(crate) fn route_session_start<C, I>(
    ctx: &AppContext<C, I>,
    engine: &EngineClient,
    original: &StartSessionParams,
    effective_purpose: Option<&str>,
    exclude_pools: &[String],
) -> Result<Option<SelectedPool>, VogtError>
where
    C: Clock + 'static,
    I: IdFactory + 'static,
{
    if ctx.config.provider_pools.is_empty() || original.resume.is_some() {
        return Ok(None);
    }
    let has_explicit_template = original.template.is_some();
    let has_explicit_model = original.model.is_some();
    if has_explicit_template && has_explicit_model {
        return Ok(None);
    }
    let is_agent_start = effective_purpose.is_some()
        || original.role == "oversight"
        || has_explicit_template
        || has_explicit_model
        || original
            .task
            .as_deref()
            .is_some_and(|task| !task.trim().is_empty());
    if !is_agent_start {
        return Ok(None);
    }

    let specs = pool_specs(&ctx.config.provider_pools);
    let live_sessions = engine.list_sessions()?;
    let now = now_of(&ctx.clock);
    let telemetry = gather_pool_telemetry(ctx, &specs, &live_sessions, now);
    let author_family = if effective_purpose == Some("review") {
        let item_ref = original
            .review_of
            .as_deref()
            .or(original.work_item.as_deref())
            .or(original.from_handoff.as_deref());
        match item_ref {
            Some(reference) => author_family_for_work_item(ctx, reference)?,
            None => None,
        }
    } else {
        None
    };

    let request = PoolRequest {
        purpose: effective_purpose.map(str::to_string),
        role: original.role.clone(),
        explicit_template: original.template.clone(),
        explicit_model: original.model.clone(),
        explicit_account: original.account.clone(),
        author_family,
        exclude_pools: exclude_pools.to_vec(),
        now,
    };
    match pool_dispatch::select_pool(&specs, &telemetry, &request) {
        PoolDecision::Selected(selected) => Ok(Some(*selected)),
        PoolDecision::NoPoolAvailable { reason, .. } => {
            tracing::warn!(
                target: "vogt.sessions",
                purpose = effective_purpose.unwrap_or(""),
                role = %original.role,
                "session.start refused by pool dispatcher: {reason}"
            );
            Err(VogtError::InvalidRequest(reason))
        }
    }
}

/// Apply a `SelectedPool` onto the resolved start parameters.
pub(crate) fn apply_selected_pool(
    params: &mut StartSessionParams,
    selected: &SelectedPool,
    caller_set_account: bool,
    caller_set_effort: bool,
) {
    params.template = Some(selected.template.clone());
    params.model = selected.model.clone();
    if pool_dispatch::template_tag(&selected.template) == "opencode" && !caller_set_effort {
        params.effort = None;
    }
    if !caller_set_account
        && selected.account.is_some()
        && matches!(selected.provider.as_str(), "claude" | "agy")
    {
        params.account = selected.account.clone();
    }
}
