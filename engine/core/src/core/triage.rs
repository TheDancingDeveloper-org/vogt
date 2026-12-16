//! Forge triage records (WI-5662, design `docs/design/forge-triage.md`).
//!
//! These are storage rows: triage state and Vogt's own outputs. Thread content
//! written by third parties is never stored here.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Moment;

pub const TRIAGE_MODES: &[&str] = &["off", "draft", "auto_reply"];

/// The PWA bucket a state falls in (design §5, "Bucket mapping").
pub fn triage_bucket(state: &str) -> &'static str {
    match state {
        "drafted" | "needs_maintainer" => "needs_me",
        "handled" => "handled",
        _ => "waiting",
    }
}

/// The states one bucket holds.
pub fn triage_bucket_states(bucket: &str) -> Option<&'static [&'static str]> {
    match bucket {
        "needs_me" => Some(&["drafted", "needs_maintainer"]),
        "waiting" => Some(&["new", "triaging", "replied", "waiting", "escalated"]),
        "handled" => Some(&["handled"]),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriageSettingsRecord {
    pub project_id: String,
    pub mode: String,
    pub auto_act: bool,
    pub max_turns: i64,
    pub sandbox_repro: bool,
    pub triage_labels: Vec<String>,
    /// The poller's high-water mark (an ISO timestamp from the forge).
    pub watermark: Option<String>,
    pub revision: i64,
    pub updated_by: Option<String>,
    pub updated_at: Moment,
}

impl TriageSettingsRecord {
    /// What a project with no row holds: triage off.
    pub fn default_for(project_id: &str, now: Moment) -> Self {
        Self {
            project_id: project_id.to_string(),
            mode: "off".to_string(),
            auto_act: false,
            max_turns: 8,
            sandbox_repro: false,
            triage_labels: Vec::new(),
            watermark: None,
            revision: 0,
            updated_by: None,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriageThread {
    /// `TT-<seq>`; empty before insert.
    pub id: String,
    pub seq: i64,
    pub project_id: String,
    pub forge: String,
    pub repo: String,
    pub number: i64,
    pub kind: String,
    pub url: String,
    pub title: String,
    pub author: String,
    pub state: String,
    pub tier: Option<i64>,
    pub category: Option<String>,
    /// The model's own one-paragraph summary, never the reporter's text.
    pub summary: Option<String>,
    pub linked_work_ref: Option<String>,
    /// The trigger the current state answers (idempotence key half).
    pub trigger_id: String,
    /// How many comments the thread had when we last looked or replied.
    pub seen_comments: i64,
    pub last_external_at: Moment,
    pub last_reply_at: Option<Moment>,
    pub revision: i64,
    pub updated_at: Moment,
}

#[derive(Debug, Clone, Default)]
pub struct TriageThreadQuery {
    pub project_id: Option<String>,
    pub states: Option<Vec<String>>,
    pub query: Option<String>,
    pub linked_work_ref: Option<String>,
    pub updated_since: Option<Moment>,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriageRun {
    pub id: String,
    pub thread_id: String,
    pub trigger_comment_id: String,
    pub model: String,
    pub turns: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: Option<f64>,
    pub outcome: Option<String>,
    pub error: Option<String>,
    pub started_at: Moment,
    pub finished_at: Option<Moment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriageActionRecord {
    pub id: String,
    pub run_id: String,
    pub kind: String,
    pub payload: Value,
    pub status: String,
    pub applied_by: Option<String>,
    pub forge_ref: Option<String>,
    pub created_at: Moment,
}
