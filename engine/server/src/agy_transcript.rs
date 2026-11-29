//! Google Antigravity CLI (`agy`) conversations: finding the id and reading
//! the last reply (WI-4966, spike WI-4933).
//!
//! agy mints its own conversation id, so it cannot be pinned the way Claude
//! Code's `--session-id` is. It is learned from either of two places the
//! spike recorded:
//!
//! - the stream-json `init` event's `conversation_id` (a driven `-p` run);
//! - `cache/last_conversations.json` under agy's state directory, which maps
//!   a working directory to its latest conversation (an interactive run).
//!
//! The transcript is `brain/<id>/.system_generated/logs/transcript.jsonl`:
//! one JSON step per line, `type` `USER_INPUT` or `PLANNER_RESPONSE`, with
//! the reply in `content`. The store held no credentials in the spike, and
//! the reader redacts what it returns regardless.
//!
//! Bounded on purpose: only the tail of one file is read.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use serde_json::Value;

/// How much of a transcript's tail is read looking for the last reply.
const TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// The longest reply returned.
const MAX_REPLY_CHARS: usize = 16_000;

/// The `conversation_id` of a stream-json `init` event line, when it is one.
pub fn conversation_id_from_event(line: &str) -> Option<String> {
    let Value::Object(event) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    if event.get("type").and_then(Value::as_str) != Some("init") {
        return None;
    }
    let id = event.get("conversation_id").and_then(Value::as_str)?;
    crate::agent_cli::is_conversation_id(id).then(|| id.to_string())
}

/// The conversation `cache/last_conversations.json` records for `cwd`. The
/// value is the id itself or an object carrying it as `id` or
/// `conversation_id`; the shape is read tolerantly because the spike saw one
/// sample.
pub fn last_conversation_for_cwd(cache: &Value, cwd: &str) -> Option<String> {
    let entry = cache.as_object()?.get(cwd)?;
    let id = match entry {
        Value::String(id) => id.as_str(),
        Value::Object(o) => o
            .get("id")
            .or_else(|| o.get("conversation_id"))
            .and_then(Value::as_str)?,
        _ => return None,
    };
    crate::agent_cli::is_conversation_id(id).then(|| id.to_string())
}

/// Read `cache/last_conversations.json` under `state_dir` and look `cwd` up.
pub fn read_last_conversation(state_dir: &Path, cwd: &Path) -> Option<String> {
    let bytes = std::fs::read(state_dir.join("cache").join("last_conversations.json")).ok()?;
    let cache: Value = serde_json::from_slice(&bytes).ok()?;
    last_conversation_for_cwd(&cache, &cwd.to_string_lossy())
}

/// Where conversation `id`'s transcript is, when it exists. The brain lives
/// under the CLI's state directory; the older `antigravity/brain` beside it
/// is tried second.
pub fn transcript_path(state_dir: &Path, id: &str) -> Option<PathBuf> {
    if !crate::agent_cli::is_conversation_id(id) {
        return None;
    }
    let tail = Path::new(id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let mut roots = vec![state_dir.join("brain")];
    if let Some(parent) = state_dir.parent() {
        roots.push(parent.join("antigravity").join("brain"));
    }
    roots
        .into_iter()
        .map(|root| root.join(&tail))
        .find(|path| path.is_file())
}

/// The text of a step's `content`: a string, or the `text` parts of an array.
fn content_text(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("text").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// The content of the last `PLANNER_RESPONSE` step with any, from transcript
/// lines in file order.
pub fn last_reply_in<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> Option<String> {
    lines.rev().find_map(|line| {
        let Value::Object(step) = serde_json::from_str::<Value>(line.trim()).ok()? else {
            return None;
        };
        if step.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            return None;
        }
        content_text(step.get("content")?)
    })
}

/// The last assistant reply in the transcript at `path`, redacted and
/// clipped. Only the file's tail is read.
pub fn last_reply(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut raw = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.lines();
    // A tail that starts mid-file starts mid-line.
    if start > 0 {
        lines.next();
    }
    let reply = last_reply_in(lines.collect::<Vec<_>>().into_iter())?;
    let reply = crate::redaction::redact(&reply);
    Some(reply.chars().take(MAX_REPLY_CHARS).collect())
}

/// What an exited agy run must report to a person, from the tail of its
/// output and its exit code (WI-4966, WI-4969, WI-4970). `None` for a run
/// that ended cleanly or failed in a way no person can fix.
///
/// - exit 2 with agy's headless refusal (`a tool required the "command"
///   permission that headless mode cannot prompt for`) did not succeed: it
///   is blocked on a person to grant the permission or change the posture;
/// - a quota or rate-limit error is blocked, not a crash: a restart would
///   hit the same wall, so the session waits for the quota to return.
pub fn exit_block(
    output: &str,
    exit_code: Option<i32>,
) -> Option<vogt_engine_contract::BlockedReport> {
    let since = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    if exit_code == Some(2) {
        if let Some(permission) = crate::approval::headless_permission_denial(output) {
            return Some(vogt_engine_contract::BlockedReport {
                reason: format!(
                    "agy exited 2: a tool required the \"{permission}\" permission that \
                     headless mode cannot prompt for"
                ),
                items: vec![
                    "grant the permission (start the session in a posture that allows it) \
                     or give it the work another way, then restart it"
                        .to_string(),
                ],
                since,
                ..Default::default()
            });
        }
    }
    match crate::economics::classify_agy_error(output, exit_code)? {
        crate::economics::AgyError::Quota { message, tier } => {
            let tier = tier.map(|t| format!(" ({t})")).unwrap_or_default();
            Some(vogt_engine_contract::BlockedReport {
                reason: crate::redaction::redact(&format!(
                    "agy hit its quota or rate limit{tier}: {message}"
                ))
                .chars()
                .take(300)
                .collect(),
                items: vec![
                    "wait for the quota to reset or switch the session to another account, \
                     then resume it"
                        .to_string(),
                ],
                since,
                ..Default::default()
            })
        }
        crate::economics::AgyError::Failed { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0e6f1d2a-1111-4222-8333-944455556666";

    #[test]
    fn the_init_event_names_the_conversation() {
        let line = format!(r#"{{"type":"init","conversation_id":"{ID}"}}"#);
        assert_eq!(conversation_id_from_event(&line).as_deref(), Some(ID));
        assert_eq!(conversation_id_from_event(r#"{"type":"result"}"#), None);
        assert_eq!(
            conversation_id_from_event(r#"{"type":"init","conversation_id":"-rf"}"#),
            None
        );
        assert_eq!(conversation_id_from_event("not json"), None);
    }

    #[test]
    fn the_cache_maps_a_directory_to_its_conversation() {
        let cache = serde_json::json!({"/w/a": ID, "/w/b": {"id": "other-1"}});
        assert_eq!(
            last_conversation_for_cwd(&cache, "/w/a").as_deref(),
            Some(ID)
        );
        assert_eq!(
            last_conversation_for_cwd(&cache, "/w/b").as_deref(),
            Some("other-1")
        );
        assert_eq!(last_conversation_for_cwd(&cache, "/w/c"), None);
    }

    #[test]
    fn the_last_planner_response_with_content_is_the_reply() {
        let lines = [
            r#"{"type":"USER_INPUT","content":"hi"}"#,
            r#"{"type":"PLANNER_RESPONSE","content":"first"}"#,
            r#"{"type":"PLANNER_RESPONSE","content":[{"text":"second"}]}"#,
            r#"{"type":"PLANNER_RESPONSE","content":"  "}"#,
            r#"{"type":"USER_INPUT","content":"again"}"#,
        ];
        assert_eq!(last_reply_in(lines.into_iter()).as_deref(), Some("second"));
        assert_eq!(last_reply_in(["junk"].into_iter()), None);
    }

    #[test]
    fn the_transcript_is_read_from_the_brain_and_the_tail_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("antigravity-cli");
        let logs = state
            .join("brain")
            .join(ID)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let file = logs.join("transcript.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"done and dusted\"}\n",
        )
        .unwrap();
        assert_eq!(transcript_path(&state, ID).as_deref(), Some(file.as_path()));
        assert_eq!(last_reply(&file).as_deref(), Some("done and dusted"));
        assert_eq!(transcript_path(&state, "nope-1"), None);
    }

    #[test]
    fn exit_two_with_the_headless_refusal_is_blocked_not_success() {
        let out =
            r#"a tool required the "command" permission that headless mode cannot prompt for"#;
        let blocked = exit_block(out, Some(2)).expect("blocked");
        assert!(blocked.reason.contains("command"));
        // The same text on a clean exit is not a refusal.
        assert!(exit_block(out, Some(0)).is_none());
    }

    #[test]
    fn a_quota_error_blocks_and_another_failure_does_not() {
        let quota = "AGY_ERROR: RESOURCE_EXHAUSTED: quota exceeded";
        let blocked = exit_block(quota, Some(1)).expect("blocked");
        assert!(blocked.reason.contains("quota"));
        assert!(exit_block("AGY_ERROR: boom", Some(1)).is_none());
        assert!(exit_block("all fine", Some(0)).is_none());
    }
}
