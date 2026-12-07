//! `session.digest`: one session's digest from a single engine row plus a
//! transcript tail. Ports `digest` in `sessions.py`.
//!
//! Numbers come from the row's `economics` when the engine already computed
//! them and stay null when it did not: this read does not meter a transcript.
//! The excerpt is the list digest's tail read, clipped to 120 characters, and
//! null when the transcript cannot be found or read.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::adapters::engine::{EngineBlocked, EngineSession};
use crate::adapters::transcripts;
use crate::application::context::{AppContext, Built};
use crate::application::services::sessions::resolve_target;
use crate::core::session_economics::{context_pct, SessionEconomics};
use crate::core::{from_iso, py_repr, to_json_timestamp, Clock, IdFactory};
use crate::errors::VogtError;
use crate::storage::interface::{DeclaredStore, ReadView};

const EXCERPT_LIMIT: usize = 120;

pub(crate) fn digest_op(ctx: &Built, params: Value) -> Result<Value, VogtError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let window = params
        .get("context_window")
        .and_then(Value::as_i64)
        .filter(|window| *window > 0);
    let since = params
        .get("since")
        .and_then(Value::as_str)
        .map(str::to_string);
    let body = crate::with_ctx!(ctx, |ctx| digest_in(ctx, &id, window))?;
    Ok(crate::application::unchanged::stamp(
        body,
        since.as_deref(),
        &["id"],
    ))
}

pub(crate) fn digest_in<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    id: &str,
    window: Option<i64>,
) -> Result<Value, VogtError> {
    let target = resolve_target(ctx, id)?;
    let live = match ctx.engine.as_ref() {
        Some(engine) => match engine.get_session(&target.engine_session_id) {
            Ok(found) => found,
            Err(VogtError::EngineUnavailable(_)) => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    if live.is_none() && target.session.is_none() {
        return Err(VogtError::NotFound(format!("no session {}", py_repr(id))));
    }
    let Some(live) = live else {
        return Ok(result(
            id,
            None,
            &Numbers::default(),
            window,
            None,
            None,
            None,
            None,
            None,
        ));
    };
    let template = target
        .session
        .as_ref()
        .and_then(|row| row.template.as_deref());
    let (excerpt, reply_at, full_reply) = excerpt_of(ctx, &live, template);
    let current_step = current_step_of(ctx, &live.id);
    let done_line = extract_done_line(full_reply.as_deref(), live.done_at.as_deref());
    let latest_handoff_ref = target
        .session
        .as_ref()
        .and_then(|row| row.work_item_id.as_deref())
        .and_then(|work_item_id| latest_handoff_ref_of(ctx, work_item_id));
    let numbers = live.economics.as_ref().map(numbers_of).unwrap_or_default();
    Ok(result(
        id,
        Some(&live),
        &numbers,
        window,
        excerpt,
        reply_at,
        current_step,
        done_line,
        latest_handoff_ref,
    ))
}

/// The engine's counters. A value that is not an integer is absent rather
/// than zero: zero would say the session was measured and did nothing.
#[derive(Default)]
struct Numbers {
    reported: bool,
    turns: Option<i64>,
    context: Option<i64>,
    peak: Option<i64>,
    compactions: Option<i64>,
    output: Option<i64>,
    usage_measured: Option<bool>,
}

fn numbers_of(economics: &Map<String, Value>) -> Numbers {
    let int = |name: &str| economics.get(name).and_then(Value::as_i64);
    Numbers {
        reported: true,
        turns: int("turns"),
        context: int("context_tokens"),
        peak: int("peak_context_tokens"),
        compactions: int("compactions"),
        output: int("output_tokens"),
        usage_measured: economics.get("usage_measured").and_then(Value::as_bool),
    }
}

/// The last reply's clipped excerpt, its timestamp, and the full text (used
/// to detect a `done_line`). Supports opencode (via engine `/replies`) as well
/// as agy, Claude Code, and Codex (via transcript files).
fn excerpt_of<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    live: &EngineSession,
    template: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    if live.conversation_agent.as_deref() == Some("opencode") {
        if let Some(engine) = ctx.engine.as_ref() {
            if let Ok(Some((_, replies))) = engine.session_replies(&live.id, 1) {
                if let Some((text, at)) = replies.last() {
                    let excerpt = transcripts::excerpt(text)
                        .chars()
                        .take(EXCERPT_LIMIT)
                        .collect();
                    let reply_at = timestamp(at.as_deref());
                    return (Some(excerpt), reply_at, Some(text.clone()));
                }
            }
        }
        return (None, None, None);
    }
    let roots = &ctx.config.session_transcript_roots;
    if roots.is_empty() {
        return (None, None, None);
    }
    let roots: HashMap<&str, &Path> = roots
        .iter()
        .map(|(agent, root)| (agent.as_str(), root.as_path()))
        .collect();
    let Some(found) = transcripts::find_for_session(
        &roots,
        &ctx.config.claude_account_dirs,
        &live.id,
        live.conversation_id.as_deref(),
        live.command.as_deref(),
        template,
        Some(live.cwd.as_str()),
        None,
        true,
    ) else {
        return (None, None, None);
    };
    // The transcript file's own modification time: `updated_at` follows the
    // engine's activity change and can lag the transcript, so the reader gets
    // the age of what the excerpt was read from (WI-3992).
    let reply_at = std::fs::metadata(&found.path)
        .and_then(|meta| meta.modified())
        .ok()
        .map(|moment| {
            chrono::DateTime::<chrono::Utc>::from(moment)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
    let full_reply = transcripts::last_replies(&found, 1)
        .into_iter()
        .last()
        .map(|reply| reply.text);
    let excerpt = transcripts::last_reply_excerpt(&found)
        .map(|excerpt| excerpt.chars().take(EXCERPT_LIMIT).collect());
    (excerpt, reply_at, full_reply)
}

fn current_step_of<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    engine_session_id: &str,
) -> Option<String> {
    let view = ctx.declared.read().ok()?;
    let reports = view
        .list_session_reports(Some(engine_session_id), None, None, 1)
        .ok()?;
    let latest = reports.first()?;
    let text = latest
        .fields
        .next_step
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!latest.summary.trim().is_empty()).then_some(latest.summary.as_str()))?;
    Some(text.trim().chars().take(EXCERPT_LIMIT).collect())
}

pub(crate) fn extract_done_line(last_reply: Option<&str>, done_at: Option<&str>) -> Option<String> {
    if let Some(reply) = last_reply {
        for line in reply.lines().rev() {
            let trimmed = line.trim();
            if trimmed.starts_with("AUTOPILOT: DONE") {
                return Some(trimmed.chars().take(EXCERPT_LIMIT).collect());
            }
        }
    }
    done_at
        .filter(|ts| !ts.trim().is_empty())
        .map(|ts| format!("done at {ts}"))
}

fn latest_handoff_ref_of<C: Clock, I: IdFactory>(
    ctx: &AppContext<C, I>,
    work_item_id: &str,
) -> Option<String> {
    let view = ctx.declared.read().ok()?;
    let comments = view.comments_for(work_item_id, 20, true).ok()?;
    comments
        .into_iter()
        .find(|comment| comment.kind == "handoff")
        .map(|comment| comment.id)
}

fn blocked_of(blocked: &EngineBlocked) -> Value {
    json!({
        "blocker": blocked.reason,
        "items": blocked.items,
        "since": timestamp(blocked.since.as_deref()),
    })
}

/// The engine's RFC3339 string in the answer's form, or null if unreadable.
fn timestamp(text: Option<&str>) -> Option<String> {
    let text = text.filter(|text| !text.is_empty())?;
    from_iso(&text.replace('Z', "+00:00"))
        .ok()
        .map(to_json_timestamp)
}

#[expect(
    clippy::too_many_arguments,
    reason = "session digest fields are assembled in one place"
)]
fn result(
    id: &str,
    live: Option<&EngineSession>,
    numbers: &Numbers,
    window: Option<i64>,
    excerpt: Option<String>,
    reply_at: Option<String>,
    current_step: Option<String>,
    done_line: Option<String>,
    latest_handoff_ref: Option<String>,
) -> Value {
    // The turn limit the session was started with, so the line reads
    // `41/120 turns` (used/limit), not a bare `41 turns` that could be taken
    // for the limit. No budget on the row leaves the bare "used" form.
    let turn_budget = live
        .and_then(|session| session.budget.as_ref())
        .and_then(|budget| budget.get("turns"))
        .and_then(Value::as_i64);
    let budget_line = numbers.reported.then(|| {
        SessionEconomics {
            turns: numbers.turns.unwrap_or(0),
            context_tokens: numbers.context.unwrap_or(0),
            peak_context_tokens: numbers.peak.unwrap_or(0),
            compactions: numbers.compactions.unwrap_or(0),
            output_tokens: numbers.output.unwrap_or(0),
            usage_measured: numbers.usage_measured.unwrap_or(false),
            ..SessionEconomics::default()
        }
        .budget_line(turn_budget, window)
    });
    let percent = match (window, numbers.context) {
        (Some(window), Some(context)) => Some(context_pct(context, window)),
        _ => None,
    };
    json!({
        "id": id,
        "name": live.map(|session| session.name.as_str()).filter(|name| !name.is_empty()),
        "work_item": live.and_then(|session| session.work_item.as_deref()),
        "activity": live.map(|session| session.activity.as_str()),
        "blocked": live.and_then(|session| session.blocked.as_ref()).map(blocked_of),
        "last_reply_excerpt": excerpt,
        "last_reply_at": reply_at,
        "current_step": current_step,
        "done_line": done_line,
        "latest_handoff_ref": latest_handoff_ref,
        "turns": numbers.turns,
        "context_tokens": numbers.context,
        "peak_context_tokens": numbers.peak,
        "compactions": numbers.compactions,
        "output_tokens": numbers.output,
        "usage_measured": numbers.usage_measured,
        "context_pct": percent,
        "budget_line": budget_line,
        "updated_at": timestamp(live.and_then(|session| session.activity_changed_at.as_deref())),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{json, Value};

    use crate::adapters::transcripts::claude_key;
    use crate::application::session_economics::tests::{built, engine_row, run};

    const ENGINE_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn row(extra: Value) -> Value {
        let mut summary = json!({
            "id": ENGINE_ID,
            "name": "agent",
            "activity": "idle",
            "cwd": "/srv/vogt",
            "alive": true,
            "created_at": "2026-10-05T00:00:00Z",
            "activity_changed_at": "2026-10-05T00:02:00Z",
            "work_item": "WI-7",
        });
        for (key, value) in extra.as_object().unwrap() {
            summary[key] = value.clone();
        }
        summary
    }

    fn digest(name: &str, summary: Value, params: Value) -> Value {
        let built = built(name, Vec::new(), Some(engine_row(summary)));
        run(&built, "session.digest", params).unwrap()
    }

    #[test]
    fn digest_reads_economics_the_row_already_carries() {
        let result = digest(
            "digest-econ",
            row(json!({"economics": {
                "turns": 96, "context_tokens": 122_000, "peak_context_tokens": 180_000,
                "compactions": 2, "output_tokens": 4000, "usage_measured": true
            }})),
            json!({"id": ENGINE_ID, "context_window": 200_000}),
        );
        assert_eq!(result["id"], ENGINE_ID);
        assert_eq!(result["name"], "agent");
        assert_eq!(result["work_item"], "WI-7");
        assert_eq!(result["activity"], "idle");
        assert_eq!(result["turns"], 96);
        assert_eq!(result["context_tokens"], 122_000);
        assert_eq!(result["peak_context_tokens"], 180_000);
        assert_eq!(result["compactions"], 2);
        assert_eq!(result["output_tokens"], 4000);
        assert_eq!(result["usage_measured"], true);
        assert_eq!(result["context_pct"], 61);
        assert_eq!(result["budget_line"], "96 turns, 61% ctx, 2 compactions");
        assert_eq!(result["updated_at"], "2026-10-05T00:02:00Z");
        assert!(result["blocked"].is_null());
        assert!(result["last_reply_excerpt"].is_null());
    }

    #[test]
    fn a_digest_read_with_its_own_cursor_is_unchanged() {
        let built = built("digest-since", Vec::new(), Some(engine_row(row(json!({})))));
        let first = run(&built, "session.digest", json!({"id": ENGINE_ID})).unwrap();
        assert_eq!(first["unchanged"], false);
        let cursor = first["cursor"].as_str().unwrap().to_string();
        let again = run(
            &built,
            "session.digest",
            json!({"id": ENGINE_ID, "since": cursor}),
        )
        .unwrap();
        assert_eq!(
            again,
            json!({"id": ENGINE_ID, "unchanged": true, "cursor": cursor})
        );
        let stale = run(
            &built,
            "session.digest",
            json!({"id": ENGINE_ID, "since": "0000000000000000"}),
        )
        .unwrap();
        assert_eq!(stale["unchanged"], false);
        assert_eq!(stale["activity"], "idle");
    }

    #[test]
    fn budget_line_shows_used_over_the_started_turn_limit() {
        let result = digest(
            "digest-limit",
            row(json!({
                "economics": {"turns": 41, "context_tokens": 120},
                "budget": {"turns": 120, "wall_clock_minutes": 90}
            })),
            json!({"id": ENGINE_ID}),
        );
        assert_eq!(result["budget_line"], "41/120 turns");
    }

    #[test]
    fn absent_economics_stays_null() {
        let result = digest("digest-none", row(json!({})), json!({"id": ENGINE_ID}));
        for field in [
            "turns",
            "context_tokens",
            "peak_context_tokens",
            "compactions",
            "output_tokens",
            "usage_measured",
            "context_pct",
            "budget_line",
        ] {
            assert!(result[field].is_null(), "{field}: {}", result[field]);
        }
    }

    #[test]
    fn no_window_omits_the_percentage() {
        let result = digest(
            "digest-nowindow",
            row(json!({"economics": {"turns": 3, "context_tokens": 120, "compactions": 1}})),
            json!({"id": ENGINE_ID}),
        );
        assert!(result["context_pct"].is_null());
        assert_eq!(result["budget_line"], "3 turns, 1 compaction");
        assert!(result["usage_measured"].is_null());
    }

    #[test]
    fn blocked_report_carries_the_reason_and_the_items() {
        let result = digest(
            "digest-blocked",
            row(json!({"blocked": {
                "reason": "needs the bot token",
                "items": ["create the bot"],
                "since": "2026-10-05T00:03:00Z"
            }})),
            json!({"id": ENGINE_ID}),
        );
        assert_eq!(result["blocked"]["blocker"], "needs the bot token");
        assert_eq!(result["blocked"]["items"], json!(["create the bot"]));
        assert_eq!(result["blocked"]["since"], "2026-10-05T00:03:00Z");
        assert!(result["last_reply_excerpt"].is_null());
    }

    #[test]
    fn a_transcript_fills_the_excerpt() {
        let dir =
            std::env::temp_dir().join(format!("vogt-digest-transcripts-{}", std::process::id()));
        let root = dir.join("claude");
        let directory = root.join(claude_key("/srv/vogt"));
        fs::create_dir_all(&directory).unwrap();
        let long = "x".repeat(200);
        fs::write(
            directory.join(format!("{ENGINE_ID}.jsonl")),
            format!(
                "{}\n",
                json!({
                    "type": "assistant",
                    "timestamp": "2026-10-05T00:04:00Z",
                    "cwd": "/srv/vogt",
                    "message": {"id": "m1", "role": "assistant",
                        "content": [{"type": "text", "text": format!("The bot is created. {long}")}]}
                })
            ),
        )
        .unwrap();
        let summary = row(json!({"command": format!("claude --session-id {ENGINE_ID}")}));
        let built = built(
            "digest-file",
            vec![("claude".to_string(), root)],
            Some(engine_row(summary)),
        );
        let result = run(&built, "session.digest", json!({"id": ENGINE_ID})).unwrap();
        let excerpt = result["last_reply_excerpt"].as_str().unwrap();
        assert!(excerpt.starts_with("The bot is created."), "{excerpt}");
        assert_eq!(excerpt.chars().count(), 120);
        let at = result["last_reply_at"].as_str().unwrap();
        assert!(at.ends_with('Z') && at.len() == 20, "{at}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_session_is_not_found() {
        let built = built(
            "digest-missing",
            Vec::new(),
            Some(engine_row(row(json!({})))),
        );
        let error = run(&built, "session.digest", json!({"id": "ses_nope"})).unwrap_err();
        assert_eq!(error.to_string(), "no session 'ses_nope'");
    }
}
