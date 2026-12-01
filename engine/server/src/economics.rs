//! The economics of one session's transcript, read from the JSONL the agent
//! already wrote. A line-for-line port of `vogt.core.session_economics`: the
//! engine and the core must give the same numbers for the same lines.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use time::OffsetDateTime;
use vogt_engine_contract::{SessionEconomics, TurnTiming};

/// Four characters of transcript per token when the agent records no usage.
const CHARS_PER_TOKEN: i64 = 4;

/// Tool names whose input names a file. A repeated value is a repeated read.
const READ_TOOLS: [&str; 3] = ["Read", "read_file", "cat"];
const PATH_KEYS: [&str; 3] = ["file_path", "path", "filePath"];

/// Compactions in a row, each with fewer than [`PROGRESS_TOOL_CALLS`] tool
/// calls since the one before, that mark a compaction loop (WI-2832, WI-2043).
/// A loop compacts, makes one call, and compacts again; real work makes many
/// calls between compactions.
pub(crate) const COMPACTION_LOOP_STREAK: i64 = 6;

/// Tool calls between two compactions that count as the session getting on
/// with its work, which ends a streak.
const PROGRESS_TOOL_CALLS: i64 = 3;

/// Accumulates the economics of one transcript, one JSONL line at a time.
pub struct Meter {
    /// `claude` records usage; anything else is estimated from transcript size.
    measured: bool,
    turn_ids: HashMap<String, ()>,
    unkeyed_turns: i64,
    compactions: i64,
    /// Compactions in a row with little work between them.
    compaction_streak: i64,
    tool_calls_since_compaction: i64,
    context: i64,
    peak: i64,
    /// Output tokens per turn. Claude repeats one turn's usage on each of its
    /// content-block entries, so the last reading per message id is the turn's.
    output_by_turn: HashMap<String, i64>,
    unkeyed_output: i64,
    /// Input, cache-read and cache-creation tokens per turn, kept the same way
    /// as `output_by_turn` (WI-5056).
    input_by_turn: HashMap<String, (i64, i64, i64)>,
    unkeyed_input: (i64, i64, i64),
    /// The latest model a Claude turn named.
    model: Option<String>,
    live_chars: i64,
    tools: HashMap<String, i64>,
    reads: HashMap<String, i64>,
    tool_names: HashMap<String, String>,
    stamps: Vec<String>,
    /// Codex's own `token_count` readings. Once one is seen the session is
    /// measured and these replace the estimate.
    codex: Option<CodexUsage>,
    /// A Codex `compacted` line not yet followed by a `token_count`: an
    /// `item_completed` ContextCompaction in that gap is the same compaction.
    codex_compaction_open: bool,
    /// The largest Codex request since the last compaction, and the one for
    /// the cycle before it: the size the context had reached when it was
    /// compacted (WI-2832).
    codex_cycle_peak: i64,
    codex_last_cycle_peak: i64,
    /// Compactions in a row that had real work before them.
    clean_compactions: i64,
    /// agy's per-step `tokens` from its `transcript.jsonl` (WI-4970).
    agy: Option<AgyUsage>,
}

/// What Codex's `token_count` events said, latest and largest.
#[derive(Default)]
struct CodexUsage {
    context: i64,
    peak: i64,
    window: i64,
    output: i64,
    /// Cumulative fresh input and cached input, when the rollout says (WI-5056).
    input: i64,
    cache_read: i64,
}

impl Meter {
    pub fn new(agent: &str) -> Self {
        Self {
            measured: agent == "claude",
            turn_ids: HashMap::new(),
            unkeyed_turns: 0,
            compactions: 0,
            compaction_streak: 0,
            tool_calls_since_compaction: 0,
            context: 0,
            peak: 0,
            output_by_turn: HashMap::new(),
            unkeyed_output: 0,
            input_by_turn: HashMap::new(),
            unkeyed_input: (0, 0, 0),
            model: None,
            live_chars: 0,
            tools: HashMap::new(),
            reads: HashMap::new(),
            tool_names: HashMap::new(),
            stamps: Vec::new(),
            codex: None,
            codex_compaction_open: false,
            codex_cycle_peak: 0,
            codex_last_cycle_peak: 0,
            clean_compactions: 0,
            agy: None,
        }
    }

    /// Fold one JSONL line in. A line that is not JSON, or not an object, is
    /// skipped, as is a blank line.
    pub fn feed_line(&mut self, line: &str) {
        let text = line.trim();
        if text.is_empty() {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(entry) = entry.as_object() else {
            return;
        };
        let kind = entry.get("type").and_then(Value::as_str);

        let codex_compaction = match codex_compaction(entry) {
            Some(CodexCompaction::Rollout) => {
                self.codex_compaction_open = true;
                true
            }
            Some(CodexCompaction::Item) => {
                !std::mem::replace(&mut self.codex_compaction_open, false)
            }
            None => false,
        };
        if let Some(reading) = codex_token_count(entry) {
            self.codex_compaction_open = false;
            let codex = self.codex.get_or_insert_with(CodexUsage::default);
            codex.context = reading.context;
            codex.peak = codex.peak.max(reading.context);
            self.codex_cycle_peak = self.codex_cycle_peak.max(reading.context);
            if reading.window > 0 {
                codex.window = reading.window;
            }
            match reading.total_output {
                Some(total) => codex.output = total,
                None => codex.output += reading.last_output,
            }
            if let Some((input, cached)) = reading.total_input {
                // OpenAI counts cached tokens inside `input_tokens`; Claude
                // does not, so the fresh share is what is kept as input.
                codex.input = (input - cached).max(0);
                codex.cache_read = cached;
            }
        }

        if let Some(step) = agy_step_tokens(entry) {
            let agy = self.agy.get_or_insert_with(AgyUsage::default);
            agy.fold(&step);
            self.unkeyed_turns += 1;
            if let Some(stamp) = stamp_of(entry) {
                self.stamps.push(stamp);
            }
        }

        if codex_compaction || is_compaction(entry) {
            if codex_compaction && self.codex_cycle_peak > 0 {
                self.codex_last_cycle_peak = self.codex_cycle_peak;
                self.codex_cycle_peak = 0;
            }
            self.compactions += 1;
            if self.tool_calls_since_compaction < PROGRESS_TOOL_CALLS {
                self.compaction_streak += 1;
                self.clean_compactions = 0;
            } else {
                self.compaction_streak = 1;
                self.clean_compactions += 1;
            }
            self.tool_calls_since_compaction = 0;
            // The compacted history is no longer in the window.
            self.live_chars = 0;
        }
        // Characters, as Python's len(str) counts them, not UTF-8 bytes.
        self.live_chars += text.chars().count() as i64;

        if kind == Some("assistant") {
            let message = entry.get("message").and_then(Value::as_object);
            let message_id = message
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            match message_id {
                Some(id) => {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.turn_ids.entry(id.to_string())
                    {
                        if let Some(stamp) = stamp_of(entry) {
                            self.stamps.push(stamp);
                        }
                        slot.insert(());
                    }
                }
                None => {
                    self.unkeyed_turns += 1;
                    if let Some(stamp) = stamp_of(entry) {
                        self.stamps.push(stamp);
                    }
                }
            }
            remember_tools(entry, &mut self.tool_names);
            if let Some(model) = message
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
            {
                self.model = Some(model.to_string());
            }
            if let Some((turn_context, output)) = usage(entry) {
                let split = usage_split(entry).unwrap_or_default();
                match message_id {
                    Some(id) => {
                        self.output_by_turn.insert(id.to_string(), output);
                        self.input_by_turn.insert(id.to_string(), split);
                    }
                    None => {
                        self.unkeyed_output += output;
                        self.unkeyed_input.0 += split.0;
                        self.unkeyed_input.1 += split.1;
                        self.unkeyed_input.2 += split.2;
                    }
                }
                self.context = turn_context;
                self.peak = self.peak.max(turn_context);
            } else if !self.measured {
                self.context = self.live_chars / CHARS_PER_TOKEN;
                self.peak = self.peak.max(self.context);
            }
        } else if !self.measured && matches!(kind, Some("user" | "tool_result" | "turn_context")) {
            self.context = self.live_chars / CHARS_PER_TOKEN;
            self.peak = self.peak.max(self.context);
        }

        if is_tool_call(entry) {
            self.tool_calls_since_compaction += 1;
        }

        count_tools(entry, &mut self.tools, &mut self.reads, &self.tool_names);
    }

    /// The length of the current compaction loop once it is long enough to
    /// act on, else `None`.
    /// `threshold` is `ENGINE_COMPACTION_LOOP_THRESHOLD`; zero turns the guard
    /// off (WI-2834).
    pub(crate) fn compaction_loop(&self, threshold: i64) -> Option<i64> {
        (threshold > 0 && self.compaction_streak >= threshold).then_some(self.compaction_streak)
    }

    /// True once `needed` compactions in a row each had real work before them,
    /// and starts the count again: the loop is over, so a recorded back-off
    /// can be dropped (WI-2832).
    pub(crate) fn take_clean_compactions(&mut self, needed: i64) -> bool {
        if self.clean_compactions < needed {
            return false;
        }
        self.clean_compactions = 0;
        true
    }

    /// The context size, in tokens, a Codex session had reached when it was
    /// last compacted: what a restart must set its auto-compact limit above.
    pub(crate) fn codex_compacted_at(&self) -> Option<u64> {
        u64::try_from(self.codex_last_cycle_peak)
            .ok()
            .filter(|n| *n > 0)
    }

    pub fn snapshot(&self) -> SessionEconomics {
        let mut context = self.context;
        let mut peak = self.peak;
        if !self.measured && context == 0 && self.live_chars > 0 {
            context = self.live_chars / CHARS_PER_TOKEN;
            peak = context;
        }
        let mut output = self.output_by_turn.values().sum::<i64>() + self.unkeyed_output;
        let mut window = 0;
        let mut input = self.unkeyed_input;
        for split in self.input_by_turn.values() {
            input.0 += split.0;
            input.1 += split.1;
            input.2 += split.2;
        }
        if let Some(codex) = &self.codex {
            context = codex.context;
            peak = codex.peak;
            output = codex.output;
            window = codex.window;
            input = (codex.input, codex.cache_read, 0);
        }
        if let Some(agy) = &self.agy {
            context = agy.context;
            peak = agy.peak;
            output = agy.tokens.output + agy.tokens.thinking;
            input = (agy.tokens.input, agy.tokens.cache_read, 0);
        }
        let tool_result_bytes: BTreeMap<String, i64> = self
            .tools
            .iter()
            .map(|(name, bytes)| (name.clone(), *bytes))
            .collect();
        SessionEconomics {
            turns: self.turn_ids.len() as i64 + self.unkeyed_turns,
            context_tokens: context,
            peak_context_tokens: peak,
            compactions: self.compactions,
            tool_result_bytes,
            reads_repeated: self.reads.values().filter(|n| **n > 1).count() as i64,
            wall_clock: timing(&self.stamps),
            output_tokens: output,
            usage_measured: (self.measured && peak > 0)
                || self.codex.is_some()
                || self.agy.is_some(),
            context_window_tokens: window,
            input_tokens: input.0,
            cache_read_tokens: input.1,
            cache_creation_tokens: input.2,
            model: self.model.clone(),
        }
    }
}

/// Token counts agy reports, from a stream-json `usage` object or a
/// transcript step's `tokens`. Subscription accounts have no dollar cost, so
/// tokens (and the quota tier) are what is recorded (WI-4970).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgyTokens {
    pub input: i64,
    pub output: i64,
    pub thinking: i64,
    pub cache_read: i64,
}

impl AgyTokens {
    /// Read a usage object. Accepts `input`/`input_tokens`, `output`/
    /// `output_tokens`, `thinking`/`thinking_tokens`, `cache_read`/
    /// `cache_read_tokens`/`cache_read_input_tokens`. `None` when it names none.
    pub fn from_value(value: &Value) -> Option<Self> {
        let map = value.as_object()?;
        let pick = |keys: &[&str]| -> Option<i64> {
            keys.iter()
                .find_map(|k| map.get(*k))
                .and_then(Value::as_i64)
        };
        let input = pick(&["input", "input_tokens"]);
        let output = pick(&["output", "output_tokens"]);
        let thinking = pick(&["thinking", "thinking_tokens"]);
        let cache_read = pick(&["cache_read", "cache_read_tokens", "cache_read_input_tokens"]);
        if input.is_none() && output.is_none() && thinking.is_none() && cache_read.is_none() {
            return None;
        }
        Some(Self {
            input: input.unwrap_or(0),
            output: output.unwrap_or(0),
            thinking: thinking.unwrap_or(0),
            cache_read: cache_read.unwrap_or(0),
        })
    }

    fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.output += other.output;
        self.thinking += other.thinking;
        self.cache_read += other.cache_read;
    }
}

/// Running agy usage: cumulative tokens, and the context the latest step saw.
#[derive(Debug, Default)]
struct AgyUsage {
    tokens: AgyTokens,
    context: i64,
    peak: i64,
}

impl AgyUsage {
    fn fold(&mut self, step: &AgyTokens) {
        self.tokens.add(step);
        self.context = step.input + step.cache_read;
        self.peak = self.peak.max(self.context);
    }
}

/// A transcript.jsonl step with per-step `tokens` (a PLANNER_RESPONSE).
fn agy_step_tokens(entry: &serde_json::Map<String, Value>) -> Option<AgyTokens> {
    if entry.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
        return None;
    }
    AgyTokens::from_value(entry.get("tokens")?)
}

/// Sum the `usage` of an agy stream-json run: every `step_update` and
/// `result` event that carries one. A `result` usage is the run's total and
/// replaces the sum of the steps before it.
pub fn agy_stream_usage<'a>(lines: impl IntoIterator<Item = &'a str>) -> AgyTokens {
    let mut steps = AgyTokens::default();
    let mut total = None;
    for line in lines {
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let Some(usage) = event.get("usage").and_then(AgyTokens::from_value) else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("step_update") => steps.add(&usage),
            Some("result") => total = Some(usage),
            _ => {}
        }
    }
    total.unwrap_or(steps)
}

/// The quota tier agy names, e.g. "Antigravity Starter Quota", from a line of
/// its output or an event's `quota_tier`/`tier` field.
pub fn agy_quota_tier(text: &str) -> Option<String> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text.trim()) {
        for key in ["quota_tier", "tier"] {
            if let Some(tier) = map
                .get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                return Some(tier.to_string());
            }
        }
    }
    let at = text.find("Antigravity ")?;
    let rest = &text[at..];
    let end = rest.find("Quota").map(|i| i + "Quota".len())?;
    Some(rest[..end].to_string())
}

/// How an agy run failed, for the hibernate and autopilot hooks (WI-4966).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgyError {
    /// Quota or rate limit hit: not a crash. Block or hibernate the session.
    Quota {
        message: String,
        tier: Option<String>,
    },
    /// Any other `AGY_ERROR:` or a non-zero exit.
    Failed { message: String, code: Option<i32> },
}

impl AgyError {
    /// True when the session should be blocked or hibernated, not restarted.
    pub fn is_quota(&self) -> bool {
        matches!(self, Self::Quota { .. })
    }
}

/// Classify agy output and exit code. `None` when the run was clean (exit 0,
/// or unknown, and no `AGY_ERROR:` line).
pub fn classify_agy_error(output: &str, exit_code: Option<i32>) -> Option<AgyError> {
    let message = output.lines().find_map(|line| {
        let at = line.find("AGY_ERROR:")?;
        Some(line[at + "AGY_ERROR:".len()..].trim().to_string())
    });
    let failed = exit_code.is_some_and(|c| c != 0);
    if message.is_none() && !failed {
        return None;
    }
    let message = message.unwrap_or_else(|| {
        output
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string()
    });
    let lower = format!("{message}\n{output}").to_lowercase();
    let quota = [
        "quota",
        "rate limit",
        "rate-limit",
        "rate_limit",
        "resource_exhausted",
        "resource exhausted",
        "too many requests",
        "429",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if quota {
        Some(AgyError::Quota {
            tier: agy_quota_tier(output),
            message,
        })
    } else {
        Some(AgyError::Failed {
            message,
            code: exit_code,
        })
    }
}

fn stamp_of(entry: &serde_json::Map<String, Value>) -> Option<String> {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|stamp| !stamp.is_empty())
        .map(str::to_string)
}

/// Claude sets `isCompactSummary`; another agent may write a system line
/// whose subtype is `compact_boundary`.
fn is_compaction(entry: &serde_json::Map<String, Value>) -> bool {
    if entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if entry.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
        return true;
    }
    entry
        .get("message")
        .and_then(Value::as_object)
        .and_then(|message| message.get("isCompactSummary"))
        .and_then(Value::as_bool)
        == Some(true)
}

enum CodexCompaction {
    /// The rollout's own `compacted` item.
    Rollout,
    /// An `item_completed` event whose item is a ContextCompaction.
    Item,
}

fn codex_compaction(entry: &serde_json::Map<String, Value>) -> Option<CodexCompaction> {
    let kind = entry.get("type").and_then(Value::as_str);
    if kind == Some("compacted") {
        return Some(CodexCompaction::Rollout);
    }
    let payload = entry.get("payload").and_then(Value::as_object)?;
    if kind == Some("event_msg")
        && payload.get("type").and_then(Value::as_str) == Some("item_completed")
        && payload
            .get("item")
            .and_then(Value::as_object)
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str)
            == Some("ContextCompaction")
    {
        return Some(CodexCompaction::Item);
    }
    None
}

struct CodexReading {
    context: i64,
    window: i64,
    total_output: Option<i64>,
    last_output: i64,
    /// `(input_tokens, cached_input_tokens)` from `total_token_usage`.
    total_input: Option<(i64, i64)>,
}

/// A Codex `event_msg` `token_count` with usage info. `last_token_usage` is
/// the latest request, so its `total_tokens` is what the window holds;
/// `total_token_usage` is cumulative and only its output count is used.
fn codex_token_count(entry: &serde_json::Map<String, Value>) -> Option<CodexReading> {
    if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload").and_then(Value::as_object)?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let info = payload.get("info").and_then(Value::as_object)?;
    let last = info.get("last_token_usage").and_then(Value::as_object)?;
    Some(CodexReading {
        context: json_int(last.get("total_tokens")),
        window: json_int(info.get("model_context_window")),
        total_output: info
            .get("total_token_usage")
            .and_then(Value::as_object)
            .map(|total| json_int(total.get("output_tokens"))),
        last_output: json_int(last.get("output_tokens")),
        total_input: info
            .get("total_token_usage")
            .and_then(Value::as_object)
            .map(|total| {
                (
                    json_int(total.get("input_tokens")),
                    json_int(total.get("cached_input_tokens")),
                )
            }),
    })
}

/// Whether the entry is the agent calling a tool: a Codex `*_call` response
/// item (not its output), or a Claude `tool_use` block.
fn is_tool_call(entry: &serde_json::Map<String, Value>) -> bool {
    if let Some(kind) = entry
        .get("payload")
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("type"))
        .and_then(Value::as_str)
    {
        return entry.get("type").and_then(Value::as_str) == Some("response_item")
            && kind.ends_with("_call");
    }
    entry
        .get("message")
        .and_then(Value::as_object)
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        })
}

/// `(context_tokens, output_tokens)` from an assistant entry.
///
/// Context is the input the model was given this turn: fresh input plus
/// whatever was read from or written to the cache. The caller keeps only the
/// latest, so history is not counted once per turn.
fn usage(entry: &serde_json::Map<String, Value>) -> Option<(i64, i64)> {
    let usage = entry
        .get("message")
        .and_then(Value::as_object)?
        .get("usage")
        .and_then(Value::as_object)?;
    let context = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .map(|key| json_int(usage.get(*key)))
    .sum();
    Some((context, json_int(usage.get("output_tokens"))))
}

/// `(fresh input, cache read, cache creation)` from an assistant entry's usage.
fn usage_split(entry: &serde_json::Map<String, Value>) -> Option<(i64, i64, i64)> {
    let usage = entry
        .get("message")
        .and_then(Value::as_object)?
        .get("usage")
        .and_then(Value::as_object)?;
    Some((
        json_int(usage.get("input_tokens")),
        json_int(usage.get("cache_read_input_tokens")),
        json_int(usage.get("cache_creation_input_tokens")),
    ))
}

/// `int(value or 0)`: JSON null, a missing value and a non-number all read as 0.
fn json_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        _ => 0,
    }
}

/// Map a `tool_use` block's id to its tool name. A later `tool_result` carries
/// only `tool_use_id`, so the name has to come from the call that produced it.
fn remember_tools(
    entry: &serde_json::Map<String, Value>,
    tool_names: &mut HashMap<String, String>,
) {
    for block in blocks(entry) {
        let Some(block) = block.as_object() else {
            continue;
        };
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let (Some(tool_id), Some(name)) = (
            block
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            block
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        tool_names.insert(tool_id.to_string(), name.to_string());
    }
}

/// Add one entry's tool results to the byte map and the read counts.
///
/// Claude nests results in `message.content`; Codex nests them in `payload`.
/// A result names its tool on the block or, in the real Claude
/// shape, only by `tool_use_id` pointing at an earlier `tool_use`. A result
/// that names nothing is ignored rather than lumped under a made-up name.
fn count_tools(
    entry: &serde_json::Map<String, Value>,
    tools: &mut HashMap<String, i64>,
    reads: &mut HashMap<String, i64>,
    tool_names: &HashMap<String, String>,
) {
    for block in blocks(entry) {
        let Some(block) = block.as_object() else {
            continue;
        };
        let named = block
            .get("name")
            .or_else(|| block.get("tool_name"))
            .or_else(|| block.get("tool"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let name = named.or_else(|| {
            block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|tool_id| tool_names.get(tool_id))
                .cloned()
        });
        let Some(name) = name else { continue };
        let size = block_bytes(block);
        let kind = block.get("type").and_then(Value::as_str);
        if matches!(kind, Some("tool_result" | "tool-result")) || block.contains_key("content") {
            *tools.entry(name.clone()).or_insert(0) += size;
        }
        if READ_TOOLS.contains(&name.as_str()) {
            if let Some(path) = read_path(block.get("input")) {
                *reads.entry(path).or_insert(0) += 1;
            }
        }
    }
}

fn blocks(entry: &serde_json::Map<String, Value>) -> Vec<&Value> {
    let mut found = Vec::new();
    for container_key in ["message", "payload"] {
        if let Some(content) = entry
            .get(container_key)
            .and_then(Value::as_object)
            .and_then(|container| container.get("content"))
            .and_then(Value::as_array)
        {
            found.extend(content);
        }
    }
    if let Some(content) = entry.get("content").and_then(Value::as_array) {
        found.extend(content);
    }
    found
}

fn block_bytes(block: &serde_json::Map<String, Value>) -> i64 {
    // Python's len(str) counts characters, so these do too.
    match block.get("content") {
        Some(Value::String(content)) => content.chars().count() as i64,
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part {
                Value::String(text) => text.chars().count(),
                Value::Object(object) => object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|text| text.chars().count())
                    .unwrap_or(0),
                _ => 0,
            })
            .sum::<usize>() as i64,
        _ => py_json_len(&Value::Object(block.clone())) as i64,
    }
}

/// The length of `json.dumps(value)` with Python's defaults: `", "` and
/// `": "` separators and `ensure_ascii`, so every non-ASCII character is a
/// `\uXXXX` escape (two of them outside the BMP). serde_json writes compact,
/// unescaped JSON, so its length is not the same number.
fn py_json_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(text) => py_str_len(text),
        Value::Array(items) => {
            2 + items.iter().map(py_json_len).sum::<usize>() + 2 * items.len().saturating_sub(1)
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(key, item)| py_str_len(key) + 2 + py_json_len(item))
                .sum::<usize>()
                + 2 * map.len().saturating_sub(1)
        }
    }
}

fn py_str_len(text: &str) -> usize {
    2 + text
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 || c == '\u{7f}' => 6,
            c if c.is_ascii() => 1,
            c if (c as u32) > 0xFFFF => 12,
            _ => 6,
        })
        .sum::<usize>()
}

fn read_path(tool_input: Option<&Value>) -> Option<String> {
    match tool_input {
        Some(Value::String(path)) if !path.is_empty() => Some(path.clone()),
        Some(Value::Object(input)) => PATH_KEYS.iter().find_map(|key| {
            input
                .get(*key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        }),
        _ => None,
    }
}

/// Gaps between consecutive assistant timestamps, in milliseconds.
///
/// Stamps that do not parse are dropped. Out-of-order stamps give a zero gap
/// rather than a negative one: a transcript rewritten by a compaction can
/// repeat an earlier time, and a negative turn length is not a length.
fn timing(stamps: &[String]) -> TurnTiming {
    let times: Vec<OffsetDateTime> = stamps
        .iter()
        .filter_map(|stamp| {
            OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).ok()
        })
        .collect();
    if times.len() < 2 {
        return TurnTiming::default();
    }
    let gaps: Vec<i64> = times
        .windows(2)
        .map(|pair| {
            i64::try_from((pair[1] - pair[0]).whole_milliseconds())
                .unwrap_or(0)
                .max(0)
        })
        .collect();
    let count = gaps.len() as i64;
    TurnTiming {
        count,
        max_ms: gaps.iter().copied().max().unwrap_or(0),
        mean_ms: round_half_even(gaps.iter().sum::<i64>(), count),
    }
}

/// `round(total / count)` as Python rounds it: halves go to the even
/// neighbour. Both arguments are non-negative and `count` is positive.
fn round_half_even(total: i64, count: i64) -> i64 {
    let (quotient, remainder) = (total / count, total % count);
    match (2 * remainder).cmp(&count) {
        std::cmp::Ordering::Greater => quotient + 1,
        std::cmp::Ordering::Equal if quotient % 2 == 1 => quotient + 1,
        _ => quotient,
    }
}

// --- live tailer (phase A2) ---------------------------------------------------

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vogt_engine_contract::AgentConversation;

use crate::app::AppState;

/// One session's place in its transcript: the file being tailed, how far it
/// has been read, the line a previous read left unfinished, and the meter
/// those lines feed.
pub(crate) struct Tail {
    agent: String,
    /// The transcript resolved for this conversation. Kept so a tick does not
    /// scan the agent's directory again; cleared when a read fails, so the
    /// next tick looks once more.
    path: Option<PathBuf>,
    offset: u64,
    /// The bytes of a line a read ended in the middle of. Bytes, not text: a
    /// character split across two reads must be decoded whole.
    partial: Vec<u8>,
    meter: Meter,
    /// When the snapshot was last written to the archive row. The tailer
    /// persists at most once a minute per session.
    persisted: Option<Instant>,
    /// The snapshot JSON last written. An unchanged snapshot is not written
    /// again, and does not restart the timer.
    persisted_json: Option<String>,
    /// A compaction loop has been reported for this transcript, so it is not
    /// reported again every tick.
    loop_reported: bool,
    /// Codex turn boundaries read since the tailer last took them (WI-1576).
    events: Vec<crate::codex_rollout::RolloutEvent>,
    /// A read of the current path has succeeded, so later events are live
    /// rather than the history a first read replays.
    caught_up: bool,
    /// The events held were read by a path's first read.
    replay: bool,
}

impl Tail {
    pub(crate) fn start(agent: &str) -> Self {
        Self {
            agent: agent.to_string(),
            path: None,
            offset: 0,
            partial: Vec::new(),
            meter: Meter::new(agent),
            persisted: None,
            persisted_json: None,
            loop_reported: false,
            events: Vec::new(),
            caught_up: false,
            replay: false,
        }
    }
}

/// Bytes one tick will read of one transcript. A transcript that races ahead
/// of this is caught up over later ticks rather than read in one go.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// How often a session's snapshot is written back to its archive row.
const PERSIST_EVERY: Duration = Duration::from_secs(60);

/// How often the tailer loop wakes to look at a Codex rollout. A wake costs
/// one `stat` per session; the rollout is read only when it has grown, so an
/// idle session is read on the economics tick alone, and a turn's
/// `task_complete` becomes `ready` within about this long (WI-4511: it
/// lagged ~11 s behind the tick).
const ROLLOUT_TICK: Duration = Duration::from_millis(500);

/// How often the tailer loop wakes: the economics tick, or [`ROLLOUT_TICK`]
/// when that is shorter.
fn wake_every(tick: Duration) -> Duration {
    tick.min(ROLLOUT_TICK)
}

/// What the tailer last knew of one session's transcript.
struct Watch {
    /// When the transcript was last read on the economics tick.
    slow_at: Instant,
    /// The transcript path the last read resolved. `None` when it was not
    /// found or was lost: a search of the agent's directory then waits for
    /// the economics tick instead of repeating every wake.
    path: Option<PathBuf>,
    /// How far the last read got.
    offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Due {
    No,
    /// A Codex rollout grew since the last read.
    Grown,
    /// The economics tick is up.
    Tick,
}

/// Whether a session's transcript is read on this wake. Every agent is read
/// on the economics tick. A Codex rollout with a known path is also read
/// when `file_len` says it differs from where the last read stopped.
fn read_due(
    agent: &str,
    watch: Option<&Watch>,
    now: Instant,
    tick: Duration,
    file_len: impl FnOnce(&Path) -> Option<u64>,
) -> Due {
    let Some(watch) = watch else {
        return Due::Tick;
    };
    if now.duration_since(watch.slow_at) >= tick {
        return Due::Tick;
    }
    if agent != "codex" {
        return Due::No;
    }
    match &watch.path {
        Some(path) if file_len(path).is_some_and(|len| len != watch.offset) => Due::Grown,
        _ => Due::No,
    }
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::symlink_metadata(path).ok().map(|m| m.len())
}

/// How long one session's read may take before the tick moves on. An open
/// that blocks despite the non-blocking flag costs the tick this much and no
/// more, and only that session.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Read `path` from `offset`, at most [`MAX_READ_BYTES`]. `None` when the
/// file shrank past the offset or can no longer be read: the caller resets
/// and re-reads from the start.
///
/// The open refuses to follow a symlink (`O_NOFOLLOW`) and never blocks on a
/// file an agent swapped for a FIFO (`O_NONBLOCK`). Both checks are repeated
/// on the descriptor actually opened, so a swap between the check and the
/// open is caught too.
fn read_tail(path: &Path, offset: u64) -> Option<(u64, Vec<u8>)> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() < offset {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0; (meta.len() - offset).min(MAX_READ_BYTES) as usize];
    if buf.is_empty() {
        return Some((offset, buf));
    }
    let read = file.read(&mut buf).ok()?;
    buf.truncate(read);
    Some((offset + read as u64, buf))
}

/// Where a reported conversation keeps its transcript, under `home`.
pub(crate) fn transcript_path(
    home: &Path,
    claude_dirs: &[PathBuf],
    conversation: &AgentConversation,
) -> Option<PathBuf> {
    // The id is the only part of the path the agent chose. Anything that is
    // not a conversation id could walk out of the transcript root.
    if !crate::agent_cli::is_conversation_id(&conversation.id) {
        return None;
    }
    // A Claude conversation lives under whichever account's config directory
    // it ran in, so each root is tried until one holds it.
    let roots = match conversation.agent.as_str() {
        "claude" => crate::transcripts::claude_roots(home, claude_dirs),
        "codex" => vec![home.join(".codex/sessions")],
        _ => return None,
    };
    let (root, found) = roots.into_iter().find_map(|root| {
        let root = root.canonicalize().ok()?;
        let found = if conversation.agent == "codex" {
            crate::transcripts::codex_transcript(&root, &conversation.id)?
        } else {
            crate::transcripts::claude_transcript(&root, &conversation.id)?
        };
        Some((root, found))
    })?;
    // `is_file` follows links. A symlink planted in the transcript tree must
    // not be opened, so the entry itself has to be a regular file, and its
    // canonical path has to stay inside the canonical root.
    if !found.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let canonical = found.canonicalize().ok()?;
    if !canonical.starts_with(&root) {
        return None;
    }
    Some(canonical)
}

/// Advance one tail by whatever the transcript grew, or start it over when
/// the file moved or shrank. Returns the snapshot once the meter has seen a
/// turn, whether it is due to be written to the archive row, and the `now`
/// the caller passed so it can stamp the write it actually makes.
pub(crate) fn advance(
    tail: &mut Tail,
    path: &Path,
    now: Instant,
) -> Option<(SessionEconomics, bool, Instant)> {
    if tail.path.as_deref() != Some(path) {
        let agent = tail.agent.clone();
        let persisted_json = tail.persisted_json.clone();
        let persisted = tail.persisted;
        *tail = Tail::start(&agent);
        tail.path = Some(path.to_path_buf());
        tail.persisted_json = persisted_json;
        tail.persisted = persisted;
    }
    let (offset, bytes) = match read_tail(path, tail.offset) {
        Some(read) => read,
        None => {
            // The file moved, shrank, or was replaced. Forget it so the next
            // tick resolves the conversation again instead of re-reading a
            // path that no longer leads to the transcript.
            tail.path = None;
            tail.offset = 0;
            tail.partial.clear();
            tail.meter = Meter::new(&tail.agent);
            tail.caught_up = false;
            return None;
        }
    };
    tail.replay = !tail.caught_up;
    tail.caught_up = true;
    tail.offset = offset;
    feed_bytes(tail, &bytes);

    let snapshot = tail.meter.snapshot();
    // A Codex rollout has no `assistant` lines, so it never counts a turn;
    // its `token_count` lines are what it is metered by (WI-1575).
    if snapshot.turns == 0 && !snapshot.usage_measured {
        return None;
    }
    let due = match tail.persisted {
        Some(at) => now.duration_since(at) >= PERSIST_EVERY,
        None => true,
    };
    Some((snapshot, due, now))
}

/// Fold transcript bytes into the meter, line by line. A line that runs past
/// [`MAX_READ_BYTES`] without a newline is dropped rather than carried, so a
/// transcript with no newline cannot grow the tail without bound. Bytes are
/// decoded only once a line is complete, so a character split between two
/// reads survives.
fn feed_bytes(tail: &mut Tail, bytes: &[u8]) {
    let mut rest = bytes;
    while let Some(at) = rest.iter().position(|b| *b == b'\n') {
        if tail.partial.len() + at > MAX_READ_BYTES as usize {
            tail.partial.clear();
        } else {
            tail.partial.extend_from_slice(&rest[..at]);
            let line = String::from_utf8_lossy(&tail.partial);
            let line = line.trim_end_matches('\r');
            tail.meter.feed_line(line);
            if tail.agent == "codex" {
                tail.events.extend(crate::codex_rollout::parse_line(line));
            }
            tail.partial.clear();
        }
        rest = &rest[at + 1..];
    }
    if tail.partial.len() + rest.len() > MAX_READ_BYTES as usize {
        tail.partial.clear();
    } else {
        tail.partial.extend_from_slice(rest);
    }
}

/// Tail every live session's reported transcript and keep its economics
/// snapshot current. `tick` is `ENGINE_ECONOMICS_TICK_SECS`; the caller does
/// not spawn this when that is zero.
pub fn spawn_economics_tailer(state: Arc<AppState>, home: PathBuf, tick: Duration) {
    let claude_dirs = state.config.agent_onboarding.claude_dirs();
    Arc::clone(&state.boot_tasks).spawn("economics", async move {
        let mut interval = tokio::time::interval(wake_every(tick));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut watches: std::collections::HashMap<_, Watch> = Default::default();
        loop {
            interval.tick().await;
            let live = state.sessions.live_sessions();
            watches.retain(|id, _| live.iter().any(|s| s.id == *id));
            for session in live {
                let Some(conversation) = session.conversation() else {
                    continue;
                };
                let agent = conversation.agent.clone();
                let started = Instant::now();
                let due = read_due(&agent, watches.get(&session.id), started, tick, file_len);
                if due == Due::No {
                    continue;
                }
                let slow_at = match (due, watches.get(&session.id)) {
                    (Due::Grown, Some(watch)) => watch.slow_at,
                    _ => started,
                };
                // Until a read says otherwise the path is unknown, so a
                // timed-out or failed read waits for the economics tick.
                watches.insert(
                    session.id,
                    Watch {
                        slow_at,
                        path: None,
                        offset: 0,
                    },
                );
                let mut tail = session
                    .take_economics_tail()
                    .unwrap_or_else(|| Tail::start(&agent));
                let home = home.clone();
                let claude_dirs = claude_dirs.clone();
                // One bad transcript must not stall the rest of the tick, so
                // the blocking work is bounded and a timeout skips the session
                // until the next tick.
                let worked = tokio::time::timeout(
                    READ_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let now = Instant::now();
                        let path = match tail.path.clone() {
                            Some(path) => path,
                            None => match transcript_path(&home, &claude_dirs, &conversation) {
                                Some(path) => path,
                                None => return (tail, None),
                            },
                        };
                        let outcome = advance(&mut tail, &path, now);
                        (tail, outcome)
                    }),
                )
                .await;
                let Ok(Ok((mut tail, outcome))) = worked else {
                    continue;
                };
                // A Codex rollout's turn boundaries become ready and done
                // (WI-1576). Applied even with no events once the rollout is
                // read, so the screen path stands down for it.
                if tail.agent == "codex" && tail.caught_up {
                    let events = std::mem::take(&mut tail.events);
                    crate::codex_rollout::apply(
                        &session,
                        &state.sessions,
                        &state.bus,
                        &events,
                        tail.replay,
                    );
                }
                let (snapshot, mut persist, now) = match &outcome {
                    Some((snapshot, due, now)) => (Some(snapshot.clone()), *due, Some(*now)),
                    None => (None, false, None),
                };
                let json = snapshot
                    .as_ref()
                    .and_then(|s| serde_json::to_string(s).ok());
                // A snapshot identical to the one last written is not written
                // again, and its timer is not restarted.
                if let (Some(json), Some(previous)) = (&json, &tail.persisted_json) {
                    if json == previous {
                        persist = false;
                    }
                }
                if persist {
                    tail.persisted = now;
                    tail.persisted_json = json.clone();
                }
                if !tail.loop_reported {
                    let threshold = i64::from(state.config.compaction_loop_threshold);
                    if let Some(streak) = tail.meter.compaction_loop(threshold) {
                        tail.loop_reported = true;
                        report_compaction_loop(&session, &state.bus, streak);
                        // The next launch of this session backs its limit off
                        // past the size it thrashed at.
                        if let Some(size) = tail.meter.codex_compacted_at() {
                            if let Err(e) = crate::compact_backoff::record_floor(
                                &state.config.state_dir,
                                session.id,
                                size,
                            ) {
                                tracing::warn!(session = %session.id, error = %e, "failed to record the compaction floor");
                            }
                        }
                    }
                }
                // Clean compactions after a loop: drop the back-off, and let a
                // later loop be reported and backed off again.
                if tail
                    .meter
                    .take_clean_compactions(crate::compact_backoff::CLEAN_COMPACTIONS_TO_RESET)
                {
                    crate::compact_backoff::clear_floor(&state.config.state_dir, session.id);
                    tail.loop_reported = false;
                }
                if let Some(watch) = watches.get_mut(&session.id) {
                    watch.path = tail.path.clone();
                    watch.offset = tail.offset;
                }
                session.store_economics_tail(tail, snapshot.clone());
                if session.role() == vogt_engine_contract::SessionRole::Oversight {
                    if let Some(ref snap) = snapshot {
                        state.oversight_telemetry.record_oversight_turns(
                            &session,
                            snap.turns,
                            Instant::now(),
                        );
                    }
                }
                // The hibernation record is what a later removal counts, so it
                // has to carry the snapshot the session ends with.
                if let Some(json) = json.clone() {
                    state.sessions.set_record_economics(session.id, json);
                }
                if persist {
                    if let Some(json) = json {
                        persist_snapshot(&state, session.id, json);
                    }
                }
            }
            state
                .oversight_telemetry
                .refresh_gauges(&state.sessions, Instant::now());
        }
    });
}

/// Mark a session blocked when it is compacting over and over without doing
/// work, so the operator is told instead of the session burning tokens. An
/// existing report from the agent is left alone.
fn report_compaction_loop(
    session: &crate::pty::Session,
    bus: &crate::events::EventBus,
    streak: i64,
) {
    if session.blocked().is_some() {
        return;
    }
    let report = vogt_engine_contract::BlockedReport {
        reason: format!(
            "Compaction loop: {streak} auto-compactions in a row with almost no work between \
             them. The context after compaction is still over the agent's auto-compact limit."
        ),
        items: vec![
            "Restart the session: Vogt raises its auto-compact limit past the size it thrashed at. Fewer MCP servers (the worker set) shrinks the fixed context itself."
                .to_string(),
        ],
        since: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        ..Default::default()
    };
    if let Err(e) = session.set_blocked(Some(report), bus) {
        tracing::warn!(session = %session.id, error = %e, "failed to report a compaction loop");
    }
}

/// Queue the snapshot for the history writer's next flush (WI-2703). It never
/// waits on the database: a turn's economics change, a locked history DB must
/// not hold up the session.
fn persist_snapshot(state: &AppState, id: uuid::Uuid, json: String) {
    let Some(history) = &state.history else {
        return;
    };
    history.queue_economics(id, json);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_transcript_steps_are_measured_tokens() {
        let mut meter = Meter::new("agy");
        meter.feed_line(r#"{"type":"USER_INPUT","content":"hi"}"#);
        meter.feed_line(r#"{"type":"PLANNER_RESPONSE","tokens":{"input":100,"output":10,"thinking":5,"cache_read":50}}"#);
        meter.feed_line(r#"{"type":"PLANNER_RESPONSE","tokens":{"input":200,"output":20,"thinking":0,"cache_read":100}}"#);
        let snap = meter.snapshot();
        assert!(snap.usage_measured);
        assert_eq!(snap.turns, 2);
        assert_eq!(snap.context_tokens, 300);
        assert_eq!(snap.peak_context_tokens, 300);
        assert_eq!(snap.output_tokens, 35);
    }

    #[test]
    fn agy_stream_result_usage_replaces_the_steps() {
        let steps = [
            r#"{"type":"step_update","usage":{"input_tokens":1,"output_tokens":2}}"#,
            r#"{"type":"step_update","usage":{"input_tokens":3,"output_tokens":4}}"#,
        ];
        assert_eq!(
            agy_stream_usage(steps),
            AgyTokens {
                input: 4,
                output: 6,
                thinking: 0,
                cache_read: 0
            }
        );
        let with_result = [
            steps[0],
            r#"{"type":"result","usage":{"input":9,"output":8,"thinking":7,"cache_read":6}}"#,
        ];
        assert_eq!(
            agy_stream_usage(with_result),
            AgyTokens {
                input: 9,
                output: 8,
                thinking: 7,
                cache_read: 6
            }
        );
    }

    #[test]
    fn agy_quota_errors_are_classified_apart_from_crashes() {
        let out = "x\nAGY_ERROR: RESOURCE_EXHAUSTED: Antigravity Starter Quota exceeded\n";
        let err = classify_agy_error(out, Some(1)).unwrap();
        assert!(err.is_quota());
        assert_eq!(
            err,
            AgyError::Quota {
                message: "RESOURCE_EXHAUSTED: Antigravity Starter Quota exceeded".into(),
                tier: Some("Antigravity Starter Quota".into()),
            }
        );
        let crash = classify_agy_error("boom", Some(2)).unwrap();
        assert!(!crash.is_quota());
        assert_eq!(
            crash,
            AgyError::Failed {
                message: "boom".into(),
                code: Some(2)
            }
        );
        assert!(classify_agy_error("fine", Some(0)).is_none());
        assert!(classify_agy_error("fine", None).is_none());
    }

    #[test]
    fn a_codex_rollout_is_read_between_ticks_only_when_it_grew() {
        let tick = Duration::from_secs(15);
        let now = Instant::now();
        let watch = |path: Option<&str>| Watch {
            slow_at: now,
            path: path.map(PathBuf::from),
            offset: 100,
        };
        let soon = now + Duration::from_secs(1);
        assert!(wake_every(tick) <= Duration::from_secs(1));
        assert_eq!(
            wake_every(Duration::from_millis(100)),
            Duration::from_millis(100)
        );
        // Idle: the file is where the last read left it, so no read.
        let w = watch(Some("/r"));
        assert_eq!(
            read_due("codex", Some(&w), soon, tick, |_| Some(100)),
            Due::No
        );
        // A turn appended lines: read now, not at the tick.
        assert_eq!(
            read_due("codex", Some(&w), soon, tick, |_| Some(180)),
            Due::Grown
        );
        // A lost or unfound rollout is searched for on the tick only.
        let lost = watch(None);
        assert_eq!(
            read_due("codex", Some(&lost), soon, tick, |_| Some(180)),
            Due::No
        );
        assert_eq!(
            read_due("codex", Some(&lost), now + tick, tick, |_| None),
            Due::Tick
        );
        // Other agents never read between ticks.
        assert_eq!(
            read_due("claude", Some(&w), soon, tick, |_| Some(180)),
            Due::No
        );
        assert_eq!(
            read_due("claude", Some(&w), now + tick, tick, |_| Some(100)),
            Due::Tick
        );
        assert_eq!(read_due("codex", None, now, tick, |_| None), Due::Tick);
    }

    fn feed(agent: &str, transcript: &str) -> SessionEconomics {
        let mut meter = Meter::new(agent);
        for line in transcript.lines() {
            meter.feed_line(line);
        }
        meter.snapshot()
    }

    fn expected_claude() -> SessionEconomics {
        SessionEconomics {
            turns: 2,
            context_tokens: 80,
            peak_context_tokens: 175,
            compactions: 1,
            tool_result_bytes: BTreeMap::from([("Bash".to_string(), 40), ("Read".to_string(), 16)]),
            reads_repeated: 1,
            wall_clock: TurnTiming {
                count: 1,
                max_ms: 30_000,
                mean_ms: 30_000,
            },
            output_tokens: 16,
            usage_measured: true,
            input_tokens: 255,
            ..SessionEconomics::default()
        }
    }

    fn expected_estimated() -> SessionEconomics {
        SessionEconomics {
            turns: 2,
            context_tokens: 67,
            peak_context_tokens: 117,
            compactions: 1,
            tool_result_bytes: BTreeMap::from([("Read".to_string(), 16), ("shell".to_string(), 6)]),
            reads_repeated: 1,
            wall_clock: TurnTiming {
                count: 1,
                max_ms: 60_000,
                mean_ms: 60_000,
            },
            output_tokens: 0,
            usage_measured: false,
            ..SessionEconomics::default()
        }
    }

    fn expected_codex() -> SessionEconomics {
        SessionEconomics {
            turns: 3,
            context_tokens: 625,
            peak_context_tokens: 940,
            compactions: 1,
            tool_result_bytes: BTreeMap::from([
                ("cat".to_string(), 10),
                ("grep".to_string(), 9),
                ("shell".to_string(), 11),
            ]),
            reads_repeated: 1,
            wall_clock: TurnTiming {
                count: 2,
                max_ms: 45_000,
                mean_ms: 22_500,
            },
            output_tokens: 65,
            usage_measured: true,
            context_window_tokens: 272_000,
            input_tokens: 1500,
            ..SessionEconomics::default()
        }
    }

    #[test]
    fn claude_fixture_matches_python() {
        let transcript = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/economics/claude.jsonl"
        ));
        assert_eq!(feed("claude", transcript), expected_claude());
    }

    #[test]
    fn estimated_fixture_matches_python() {
        let transcript = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/economics/estimated.jsonl"
        ));
        assert_eq!(feed("opencode", transcript), expected_estimated());
    }

    #[test]
    fn codex_fixture_matches_python() {
        let transcript = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/economics/codex.jsonl"
        ));
        assert_eq!(feed("codex", transcript), expected_codex());
    }

    #[test]
    fn feeding_in_two_halves_equals_feeding_at_once() {
        let transcript = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/economics/claude.jsonl"
        ));
        let lines: Vec<&str> = transcript.lines().collect();
        let mid = lines.len() / 2;
        let mut meter = Meter::new("claude");
        for line in &lines[..mid] {
            meter.feed_line(line);
        }
        for line in &lines[mid..] {
            meter.feed_line(line);
        }
        assert_eq!(meter.snapshot(), feed("claude", transcript));
    }
    /// Non-ASCII text, a tool result with no content and a half-millisecond
    /// mean, asserted with the numbers Python's `meter` gives for the same
    /// file (tests/test_session_economics.py).
    #[test]
    fn unicode_fixture_matches_python() {
        let reading = feed(
            "opencode",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/economics/unicode.jsonl"
            )),
        );
        assert_eq!(reading.turns, 3);
        assert_eq!(reading.context_tokens, 127);
        assert_eq!(reading.tool_result_bytes.get("Grep"), Some(&90));
        assert_eq!(reading.tool_result_bytes.get("Read"), Some(&10));
        assert_eq!(reading.wall_clock.count, 2);
        assert_eq!(reading.wall_clock.max_ms, 3);
        assert_eq!(reading.wall_clock.mean_ms, 2);
    }

    /// A character cut at a chunk boundary must decode whole. Feeding every
    /// fixture in chunks of these sizes has to give the same reading as
    /// feeding it in one go, including the non-ASCII fixture.
    #[test]
    fn chunked_feed_matches_a_whole_feed() {
        let fixtures = [
            ("claude", "claude.jsonl"),
            ("claude", "claude_gap.jsonl"),
            ("codex", "codex.jsonl"),
            ("opencode", "estimated.jsonl"),
            ("opencode", "unicode.jsonl"),
        ];
        for (agent, name) in fixtures {
            let bytes = std::fs::read(format!(
                "{}/tests/fixtures/economics/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let whole = feed(agent, std::str::from_utf8(&bytes).unwrap());
            for size in [1usize, 2, 3, 7, 64] {
                let mut tail = Tail::start(agent);
                for chunk in bytes.chunks(size) {
                    feed_bytes(&mut tail, chunk);
                }
                assert_eq!(tail.meter.snapshot(), whole, "{name} in chunks of {size}");
            }
        }
    }

    /// A transcript with no newline must not grow the carried line without
    /// bound: past the read cap it is dropped, and the next real line is read.
    #[test]
    fn a_line_past_the_cap_is_dropped() {
        let mut tail = Tail::start("claude");
        // Exactly the cap is still carried; one byte past it is dropped, and
        // the newline that would have ended it starts nothing.
        feed_bytes(&mut tail, &vec![b'x'; MAX_READ_BYTES as usize + 1]);
        assert!(tail.partial.is_empty());
        // The dropped run would have been a turn had it been kept. The line
        // after the newline that ends it is one, and it is counted.
        feed_bytes(&mut tail, b"\n");
        feed_bytes(
            &mut tail,
            b"{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"content\":[]}}\n",
        );
        assert_eq!(tail.meter.snapshot().turns, 1);
        assert!(tail.partial.is_empty());
    }

    #[test]
    fn halves_round_to_even_like_python() {
        assert_eq!(round_half_even(5, 2), 2);
        assert_eq!(round_half_even(7, 2), 4);
        assert_eq!(round_half_even(10, 4), 2);
        assert_eq!(round_half_even(11, 4), 3);
    }
    /// A 1.001 s gap and a DEL in a tool input (tests/test_session_economics.py
    /// asserts the same numbers).
    #[test]
    fn gap_fixture_matches_python() {
        let reading = feed(
            "claude",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/economics/claude_gap.jsonl"
            )),
        );
        assert_eq!(reading.wall_clock.max_ms, 1001);
        assert_eq!(reading.wall_clock.mean_ms, 1001);
        assert_eq!(reading.tool_result_bytes.get("Grep"), Some(&71));
    }

    /// Feed `lines` to a fresh meter for `agent`, one line at a time.
    fn feed_all(agent: &str, lines: &[&str]) -> SessionEconomics {
        let mut meter = Meter::new(agent);
        for line in lines {
            meter.feed_line(line);
        }
        meter.snapshot()
    }

    /// WI-2832: the size a Codex context had reached when it was compacted is
    /// what a restart raises its auto-compact limit above.
    #[test]
    fn codex_compacted_at_is_the_largest_request_of_the_last_cycle() {
        let count = |total: i64| {
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"total_tokens":{total},"output_tokens":1}},"model_context_window":272000}}}}}}"#
            )
        };
        let compacted = r#"{"type":"compacted","payload":{"message":""}}"#;
        let mut meter = Meter::new("codex");
        assert_eq!(meter.codex_compacted_at(), None);
        for line in [count(40_000), count(132_000), compacted.into()] {
            meter.feed_line(&line);
        }
        // The compaction call itself is small and does not lower the floor.
        meter.feed_line(&count(23_000));
        assert_eq!(meter.codex_compacted_at(), Some(132_000));
        meter.feed_line(&count(133_000));
        meter.feed_line(compacted);
        assert_eq!(meter.codex_compacted_at(), Some(133_000));
    }

    /// WI-2832 review note 3: compactions with work between them end a
    /// back-off; a thrashing compaction restarts the count.
    #[test]
    fn clean_compactions_in_a_row_are_counted_and_taken() {
        let compacted = r#"{"type":"compacted","payload":{"message":""}}"#;
        let call = r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}","call_id":"c"}}"#;
        let mut meter = Meter::new("codex");
        let clean = |meter: &mut Meter| {
            for _ in 0..PROGRESS_TOOL_CALLS {
                meter.feed_line(call);
            }
            meter.feed_line(compacted);
        };
        clean(&mut meter);
        clean(&mut meter);
        assert!(!meter.take_clean_compactions(3));
        // A compaction with no work before it breaks the run.
        meter.feed_line(compacted);
        clean(&mut meter);
        clean(&mut meter);
        assert!(!meter.take_clean_compactions(3));
        clean(&mut meter);
        assert!(meter.take_clean_compactions(3));
        // Taken: the count starts again.
        assert!(!meter.take_clean_compactions(3));
    }

    /// WI-2832: Codex writes a `compacted` line; one compaction, one call,
    /// compaction again is a loop; real work between compactions is not.
    #[test]
    fn codex_compaction_loop_is_detected_and_work_ends_the_streak() {
        let compacted = r#"{"type":"compacted","payload":{"message":""}}"#;
        let call = r#"{"type":"response_item","payload":{"type":"function_call","name":"shell"}}"#;
        let output = r#"{"type":"response_item","payload":{"type":"function_call_output"}}"#;

        let mut thrash = Meter::new("codex");
        for _ in 0..COMPACTION_LOOP_STREAK {
            thrash.feed_line(compacted);
            thrash.feed_line(call);
            thrash.feed_line(output);
        }
        assert_eq!(thrash.snapshot().compactions, COMPACTION_LOOP_STREAK);
        assert_eq!(
            thrash.compaction_loop(COMPACTION_LOOP_STREAK),
            Some(COMPACTION_LOOP_STREAK)
        );

        let mut working = Meter::new("codex");
        for _ in 0..COMPACTION_LOOP_STREAK * 2 {
            working.feed_line(compacted);
            for _ in 0..PROGRESS_TOOL_CALLS {
                working.feed_line(call);
            }
        }
        assert_eq!(working.compaction_loop(COMPACTION_LOOP_STREAK), None);
    }

    /// WI-2834: the threshold is configurable, and zero turns the guard off.
    #[test]
    fn compaction_loop_threshold_is_configurable_and_zero_disables_it() {
        let compacted = r#"{"type":"compacted","payload":{"message":""}}"#;
        let call = r#"{"type":"response_item","payload":{"type":"function_call","name":"shell"}}"#;
        let output = r#"{"type":"response_item","payload":{"type":"function_call_output"}}"#;

        let mut meter = Meter::new("codex");
        for _ in 0..3 {
            meter.feed_line(compacted);
            meter.feed_line(call);
            meter.feed_line(output);
        }
        assert_eq!(meter.compaction_loop(3), Some(3));
        assert_eq!(meter.compaction_loop(4), None);
        assert_eq!(meter.compaction_loop(0), None);
    }

    /// Python: test_claude_usage_is_the_latest_turn_and_peak_is_the_largest
    #[test]
    fn claude_usage_is_the_latest_turn_and_peak_is_the_largest() {
        let bash_result = format!(
            r#"{{"type":"assistant","timestamp":"2026-10-11T01:00:00Z","message":{{"model":"claude","usage":{{"input_tokens":100,"cache_read_input_tokens":50,"cache_creation_input_tokens":25,"output_tokens":10}},"content":[{{"type":"tool_result","name":"Bash","content":"{}"}}]}}}}"#,
            "x".repeat(40)
        );
        let reading = feed_all(
            "claude",
            &[
                r#"{"type":"user","message":{"role":"user","content":"go"}}"#,
                &bash_result,
                r#"{"type":"assistant","timestamp":"2026-10-11T01:00:30Z","message":{"usage":{"input_tokens":80,"output_tokens":5},"content":[]}}"#,
            ],
        );
        assert_eq!(reading.turns, 2);
        // The latest turn, not the sum: 100+50+25 would double-count history.
        assert_eq!(reading.context_tokens, 80);
        assert_eq!(reading.peak_context_tokens, 175);
        assert_eq!(reading.output_tokens, 15);
        assert!(reading.usage_measured);
        assert_eq!(reading.compactions, 0);
        assert_eq!(reading.tool_result_bytes.get("Bash"), Some(&40));
        assert_eq!(reading.wall_clock.count, 1);
        assert_eq!(reading.wall_clock.max_ms, 30_000);
        assert_eq!(reading.wall_clock.mean_ms, 30_000);
    }

    /// Python: test_claude_compaction_marker_counts_wherever_it_sits
    #[test]
    fn claude_compaction_marker_counts_wherever_it_sits() {
        let reading = feed_all(
            "claude",
            &[
                r#"{"type":"system","isCompactSummary":true}"#,
                r#"{"type":"assistant","message":{"isCompactSummary":true,"usage":{"input_tokens":1}}}"#,
            ],
        );
        assert_eq!(reading.compactions, 2);
        assert_eq!(reading.turns, 1);
    }

    /// Python: test_an_agent_without_usage_estimates_and_counts_its_compaction_marker
    #[test]
    fn an_agent_without_usage_estimates_and_counts_its_compaction_marker() {
        let boundary = r#"{"type":"system","subtype":"compact_boundary"}"#;
        let body = format!(
            r#"{{"type":"assistant","message":{{"content":"{}"}}}}"#,
            "y".repeat(CHARS_PER_TOKEN as usize * 10)
        );
        let reading = feed_all("opencode", &[boundary, &body]);
        let total = (boundary.len() + body.len()) as i64;
        assert!(!reading.usage_measured);
        assert_eq!(reading.compactions, 1);
        assert_eq!(reading.turns, 1);
        assert_eq!(reading.context_tokens, total / CHARS_PER_TOKEN);
        assert_eq!(reading.peak_context_tokens, reading.context_tokens);
    }

    /// Python: test_a_repeated_read_counts_once_per_path
    #[test]
    fn a_repeated_read_counts_once_per_path() {
        let read = |path: &str| {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","name":"Read","input":{{"file_path":"{path}"}},"content":"contents"}}]}}}}"#
            )
        };
        let (a, b) = (read("/a.py"), read("/b.py"));
        let reading = feed_all("opencode", &[&a, &a, &b, &a]);
        assert_eq!(reading.reads_repeated, 1);
        assert_eq!(reading.tool_result_bytes.get("Read"), Some(&(8 * 4)));
    }

    /// Python: test_codex_results_under_payload_are_counted
    #[test]
    fn codex_results_under_payload_are_counted() {
        let line = r#"{"type":"tool_result","payload":{"content":[{"type":"tool_result","tool":"shell","content":"zzzzzzzz"}]}}"#;
        let reading = feed_all("codex", &[line]);
        assert_eq!(reading.turns, 0);
        assert_eq!(reading.tool_result_bytes.get("shell"), Some(&8));
        assert_eq!(reading.tool_result_bytes.len(), 1);
        assert_eq!(reading.context_tokens, line.len() as i64 / CHARS_PER_TOKEN);
    }

    /// Python: test_garbage_lines_are_skipped_and_an_empty_transcript_is_zero
    #[test]
    fn garbage_lines_are_skipped_and_an_empty_transcript_is_zero() {
        let reading = feed_all("claude", &["not json", "", "[]"]);
        assert_eq!(reading.turns, 0);
        assert_eq!(reading.context_tokens, 0);
        assert!(!reading.usage_measured);
        assert_eq!(reading.wall_clock.count, 0);
    }

    /// Python: test_one_timestamped_turn_has_no_wall_clock
    #[test]
    fn one_timestamped_turn_has_no_wall_clock() {
        let reading = feed_all(
            "opencode",
            &[r#"{"type":"assistant","timestamp":"2026-10-11T01:00:00Z","message":{}}"#],
        );
        assert_eq!(reading.wall_clock.count, 0);
    }

    /// Python: test_claude_counts_a_turn_once_across_its_content_blocks
    #[test]
    fn claude_counts_a_turn_once_across_its_content_blocks() {
        let block = |index: usize, tokens: i64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-10-11T01:00:{index:02}Z","message":{{"id":"msg_1","usage":{{"input_tokens":{tokens},"output_tokens":1}},"content":[{{"type":"text","text":"part"}}]}}}}"#
            )
        };
        let other = r#"{"type":"assistant","timestamp":"2026-10-11T01:01:00Z","message":{"id":"msg_2","usage":{"input_tokens":9,"output_tokens":1}}}"#;
        let reading = feed_all("claude", &[&block(1, 40), &block(2, 40), other]);
        assert_eq!(reading.turns, 2);
        // One output reading per turn, not one per content-block entry.
        assert_eq!(reading.output_tokens, 2);
        assert_eq!(reading.wall_clock.count, 1);
    }

    /// Python: test_compaction_by_system_subtype_resets_the_estimate
    #[test]
    fn compaction_by_system_subtype_resets_the_estimate() {
        let archived = format!(
            r#"{{"type":"assistant","message":{{"content":"{}"}}}}"#,
            "y".repeat(CHARS_PER_TOKEN as usize * 100)
        );
        let live = format!(
            r#"{{"type":"assistant","message":{{"content":"{}"}}}}"#,
            "z".repeat(CHARS_PER_TOKEN as usize * 10)
        );
        let boundary = r#"{"type":"system","subtype":"compact_boundary"}"#;
        let reading = feed_all("opencode", &[&archived, boundary, &live]);
        assert_eq!(reading.compactions, 1);
        assert_eq!(reading.turns, 2);
        let live_only = (boundary.len() + live.len()) as i64 / CHARS_PER_TOKEN;
        assert_eq!(reading.context_tokens, live_only);
        assert!(reading.peak_context_tokens > reading.context_tokens);
    }

    /// Python: test_claude_tool_results_are_named_from_the_tool_use_id
    #[test]
    fn claude_tool_results_are_named_from_the_tool_use_id() {
        let reading = feed_all(
            "claude",
            &[
                r#"{"type":"assistant","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":1},"content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/a.py"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"contents"}]}}"#,
            ],
        );
        assert_eq!(reading.tool_result_bytes.get("Read"), Some(&8));
        assert_eq!(reading.tool_result_bytes.len(), 1);
        assert_eq!(reading.reads_repeated, 0);
    }

    /// WI-5056: input, cache and model are summed per turn, once per message id.
    #[test]
    fn claude_input_cache_and_model_sum_once_per_turn() {
        let reading = feed_all(
            "claude",
            &[
                r#"{"type":"assistant","message":{"id":"m1","model":"claude-opus-4","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":1},"content":[]}}"#,
                r#"{"type":"assistant","message":{"id":"m1","model":"claude-opus-4","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":3},"content":[]}}"#,
                r#"{"type":"assistant","message":{"id":"m2","model":"claude-sonnet-5","usage":{"input_tokens":7,"cache_read_input_tokens":130,"cache_creation_input_tokens":0,"output_tokens":2},"content":[]}}"#,
            ],
        );
        assert_eq!(reading.input_tokens, 12);
        assert_eq!(reading.cache_read_tokens, 230);
        assert_eq!(reading.cache_creation_tokens, 20);
        assert_eq!(reading.model.as_deref(), Some("claude-sonnet-5"));
        assert!(reading.usage_measured);
    }

    /// WI-5056: a transcript with no usage leaves input unmeasured, so a reader
    /// can say `unknown` rather than zero.
    #[test]
    fn unmetered_agent_reports_no_measured_usage() {
        let reading = feed_all(
            "opencode",
            &[r#"{"type":"assistant","message":{"content":[]}}"#],
        );
        assert!(!reading.usage_measured);
        assert_eq!(reading.input_tokens, 0);
        assert!(reading.model.is_none());
    }

    /// Python: test_claude_output_tokens_count_once_per_turn_across_its_blocks
    #[test]
    fn claude_output_tokens_count_once_per_turn_across_its_blocks() {
        let blocks = [
            r#"{"type":"thinking","thinking":"hm"}"#,
            r#"{"type":"text","text":"hello"}"#,
            r#"{"type":"tool_use","id":"t1","name":"Read","input":{}}"#,
        ];
        let lines: Vec<String> = blocks
            .iter()
            .map(|block| {
                format!(
                    r#"{{"type":"assistant","message":{{"id":"msg_1","usage":{{"input_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":7}},"content":[{block}]}}}}"#
                )
            })
            .collect();
        let reading = feed_all(
            "claude",
            &lines.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert_eq!(reading.turns, 1);
        assert_eq!(reading.output_tokens, 7);
    }
}
