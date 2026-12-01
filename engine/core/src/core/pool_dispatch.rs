//! Budget-aware provider pool dispatcher (WI-5061).
//! Ports `src/vogt/core/pool_dispatch.py`.
//!
//! Pure domain rules: given the deployment's declared provider pools, each
//! pool's live telemetry (concurrency, 5h/7d token usage or provider window
//! percentages, and active `quota_paused` / limit signals), and a session start
//! request (purpose, role, optional explicit template/model/account, review
//! author family, excluded failover pools, and clock `now`), pick the pool
//! with the best headroom or refuse with an explanation naming every pool.
//!
//! Pure: nothing here reads storage, the engine, files, or ambient time.

use std::collections::BTreeMap;

use serde::Serialize;

use super::Moment;

/// Model capability tier a purpose targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Small,
    Mid,
    High,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Mid => "mid",
            Self::High => "high",
        }
    }
}

/// Pure domain view of a configured `ProviderPool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSpec {
    pub name: String,
    pub provider: String,
    pub account: Option<String>,
    pub template: Option<String>,
    pub family: Option<String>,
    pub models: Vec<String>,
    pub tiers: BTreeMap<String, String>,
    pub limit_5h_tokens: Option<i64>,
    pub limit_7d_tokens: Option<i64>,
    pub max_concurrent: Option<usize>,
    pub purposes: Vec<String>,
    pub priority: i64,
}

impl PoolSpec {
    /// Template name to send to the engine when this pool is chosen.
    pub fn effective_template(&self) -> &str {
        self.template.as_deref().unwrap_or(self.provider.as_str())
    }

    /// Whether this pool can serve `model` when the caller named one.
    pub fn serves_model(&self, model: &str) -> bool {
        if self.models.is_empty() && self.tiers.is_empty() {
            return true;
        }
        self.models.iter().any(|m| m == model) || self.tiers.values().any(|m| m == model)
    }
}

/// Live telemetry for one pool, observed from transcripts and live sessions.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolTelemetry {
    pub pool_name: String,
    pub active_sessions: usize,
    pub quota_paused_until: Option<Moment>,
    pub quota_paused_message: Option<String>,
    pub account_limited: bool,
    pub tokens_5h: Option<i64>,
    pub tokens_7d: Option<i64>,
    pub used_percent_5h: Option<f64>,
    pub used_percent_7d: Option<f64>,
    pub usage_source: String,
    pub observed_at: Option<Moment>,
}

impl PoolTelemetry {
    pub fn empty(pool_name: impl Into<String>) -> Self {
        Self {
            pool_name: pool_name.into(),
            active_sessions: 0,
            quota_paused_until: None,
            quota_paused_message: None,
            account_limited: false,
            tokens_5h: None,
            tokens_7d: None,
            used_percent_5h: None,
            used_percent_7d: None,
            usage_source: "unknown".to_string(),
            observed_at: None,
        }
    }
}

/// What a start asks the pool dispatcher to route.
#[derive(Debug, Clone)]
pub struct PoolRequest {
    pub purpose: Option<String>,
    pub role: String,
    pub explicit_template: Option<String>,
    pub explicit_model: Option<String>,
    pub explicit_account: Option<String>,
    pub author_family: Option<String>,
    pub exclude_pools: Vec<String>,
    pub now: Moment,
}

/// Why one pool was skipped during selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolRejection {
    pub pool: String,
    pub reason: String,
}

/// The winning pool and the evidence behind choosing it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SelectedPool {
    pub pool: String,
    pub provider: String,
    pub template: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub family: String,
    pub tier: Tier,
    /// Remaining headroom percentage in `[0.0, 100.0]`, or `None` when no
    /// 5h/7d limit or usage telemetry was available (never faked as 100%).
    pub headroom_pct: Option<f64>,
    pub active_sessions: usize,
    pub max_concurrent: Option<usize>,
    pub usage_source: String,
    pub observed_at: Option<String>,
    pub reason: String,
    pub rejected: Vec<PoolRejection>,
}

/// Result of pool selection.
#[derive(Debug, Clone, PartialEq)]
pub enum PoolDecision {
    Selected(Box<SelectedPool>),
    NoPoolAvailable {
        reason: String,
        rejected: Vec<PoolRejection>,
    },
}

/// Canonical template tag for matching a caller's template string to a pool
/// provider (`claude`, `codex`, `opencode`, `agy`).
pub fn template_tag(template: &str) -> String {
    let folded = template.trim().to_lowercase();
    for agent in ["claude", "codex", "opencode", "agy"] {
        if folded == agent || folded.ends_with(&format!("({agent})")) {
            return agent.to_string();
        }
    }
    if folded.starts_with("claude code") {
        return "claude".to_string();
    }
    if folded.starts_with("antigravity") {
        return "agy".to_string();
    }
    folded
}

/// Effective routing purpose: an oversight-role start with no explicit purpose
/// routes as `"oversight"`.
pub fn effective_routing_purpose<'a>(purpose: Option<&'a str>, role: &str) -> Option<&'a str> {
    match purpose {
        Some(p) => Some(p),
        None if role == "oversight" => Some("oversight"),
        None => None,
    }
}

/// Target model tier for a routing purpose.
pub fn tier_for_purpose(purpose: Option<&str>, role: &str) -> Tier {
    match effective_routing_purpose(purpose, role) {
        Some("mechanical") => Tier::Small,
        Some("implement" | "investigate" | "oversight") => Tier::Mid,
        Some("implement-careful" | "review" | "design") => Tier::High,
        _ => Tier::Mid,
    }
}

/// Derive the provider/model family for cross-family review routing.
///
/// Explicit pool `family` wins; next the model name (important for `opencode`
/// or routed models); finally the provider/template tag.
pub fn model_family(
    provider: Option<&str>,
    model: Option<&str>,
    explicit_family: Option<&str>,
) -> String {
    if let Some(family) = explicit_family.map(str::trim).filter(|s| !s.is_empty()) {
        return family.to_lowercase();
    }
    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = model.to_lowercase();
        if matches!(lower.as_str(), "opus" | "sonnet" | "haiku" | "fable")
            || lower.starts_with("claude-")
            || lower.starts_with("anthropic/")
            || lower.contains("/claude-")
        {
            return "anthropic".to_string();
        }
        if lower.starts_with("gpt-")
            || lower.starts_with("openai/")
            || lower.contains("/gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.starts_with("codex")
        {
            return "openai".to_string();
        }
        if lower.starts_with("gemini-")
            || lower.starts_with("google/")
            || lower.contains("/gemini-")
        {
            return "google".to_string();
        }
        if lower.starts_with("grok-") || lower.starts_with("xai/") || lower.contains("/grok-") {
            return "xai".to_string();
        }
        if lower.starts_with("deepseek-") || lower.contains("/deepseek-") {
            return "deepseek".to_string();
        }
    }
    if let Some(provider) = provider.map(str::trim).filter(|s| !s.is_empty()) {
        return match template_tag(provider).as_str() {
            "claude" => "anthropic".to_string(),
            "codex" => "openai".to_string(),
            "agy" => "google".to_string(),
            other => other.to_string(),
        };
    }
    "unknown".to_string()
}

fn has_model_token(model: &str, keywords: &[&str]) -> bool {
    model
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .any(|part| keywords.iter().any(|kw| part.eq_ignore_ascii_case(kw)))
}

fn is_small_model(model: &str) -> bool {
    has_model_token(model, &["haiku", "flash", "mini", "lite", "nano", "small"])
}

fn is_high_model(model: &str) -> bool {
    has_model_token(model, &["opus", "pro", "max", "heavy", "high", "ultra"])
}

fn is_mid_model(model: &str) -> bool {
    has_model_token(model, &["sonnet", "mid", "medium", "standard"])
}

/// Choose the model id on `pool` for `tier`, honouring an explicit caller model
/// or the pool's `tiers` map first, then classifying `pool.models`.
///
/// Returns `None` when `pool` declares neither `tiers` nor `models`, so the
/// provider CLI runs its own default (never injecting an incompatible alias).
pub fn select_model_for_tier(
    pool: &PoolSpec,
    tier: Tier,
    explicit_model: Option<&str>,
) -> Option<String> {
    if let Some(model) = explicit_model {
        return Some(model.to_string());
    }
    if let Some(model) = pool.tiers.get(tier.as_str()) {
        return Some(model.clone());
    }
    if pool.models.is_empty() {
        return None;
    }
    match tier {
        Tier::Small => pool
            .models
            .iter()
            .find(|m| is_small_model(m))
            .or_else(|| pool.models.first())
            .cloned(),
        Tier::Mid => pool
            .models
            .iter()
            .find(|m| is_mid_model(m))
            .or_else(|| {
                pool.models
                    .iter()
                    .find(|m| !is_small_model(m) && !is_high_model(m))
            })
            .or_else(|| pool.models.iter().find(|m| !is_small_model(m)))
            .or_else(|| pool.models.first())
            .cloned(),
        Tier::High => pool
            .models
            .iter()
            .find(|m| is_high_model(m))
            .or_else(|| pool.models.last())
            .cloned(),
    }
}

fn moment_later(left: Moment, right: Moment) -> bool {
    left.unix_seconds() > right.unix_seconds()
        || (left.unix_seconds() == right.unix_seconds() && left.nanos() > right.nanos())
}

struct Candidate<'a> {
    pool: &'a PoolSpec,
    telemetry: PoolTelemetry,
    model: Option<String>,
    family: String,
    headroom_pct: Option<f64>,
    /// Basis points `[0, 10000]` used for deterministic ranking; unknown
    /// headroom ranks as `10_000` so an unexhausted pool with no token meter
    /// (e.g. agy) can be chosen over a nearly spent pool.
    headroom_bps: i64,
}

/// Pick the best eligible pool with headroom, or refuse with a clear reason
/// naming every pool and why it could not be used.
pub fn select_pool(
    pools: &[PoolSpec],
    telemetry: &[PoolTelemetry],
    request: &PoolRequest,
) -> PoolDecision {
    let routing_purpose = effective_routing_purpose(request.purpose.as_deref(), &request.role);
    let tier = tier_for_purpose(request.purpose.as_deref(), &request.role);
    let by_name: BTreeMap<&str, &PoolTelemetry> = telemetry
        .iter()
        .map(|row| (row.pool_name.as_str(), row))
        .collect();

    if pools.is_empty() {
        return PoolDecision::NoPoolAvailable {
            reason: "no provider_pools are configured".to_string(),
            rejected: Vec::new(),
        };
    }

    let wanted_tag = request.explicit_template.as_deref().map(template_tag);
    let mut rejected = Vec::new();
    let mut candidates = Vec::new();

    for pool in pools {
        let obs = by_name
            .get(pool.name.as_str())
            .copied()
            .cloned()
            .unwrap_or_else(|| PoolTelemetry::empty(&pool.name));

        if request.exclude_pools.iter().any(|name| name == &pool.name) {
            rejected.push(PoolRejection {
                pool: pool.name.clone(),
                reason: "excluded (failover source)".to_string(),
            });
            continue;
        }

        if let (Some(explicit), Some(tag)) = (request.explicit_template.as_deref(), &wanted_tag) {
            let pool_tag = template_tag(pool.effective_template());
            if pool.effective_template() != explicit && pool.provider != *tag && pool_tag != *tag {
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!(
                        "template mismatch (pool runs '{}', requested '{}')",
                        pool.effective_template(),
                        explicit
                    ),
                });
                continue;
            }
        }

        if let Some(explicit_acct) = request.explicit_account.as_deref() {
            if pool.account.as_deref() != Some(explicit_acct) {
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!(
                        "account mismatch (pool account '{}', requested '{}')",
                        pool.account.as_deref().unwrap_or("none"),
                        explicit_acct
                    ),
                });
                continue;
            }
        }

        if let Some(explicit_model) = request.explicit_model.as_deref() {
            if !pool.serves_model(explicit_model) {
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!("model '{explicit_model}' is not served by pool"),
                });
                continue;
            }
        }

        if let Some(purpose) = routing_purpose {
            if !pool.purposes.is_empty() && !pool.purposes.iter().any(|p| p == purpose) {
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!("purpose '{purpose}' not allowed on pool"),
                });
                continue;
            }
        }

        let selected_model = select_model_for_tier(pool, tier, request.explicit_model.as_deref());
        let family = model_family(
            Some(&pool.provider),
            selected_model.as_deref(),
            pool.family.as_deref(),
        );

        if routing_purpose == Some("review") {
            if let Some(author_family) = request
                .author_family
                .as_deref()
                .filter(|f| !f.is_empty() && *f != "unknown")
            {
                if family.eq_ignore_ascii_case(author_family) {
                    rejected.push(PoolRejection {
                        pool: pool.name.clone(),
                        reason: format!(
                            "same family '{author_family}' as author (review requires a different family)"
                        ),
                    });
                    continue;
                }
            }
        }

        if let Some(until) = obs.quota_paused_until {
            if moment_later(until, request.now) {
                let detail = obs
                    .quota_paused_message
                    .as_deref()
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default();
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!("quota_paused until {}{detail}", until.to_json()),
                });
                continue;
            }
        }

        if obs.account_limited {
            rejected.push(PoolRejection {
                pool: pool.name.clone(),
                reason: "provider limit reached (usage telemetry)".to_string(),
            });
            continue;
        }

        if let Some(cap) = pool.max_concurrent {
            if obs.active_sessions >= cap {
                rejected.push(PoolRejection {
                    pool: pool.name.clone(),
                    reason: format!("at max_concurrent ({}/{cap})", obs.active_sessions),
                });
                continue;
            }
        }

        let mut remaining_ratios: Vec<f64> = Vec::new();
        let mut limit_rejection: Option<String> = None;

        if let Some(pct) = obs.used_percent_5h {
            if pct >= 100.0 {
                limit_rejection = Some(format!("5h limit reached ({pct:.0}%)"));
            } else {
                remaining_ratios.push(((100.0 - pct) / 100.0).clamp(0.0, 1.0));
            }
        } else if let (Some(limit), Some(used)) = (pool.limit_5h_tokens, obs.tokens_5h) {
            if used >= limit {
                limit_rejection = Some(format!("5h token limit reached ({used}/{limit})"));
            } else {
                remaining_ratios.push(((limit - used) as f64 / limit as f64).clamp(0.0, 1.0));
            }
        }

        if limit_rejection.is_none() {
            if let Some(pct) = obs.used_percent_7d {
                if pct >= 100.0 {
                    limit_rejection = Some(format!("7d limit reached ({pct:.0}%)"));
                } else {
                    remaining_ratios.push(((100.0 - pct) / 100.0).clamp(0.0, 1.0));
                }
            } else if let (Some(limit), Some(used)) = (pool.limit_7d_tokens, obs.tokens_7d) {
                if used >= limit {
                    limit_rejection = Some(format!("7d token limit reached ({used}/{limit})"));
                } else {
                    remaining_ratios.push(((limit - used) as f64 / limit as f64).clamp(0.0, 1.0));
                }
            }
        }

        if let Some(why) = limit_rejection {
            rejected.push(PoolRejection {
                pool: pool.name.clone(),
                reason: why,
            });
            continue;
        }

        let headroom_pct = if remaining_ratios.is_empty() {
            None
        } else {
            let min_ratio = remaining_ratios
                .into_iter()
                .fold(f64::INFINITY, f64::min)
                .clamp(0.0, 1.0);
            Some((min_ratio * 1000.0).round() / 10.0)
        };
        let headroom_bps = headroom_pct
            .map(|pct| (pct * 100.0).round() as i64)
            .unwrap_or(10_000);

        candidates.push(Candidate {
            pool,
            telemetry: obs,
            model: selected_model,
            family,
            headroom_pct,
            headroom_bps,
        });
    }

    if candidates.is_empty() {
        let label = routing_purpose.unwrap_or("default");
        let detail = rejected
            .iter()
            .map(|item| format!("{} ({})", item.pool, item.reason))
            .collect::<Vec<_>>()
            .join("; ");
        return PoolDecision::NoPoolAvailable {
            reason: format!("no provider pool has headroom for purpose '{label}': {detail}"),
            rejected,
        };
    }

    candidates.sort_by(|left, right| {
        left.pool
            .priority
            .cmp(&right.pool.priority)
            .then_with(|| right.headroom_bps.cmp(&left.headroom_bps))
            .then_with(|| {
                left.telemetry
                    .active_sessions
                    .cmp(&right.telemetry.active_sessions)
            })
            .then_with(|| left.pool.name.cmp(&right.pool.name))
    });

    let winner = candidates.remove(0);
    let headroom_text = match winner.headroom_pct {
        Some(pct) => format!("{pct:.1}% headroom ({})", winner.telemetry.usage_source),
        None => format!("headroom unknown ({})", winner.telemetry.usage_source),
    };
    let wip_text = match winner.pool.max_concurrent {
        Some(cap) => format!("{}/{cap} active", winner.telemetry.active_sessions),
        None => format!("{} active", winner.telemetry.active_sessions),
    };
    let purpose_text = routing_purpose.unwrap_or("default");
    let reason = format!(
        "selected pool '{}' for purpose '{}' (tier {}, family {}, {headroom_text}, {wip_text})",
        winner.pool.name,
        purpose_text,
        tier.as_str(),
        winner.family
    );

    PoolDecision::Selected(Box::new(SelectedPool {
        pool: winner.pool.name.clone(),
        provider: winner.pool.provider.clone(),
        template: winner.pool.effective_template().to_string(),
        account: winner.pool.account.clone(),
        model: winner.model,
        family: winner.family,
        tier,
        headroom_pct: winner.headroom_pct,
        active_sessions: winner.telemetry.active_sessions,
        max_concurrent: winner.pool.max_concurrent,
        usage_source: winner.telemetry.usage_source,
        observed_at: winner.telemetry.observed_at.map(|m| m.to_json()),
        reason,
        rejected,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Moment {
        Moment::from_unix(1_800_000_000, 0)
    }

    fn pool(name: &str, provider: &str, account: Option<&str>) -> PoolSpec {
        PoolSpec {
            name: name.to_string(),
            provider: provider.to_string(),
            account: account.map(str::to_string),
            template: None,
            family: None,
            models: Vec::new(),
            tiers: BTreeMap::new(),
            limit_5h_tokens: None,
            limit_7d_tokens: None,
            max_concurrent: None,
            purposes: Vec::new(),
            priority: 0,
        }
    }

    fn req(purpose: Option<&str>, role: &str) -> PoolRequest {
        PoolRequest {
            purpose: purpose.map(str::to_string),
            role: role.to_string(),
            explicit_template: None,
            explicit_model: None,
            explicit_account: None,
            author_family: None,
            exclude_pools: Vec::new(),
            now: now(),
        }
    }

    #[test]
    fn purpose_routes_mechanical_small_implement_mid_review_cross_family_and_oversight() {
        let mut claude = pool("claude-main", "claude", Some("acct1"));
        claude.models = vec!["haiku".into(), "sonnet".into(), "opus".into()];
        claude.purposes = vec!["mechanical".into(), "implement".into(), "review".into()];

        let mut agy = pool("agy-1", "agy", Some("agy1"));
        agy.models = vec!["gemini-2.5-flash".into(), "gemini-2.5-pro".into()];
        agy.purposes = vec![
            "mechanical".into(),
            "implement".into(),
            "review".into(),
            "oversight".into(),
        ];

        // Mechanical -> small model
        let mut r = req(Some("mechanical"), "worker");
        r.explicit_template = Some("claude".into());
        let PoolDecision::Selected(sel) = select_pool(&[claude.clone(), agy.clone()], &[], &r)
        else {
            panic!("expected selection");
        };
        assert_eq!(sel.tier, Tier::Small);
        assert_eq!(sel.model.as_deref(), Some("haiku"));

        // Implement -> mid tier
        let mut r = req(Some("implement"), "worker");
        r.explicit_template = Some("claude".into());
        let PoolDecision::Selected(sel) = select_pool(&[claude.clone(), agy.clone()], &[], &r)
        else {
            panic!("expected selection");
        };
        assert_eq!(sel.tier, Tier::Mid);
        assert_eq!(sel.model.as_deref(), Some("sonnet"));

        // Review -> different family from author (author was google/agy -> picks anthropic/claude)
        let mut r = req(Some("review"), "worker");
        r.author_family = Some("google".into());
        let PoolDecision::Selected(sel) = select_pool(&[claude.clone(), agy.clone()], &[], &r)
        else {
            panic!("expected selection");
        };
        assert_eq!(sel.pool, "claude-main");
        assert_eq!(sel.family, "anthropic");
        assert_eq!(sel.model.as_deref(), Some("opus"));

        // Oversight -> configured oversight pool with headroom (not claude-main)
        let r = req(None, "oversight");
        let PoolDecision::Selected(sel) = select_pool(&[claude, agy], &[], &r) else {
            panic!("expected selection");
        };
        assert_eq!(sel.pool, "agy-1");
        assert_eq!(sel.tier, Tier::Mid);
    }

    #[test]
    fn picks_pool_with_best_5h_7d_headroom_and_respects_wip_and_quota_pause() {
        let mut p1 = pool("agy-1", "agy", Some("agy1"));
        p1.limit_5h_tokens = Some(1_000_000);
        p1.max_concurrent = Some(2);

        let mut p2 = pool("agy-2", "agy", Some("agy2"));
        p2.limit_5h_tokens = Some(1_000_000);
        p2.max_concurrent = Some(2);

        let mut t1 = PoolTelemetry::empty("agy-1");
        t1.tokens_5h = Some(800_000);
        t1.usage_source = "transcript".into();

        let mut t2 = PoolTelemetry::empty("agy-2");
        t2.tokens_5h = Some(200_000);
        t2.usage_source = "transcript".into();

        let PoolDecision::Selected(sel) = select_pool(
            &[p1.clone(), p2.clone()],
            &[t1.clone(), t2.clone()],
            &req(Some("implement"), "worker"),
        ) else {
            panic!("expected selection");
        };
        assert_eq!(sel.pool, "agy-2");
        assert_eq!(sel.headroom_pct, Some(80.0));

        // Now agy-2 is quota_paused -> fails over to agy-1.
        t2.quota_paused_until = Some(Moment::from_unix(1_800_003_600, 0));
        t2.quota_paused_message = Some("Individual quota reached".into());
        let PoolDecision::Selected(sel) = select_pool(
            &[p1.clone(), p2.clone()],
            &[t1.clone(), t2.clone()],
            &req(Some("implement"), "worker"),
        ) else {
            panic!("expected failover to agy-1");
        };
        assert_eq!(sel.pool, "agy-1");
        assert_eq!(sel.rejected.len(), 1);
        assert!(sel.rejected[0].reason.contains("quota_paused"));

        // Now agy-1 hits max_concurrent -> refuses with a clear reason naming both.
        t1.active_sessions = 2;
        let PoolDecision::NoPoolAvailable { reason, rejected } =
            select_pool(&[p1, p2], &[t1, t2], &req(Some("implement"), "worker"))
        else {
            panic!("expected refusal");
        };
        assert_eq!(rejected.len(), 2);
        assert!(reason.contains("agy-1"), "{reason}");
        assert!(reason.contains("max_concurrent"), "{reason}");
        assert!(reason.contains("agy-2"), "{reason}");
        assert!(reason.contains("quota_paused"), "{reason}");
    }
}
