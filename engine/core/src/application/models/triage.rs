//! Models for forge triage (WI-5662, design `docs/design/forge-triage.md` §5):
//! the eleven `triage.*` operations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{date_time, open_object, optional_date_time, optional_string};

fn optional_integer(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "type": "integer" }, { "type": "null" }] })
}

fn optional_number(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "type": "number" }, { "type": "null" }] })
}

fn optional_bool(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "type": "boolean" }, { "type": "null" }] })
}

fn optional_strings(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "type": "array", "items": { "type": "string" } }, { "type": "null" }] })
}

fn optional_mode(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "enum": ["off", "draft", "auto_reply"], "type": "string" }, { "type": "null" }] })
}

fn optional_bucket(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "anyOf": [{ "enum": ["needs_me", "waiting", "handled"], "type": "string" }, { "type": "null" }] })
}

fn default_limit() -> i64 {
    50
}

fn default_summary() -> String {
    "summary".to_string()
}

/// A project's triage mode and limits.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageSettingsView {
    pub project_slug: String,
    /// `off`, `draft` or `auto_reply`.
    #[schemars(regex(pattern = r"^(off|draft|auto_reply)$"))]
    pub mode: String,
    pub auto_act: bool,
    #[schemars(range(min = 5, max = 10))]
    pub max_turns: i64,
    pub sandbox_repro: bool,
    pub triage_labels: Vec<String>,
    /// The settings' revision; pass it back as `expected_revision`. 0 means never set.
    pub revision: i64,
}

/// One forge write proposed or made.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageActionView {
    pub id: String,
    /// `comment`, `label`, `link_work` or `request_info`.
    pub kind: String,
    #[schemars(schema_with = "open_object")]
    pub payload: serde_json::Value,
    /// `proposed`, `applied` or `rejected`.
    pub status: String,
}

/// One run of the bounded loop.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageRunSummary {
    pub id: String,
    /// `replied`, `acted`, `drafted`, `deferred` or `error`; null while running.
    #[schemars(schema_with = "optional_string")]
    pub outcome: Option<String>,
    pub turns: i64,
    #[schemars(schema_with = "optional_number")]
    pub cost_usd: Option<f64>,
    #[schemars(schema_with = "optional_date_time")]
    pub finished_at: Option<String>,
    #[schemars(schema_with = "optional_string")]
    pub error: Option<String>,
}

/// A thread under triage, list shape.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageThreadRow {
    /// `TT-n`.
    pub id: String,
    pub project_slug: String,
    pub forge: String,
    pub repo: String,
    pub number: i64,
    /// `issue`, `pr` or `discussion`.
    pub kind: String,
    pub url: String,
    /// The thread title: third-party text, untrusted data.
    pub title: String,
    pub author: String,
    pub state: String,
    /// `needs_me`, `waiting` or `handled`, derived from `state`.
    pub bucket: String,
    #[schemars(schema_with = "optional_integer")]
    pub tier: Option<i64>,
    #[schemars(schema_with = "optional_string")]
    pub category: Option<String>,
    #[schemars(schema_with = "optional_string")]
    pub linked_work_ref: Option<String>,
    #[schemars(schema_with = "date_time")]
    pub last_external_at: String,
    pub revision: i64,
}

/// A thread with our summary, what Approve would apply, and its runs.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageThreadDetail {
    #[serde(flatten)]
    pub row: TriageThreadRow,
    /// The model's one-paragraph summary (ours, not the reporter's text).
    #[schemars(schema_with = "optional_string")]
    pub summary: Option<String>,
    pub pending_actions: Vec<TriageActionView>,
    /// Newest first, at most 10.
    pub runs: Vec<TriageRunSummary>,
}

/// List threads under triage.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageListParams {
    /// `needs_me`, `waiting` or `handled`; omitted lists all.
    #[serde(default)]
    #[schemars(schema_with = "optional_bucket")]
    pub bucket: Option<String>,
    /// Project slug.
    #[serde(default)]
    #[schemars(schema_with = "optional_string")]
    pub project: Option<String>,
    /// Matches title, repo or author.
    #[serde(default)]
    #[schemars(schema_with = "optional_string")]
    pub query: Option<String>,
    /// `summary` (default) or `full`.
    #[serde(default = "default_summary")]
    #[schemars(regex(pattern = r"^(summary|full)$"))]
    pub mode: String,
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub offset: i64,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: i64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageListResult {
    pub items: Vec<TriageThreadRow>,
    #[schemars(schema_with = "optional_integer")]
    pub next_offset: Option<i64>,
}

/// Name one thread.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageGetParams {
    /// `TT-n`.
    #[schemars(length(min = 1))]
    pub id: String,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageCountsParams {}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageCounts {
    pub needs_me: i64,
    pub waiting: i64,
    pub handled_7d: i64,
}

/// Apply a thread's proposed actions (post the drafted reply).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageApproveParams {
    #[schemars(length(min = 1))]
    pub id: String,
    /// Why this write is being made (audited).
    #[schemars(length(min = 1))]
    pub reason: String,
    pub expected_revision: i64,
    /// The maintainer's edit of the drafted reply; re-checked before posting.
    #[serde(default)]
    #[schemars(schema_with = "optional_string")]
    pub edited_body: Option<String>,
    /// A subset of the proposed action ids; omitted applies them all.
    #[serde(default)]
    #[schemars(schema_with = "optional_strings")]
    pub action_ids: Option<Vec<String>>,
}

/// A state change on one thread: reject, mark handled, or rerun.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageThreadWriteParams {
    #[schemars(length(min = 1))]
    pub id: String,
    /// Why this write is being made (audited).
    #[schemars(length(min = 1))]
    pub reason: String,
    pub expected_revision: i64,
}

/// Link a thread to an existing Vogt work item.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageLinkWorkParams {
    #[schemars(length(min = 1))]
    pub id: String,
    /// `WI-n`.
    #[schemars(length(min = 1))]
    pub work_ref: String,
    /// Why this write is being made (audited).
    #[schemars(length(min = 1))]
    pub reason: String,
    pub expected_revision: i64,
}

/// Read a project's triage settings.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageSettingsGetParams {
    /// Project slug.
    #[schemars(length(min = 1))]
    pub project: String,
}

/// Change a project's triage settings. Fields left out keep their value.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageSettingsSetParams {
    /// Project slug.
    #[schemars(length(min = 1))]
    pub project: String,
    /// Why this write is being made (audited).
    #[schemars(length(min = 1))]
    pub reason: String,
    /// The settings' current revision (0 when never set).
    pub expected_revision: i64,
    #[serde(default)]
    #[schemars(schema_with = "optional_mode")]
    pub mode: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "optional_bool")]
    pub auto_act: Option<bool>,
    #[serde(default)]
    #[schemars(schema_with = "optional_integer")]
    pub max_turns: Option<i64>,
    #[serde(default)]
    #[schemars(schema_with = "optional_bool")]
    pub sandbox_repro: Option<bool>,
    #[serde(default)]
    #[schemars(schema_with = "optional_strings")]
    pub triage_labels: Option<Vec<String>>,
}

/// An escalated worker's verdict on its thread (WI-5664). Lands in the
/// Community view, never Inbox: with a suggested reply the thread is
/// `drafted` for the maintainer to approve, otherwise `needs_maintainer`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageVerdictParams {
    /// `TT-n`; the thread must be `escalated`.
    #[schemars(length(min = 1))]
    pub id: String,
    /// Why this write is being made (audited).
    #[schemars(length(min = 1))]
    pub reason: String,
    pub expected_revision: i64,
    /// `approve`, `request_changes`, `comment`, `reproduced`, `not_reproduced` or `inconclusive`.
    #[schemars(regex(
        pattern = r"^(approve|request_changes|comment|reproduced|not_reproduced|inconclusive)$"
    ))]
    pub verdict: String,
    /// The worker's own summary of what it found.
    #[schemars(length(min = 1))]
    pub summary: String,
    /// The checks it ran (e.g. `cargo test -p x: 2 failed`).
    #[serde(default)]
    pub checks: Vec<String>,
    /// A reply for the maintainer to approve; output-checked first.
    #[serde(default)]
    #[schemars(schema_with = "optional_string")]
    pub suggested_reply: Option<String>,
}

/// The threads linked to one work item.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageForWorkParams {
    /// `WI-n`.
    #[schemars(length(min = 1))]
    pub r#ref: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageForWorkResult {
    pub r#ref: String,
    pub threads: Vec<TriageThreadRow>,
}
