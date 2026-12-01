//! Recognising a provider's quota or usage-limit refusal on a session's screen
//! (WI-5057), and a policy hook refusing the same thing over and over.
//!
//! An agent whose provider says "limit reached" sits at its prompt exactly like
//! one that finished a turn, so autopilot nudged it every minute into the same
//! wall (WI-5051). The pattern table below names each agent's wording; a hit
//! carries the provider's own reset time when it prints one, so the engine can
//! pause the session until then rather than guess.
//!
//! Only the last ten non-blank lines are read, as for the other autopilot
//! screen checks: an old message scrolled up must not pause a healthy session.

use std::{sync::LazyLock, time::Duration};

use regex::Regex;
use time::OffsetDateTime;

/// How long a pause lasts when the message names no reset time.
pub const FALLBACK_PAUSE: Duration = Duration::from_secs(3600);
/// The longest pause the engine will trust, so a misparsed duration cannot
/// park a session for good.
pub const MAX_PAUSE: Duration = Duration::from_secs(8 * 24 * 3600);

/// A quota or usage-limit message found on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaHit {
    /// The matching line, trimmed and capped.
    pub message: String,
    /// The quota pool that is spent: the agent, plus its tier when named.
    pub pool: String,
    /// How long until the provider says it lifts; `None` when it did not say.
    pub resets_in: Option<Duration>,
}

impl QuotaHit {
    /// How long to pause for: the provider's figure (capped) or the fallback.
    pub fn pause_for(&self) -> Duration {
        self.resets_in.unwrap_or(FALLBACK_PAUSE).min(MAX_PAUSE)
    }
}

struct Pattern {
    /// Agents it applies to; empty means every agent.
    agents: &'static [&'static str],
    re: LazyLock<Regex>,
}

macro_rules! pattern {
    ($agents:expr, $re:expr) => {
        Pattern {
            agents: $agents,
            re: LazyLock::new(|| Regex::new($re).expect("static regex")),
        }
    };
}

/// The pattern table. Each entry matches one line.
static PATTERNS: [Pattern; 7] = [
    // agy: `⚠ Individual quota reached. Please upgrade ... Resets in 1h1m6s.`
    pattern!(&["agy"], r"(?i)\bquota\s+(?:reached|exceeded|exhausted)\b"),
    pattern!(&["agy"], r"\bRESOURCE_EXHAUSTED\b"),
    // Claude Code: `Claude usage limit reached. Your limit will reset at 3pm`,
    // `5-hour limit reached ∙ resets 3pm`, `Weekly limit reached`.
    pattern!(
        &["claude"],
        r"(?i)\b(?:usage\s+limit|(?:5-hour|five-hour|weekly|opus|session)\s+limit)\s+(?:reached|hit|exceeded)\b"
    ),
    pattern!(
        &["claude"],
        r"(?i)\byou'?ve\s+hit\s+your\s+(?:usage\s+)?limit\b"
    ),
    // Codex: `You've hit your usage limit. ... try again in 3 days 2 hours`,
    // `Rate limit reached for ... Please try again in 6m0s.`
    pattern!(
        &["codex"],
        r"(?i)\b(?:hit\s+your\s+usage\s+limit|rate\s+limit\s+(?:reached|exceeded)|insufficient_quota|exceeded\s+your\s+current\s+quota)\b"
    ),
    // opencode surfaces the upstream provider's error.
    pattern!(
        &["opencode"],
        r"(?i)\b(?:rate\s+limit(?:ed)?\s*(?:reached|exceeded)?|quota\s+(?:exceeded|exhausted|reached)|insufficient_quota|too\s+many\s+requests)\b"
    ),
    // Any agent: an explicit "limit ... resets in".
    pattern!(
        &[],
        r"(?i)\blimit\b.{0,60}\b(?:resets?|try\s+again|retry)\s+in\b"
    ),
];

static RESETS_IN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:resets?|try\s+again|retry(?:ing)?)\s+in\s+([^.\n]*)")
        .expect("static regex")
});
static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(days?|hours?|hrs?|minutes?|mins?|seconds?|secs?|[dhms])")
        .expect("static regex")
});
static RESETS_AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bresets?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*([ap]m)\b")
        .expect("static regex")
});

/// `1h1m6s`, `59m`, `3 days 2 hours 5 minutes`, `1.5s` as a duration; `None`
/// when no unit pair is found.
pub fn parse_duration(text: &str) -> Option<Duration> {
    let mut total = 0f64;
    let mut any = false;
    for c in UNIT.captures_iter(text) {
        let n: f64 = c[1].parse().ok()?;
        let unit = c[2].to_ascii_lowercase();
        let secs = match unit.chars().next()? {
            'd' => 86_400.0,
            'h' => 3_600.0,
            'm' => 60.0,
            's' => 1.0,
            _ => continue,
        };
        total += n * secs;
        any = true;
    }
    any.then(|| Duration::from_secs_f64(total))
}

/// The wait a line names: a relative `resets in ...`, else a clock time such
/// as `resets 3pm` read as the next such hour in UTC (Claude Code prints the
/// zone in brackets; the clock reading is best-effort and capped by
/// [`MAX_PAUSE`] and floored at a minute).
fn reset_wait(line: &str, now: OffsetDateTime) -> Option<Duration> {
    if let Some(c) = RESETS_IN.captures(line) {
        if let Some(d) = parse_duration(&c[1]) {
            return Some(d);
        }
    }
    let c = RESETS_AT.captures(line)?;
    let mut hour: i64 = c[1].parse().ok()?;
    let minute: i64 = c.get(2).map_or(Ok(0), |m| m.as_str().parse()).ok()?;
    if !(1..=12).contains(&hour) || minute > 59 {
        return None;
    }
    hour %= 12;
    if c[3].eq_ignore_ascii_case("pm") {
        hour += 12;
    }
    let target = hour * 3600 + minute * 60;
    let current =
        i64::from(now.hour()) * 3600 + i64::from(now.minute()) * 60 + i64::from(now.second());
    let wait = (target - current).rem_euclid(86_400).max(60);
    Some(Duration::from_secs(wait as u64))
}

fn tail(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(10)
        .collect()
}

/// A quota or usage-limit message near the bottom of `agent`'s screen. When
/// the reset time sits on a neighbouring line (a wrapped message) it is taken
/// from the whole tail.
pub fn detect(agent: &str, lines: &[String], now: OffsetDateTime) -> Option<QuotaHit> {
    let tail = tail(lines);
    let line = tail.iter().find(|l| {
        PATTERNS
            .iter()
            .any(|p| (p.agents.is_empty() || p.agents.contains(&agent)) && p.re.is_match(l))
    })?;
    let joined = tail.iter().rev().copied().collect::<Vec<_>>().join(" ");
    let resets_in = reset_wait(line, now).or_else(|| reset_wait(&joined, now));
    let pool = match crate::economics::agy_quota_tier(&joined) {
        Some(tier) if agent == "agy" => format!("{agent}:{tier}"),
        _ => agent.to_string(),
    };
    Some(QuotaHit {
        message: line.chars().take(200).collect(),
        pool,
        resets_in,
    })
}

/// A policy-hook refusal on screen: the harness line naming
/// `vogt-policy-hook` and `refusing:`. Returns the line, normalised so two
/// sightings of the same refusal compare equal.
pub fn policy_refusal(lines: &[String]) -> Option<String> {
    tail(lines)
        .into_iter()
        .find(|l| l.contains("vogt-policy-hook") && l.contains("refusing"))
        .map(|l| l.chars().take(300).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    fn now() -> OffsetDateTime {
        // 10:00:00 UTC
        OffsetDateTime::from_unix_timestamp(1_800_000_000 - 1_800_000_000 % 86_400 + 10 * 3600)
            .unwrap()
    }

    #[test]
    fn agy_fixture_is_a_quota_with_its_reset() {
        let screen = lines(&[
            "> do the thing",
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h1m6s.",
            "",
        ]);
        let hit = detect("agy", &screen, now()).expect("quota");
        assert_eq!(hit.pool, "agy");
        assert_eq!(hit.resets_in, Some(Duration::from_secs(3600 + 60 + 6)));
        assert!(hit.message.contains("Individual quota reached"));
    }

    #[test]
    fn agy_short_reset_and_tier_pool() {
        let screen = lines(&["Antigravity Starter Quota: quota reached. Resets in 59m."]);
        let hit = detect("agy", &screen, now()).unwrap();
        assert_eq!(hit.resets_in, Some(Duration::from_secs(59 * 60)));
        assert_eq!(hit.pool, "agy:Antigravity Starter Quota");
    }

    #[test]
    fn claude_usage_limit_with_clock_reset() {
        let screen =
            lines(&["Claude usage limit reached. Your limit will reset at 3pm (Europe/London)."]);
        let hit = detect("claude", &screen, now()).expect("claude limit");
        assert_eq!(hit.pool, "claude");
        // 10:00 UTC -> 15:00 UTC
        assert_eq!(hit.resets_in, Some(Duration::from_secs(5 * 3600)));
        let weekly = lines(&["5-hour limit reached ∙ resets in 2 hours 30 minutes"]);
        let hit = detect("claude", &weekly, now()).unwrap();
        assert_eq!(hit.resets_in, Some(Duration::from_secs(2 * 3600 + 30 * 60)));
    }

    #[test]
    fn codex_rate_and_usage_limits() {
        let usage = lines(&[
            "■ You've hit your usage limit. Upgrade to Pro or try again in 3 days 2 hours 5 minutes.",
        ]);
        let hit = detect("codex", &usage, now()).expect("codex usage");
        assert_eq!(
            hit.resets_in,
            Some(Duration::from_secs(3 * 86_400 + 2 * 3600 + 5 * 60))
        );
        let rate = lines(&["Rate limit reached for gpt-5. Please try again in 6m0s."]);
        let hit = detect("codex", &rate, now()).unwrap();
        assert_eq!(hit.resets_in, Some(Duration::from_secs(360)));
    }

    #[test]
    fn opencode_rate_limit_without_a_reset_falls_back() {
        let screen = lines(&["Error: Rate limit exceeded. Too many requests."]);
        let hit = detect("opencode", &screen, now()).expect("opencode");
        assert_eq!(hit.resets_in, None);
        assert_eq!(hit.pause_for(), FALLBACK_PAUSE);
    }

    #[test]
    fn another_agents_wording_and_old_scrollback_do_not_match() {
        let claude_line = lines(&["Claude usage limit reached."]);
        assert!(detect("codex", &claude_line, now()).is_none());
        let mut old = lines(&["Individual quota reached. Resets in 5m."]);
        old.extend((0..12).map(|i| format!("working on step {i}")));
        assert!(detect("agy", &old, now()).is_none());
        assert!(detect("claude", &lines(&["all good", "done"]), now()).is_none());
    }

    #[test]
    fn reset_is_found_on_a_wrapped_neighbour_line_and_capped() {
        let screen = lines(&["Individual quota reached.", "Resets in 900d."]);
        let hit = detect("agy", &screen, now()).unwrap();
        assert_eq!(hit.pause_for(), MAX_PAUSE);
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("1h1m6s"), Some(Duration::from_secs(3666)));
        assert_eq!(parse_duration("1.5s"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_duration("soon"), None);
    }

    #[test]
    fn a_policy_hook_refusal_is_recognised_and_counted_by_text() {
        let line = "PreToolUse:Bash hook error: [/usr/local/bin/vogt-policy-hook]: refusing: a worker may not use brace expansion (WI-5019 worker allowlist)";
        let screen = lines(&["ok", line]);
        assert_eq!(policy_refusal(&screen).as_deref(), Some(line));
        assert!(policy_refusal(&lines(&["refusing to continue"])).is_none());
    }
}
