//! A reply channel from a session back to the sender of a `session.input`
//! (WI-5314).
//!
//! `session.input` records one `sin_` row per call naming the sender. The
//! session that received it answers with `session.reply`, which is addressed
//! to that sender alone. The sender reads with `session.messages` and a
//! cursor (`m<seq>`). Only the addressee and people read a message: any other
//! caller gets it filtered out, and a named get answers NotFound, so ids do
//! not leak. Bodies are redacted at rest and never written to the audit log.

use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::application::context::{write_of, AppContext, Built};
use crate::application::models::session_messages::{
    SessionInputView, SessionInputsRecentParams, SessionInputsRecentResult, SessionMessageView,
    SessionMessagesParams, SessionMessagesResult, SessionReplyParams, SessionReplyResult,
};
use crate::application::services::sessions::answers_as_person;
use crate::application::session_commit::caller_engine_session_id;
use crate::application::writes::{audited_write, validate_reason, WriteOutcome};
use crate::core::{py_repr, Clock, IdFactory, Moment, SessionMessage, SessionMessageQuery};
use crate::errors::VogtError;
use crate::observability::redact;
use crate::storage::interface::{DeclaredStore, ReadView, WriteTxn};

pub(crate) const SESSION_REPLY: &str = "session.reply";
/// The event a reply publishes. Its summary carries no body (the wake that
/// reads it is WI-5314 item B).
pub(crate) const SESSION_MESSAGE_EVENT: &str = "session.message";
/// A reply's body, in UTF-8 bytes.
pub(crate) const BODY_MAX_BYTES: usize = 16 * 1024;
/// A reply's `data`, serialized.
pub(crate) const DATA_MAX_BYTES: usize = 4 * 1024;
pub(crate) const REPLIES_PER_MINUTE: i64 = 30;
pub(crate) const REPLIES_PER_DAY: i64 = 500;
const MESSAGES_MAX: i64 = 100;
const INPUTS_MAX: i64 = 10;
const ONLY_THE_RECEIVER: &str = "only the session that received the input can reply to it";

fn parse<T: DeserializeOwned>(operation: &str, params: Value) -> Result<T, VogtError> {
    serde_json::from_value(params)
        .map_err(|err| VogtError::InvalidRequest(format!("{operation}: {err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, VogtError> {
    serde_json::to_value(value)
        .map_err(|err| VogtError::InvalidRequest(format!("result does not serialize: {err}")))
}

fn now_of<C: Clock, I: IdFactory>(ctx: &AppContext<C, I>) -> Moment {
    ctx.clock
        .lock()
        .expect("the shared clock is not poisoned")
        .now()
}

fn cursor(seq: i64) -> String {
    format!("m{seq}")
}

fn parse_cursor(text: &str) -> Result<i64, VogtError> {
    text.trim()
        .strip_prefix('m')
        .and_then(|digits| digits.parse::<i64>().ok())
        .filter(|seq| *seq >= 0)
        .ok_or_else(|| {
            VogtError::InvalidCursor(format!(
                "{} is not a message cursor (expected m<seq>, a previous next_cursor)",
                py_repr(text)
            ))
        })
}

/// The retention window, in days, floored at one.
fn retention_days<C: Clock, I: IdFactory>(ctx: &AppContext<C, I>) -> i64 {
    ctx.config.session_messages_retention_days.max(1)
}

pub fn reply_op(ctx: &Built, params: Value) -> Result<Value, VogtError> {
    let params: SessionReplyParams = parse(SESSION_REPLY, params)?;
    crate::with_ctx!(ctx, |ctx| reply(ctx, &params)
        .and_then(|result| to_value(&result)))
}

pub fn messages_op(ctx: &Built, params: Value) -> Result<Value, VogtError> {
    let params: SessionMessagesParams = parse("session.messages", params)?;
    crate::with_ctx!(ctx, |ctx| messages(ctx, &params)
        .and_then(|result| to_value(&result)))
}

pub fn inputs_recent_op(ctx: &Built, params: Value) -> Result<Value, VogtError> {
    let params: SessionInputsRecentParams = parse("session.inputs_recent", params)?;
    crate::with_ctx!(ctx, |ctx| inputs_recent(ctx, &params)
        .and_then(|result| to_value(&result)))
}

pub(crate) fn reply<C: Clock + 'static, I: IdFactory + 'static>(
    ctx: &AppContext<C, I>,
    params: &SessionReplyParams,
) -> Result<SessionReplyResult, VogtError> {
    let reason = validate_reason(&params.reason)?;
    let trimmed = params.body.trim();
    if trimmed.is_empty() {
        return Err(VogtError::InvalidRequest("a reply has a body".to_string()));
    }
    if params.body.len() > BODY_MAX_BYTES {
        return Err(VogtError::InvalidRequest(format!(
            "body is {} bytes; a reply holds at most {BODY_MAX_BYTES}",
            params.body.len()
        )));
    }
    let data = Value::Object(params.data.clone().unwrap_or_default());
    let data_bytes = data.to_string().len();
    if data_bytes > DATA_MAX_BYTES {
        return Err(VogtError::InvalidRequest(format!(
            "data is {data_bytes} bytes; a reply carries at most {DATA_MAX_BYTES}"
        )));
    }
    let Some(own) = caller_engine_session_id(ctx)? else {
        return Err(VogtError::ReportRefused(ONLY_THE_RECEIVER.to_string()));
    };
    let now = now_of(ctx);
    let horizon = now.plus_days(-retention_days(ctx));
    let view = ctx.declared.read()?;
    let input = match params
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(named) => {
            let input = view.session_input_by_id(named)?.ok_or_else(|| {
                VogtError::NotFound(format!("no session input {}", py_repr(named)))
            })?;
            if input.engine_session_id != own {
                return Err(VogtError::ReportRefused(ONLY_THE_RECEIVER.to_string()));
            }
            if input.created_at < horizon {
                return Err(VogtError::InvalidRequest(format!(
                    "in_reply_to expired: {} is older than the {}-day retention window",
                    py_repr(named),
                    retention_days(ctx)
                )));
            }
            input
        }
        None => view
            .recent_session_inputs(&own, horizon, 1)?
            .into_iter()
            .next()
            .ok_or_else(|| {
                VogtError::InvalidRequest(
                    "no input to reply to: nobody has typed into this session with session_input in the retention window"
                        .to_string(),
                )
            })?,
    };
    refuse_over_rate(&view, &own, now)?;
    let addressee = view.actor_by_id(&input.sender_actor_id)?;
    drop(view);
    let body = redact(trimmed);
    let message_id = write_of(ctx)
        .ids()
        .lock()
        .expect("the shared ids are not poisoned")
        .next("smg");
    let expires_at = now.plus_days(retention_days(ctx));
    let own_session = ctx.declared.read()?.session_by_engine_id(&own)?;
    let mut writing = write_of(ctx);
    let seq = audited_write(&mut writing, SESSION_REPLY, &reason, |txn, actor| {
        let row = SessionMessage {
            id: message_id.clone(),
            seq: 0,
            engine_session_id: own.clone(),
            session_id: own_session.as_ref().map(|session| session.id.clone()),
            author_actor_id: actor.id.clone(),
            in_reply_to: input.id.clone(),
            addressee_actor_id: input.sender_actor_id.clone(),
            body: body.clone(),
            data: data.clone(),
            created_at: now,
            expires_at,
        };
        let seq = txn.insert_session_message(&row)?;
        // The body never reaches the audit log or the event: the log is read
        // more widely, and kept longer, than the message itself.
        let detail = json!({
            "message_id": row.id,
            "in_reply_to": row.in_reply_to,
            "engine_session_id": row.engine_session_id,
            "addressee_actor_id": row.addressee_actor_id,
            "bytes": row.body.len(),
            "has_data": !params.data.as_ref().is_none_or(|data| data.is_empty()),
        });
        let entity = row
            .session_id
            .clone()
            .unwrap_or_else(|| row.engine_session_id.clone());
        Ok(WriteOutcome {
            result: seq,
            entity_kind: "session".to_string(),
            entity_id: entity,
            payload: detail,
            event_kind: SESSION_MESSAGE_EVENT.to_string(),
            summary: json!({
                "engine_session_id": row.engine_session_id,
                "message_id": row.id,
                "cursor": cursor(seq),
                "addressee_actor_id": row.addressee_actor_id,
                "in_reply_to": row.in_reply_to,
            }),
        })
    })?;
    Ok(SessionReplyResult {
        id: message_id,
        cursor: cursor(seq),
        in_reply_to: input.id,
        addressee: addressee
            .map(|actor| actor.identity_ref)
            .unwrap_or(input.sender_actor_id),
        expires_at: expires_at.to_json(),
    })
}

/// At most [`REPLIES_PER_MINUTE`] a minute and [`REPLIES_PER_DAY`] a day.
fn refuse_over_rate(view: &impl ReadView, own: &str, now: Moment) -> Result<(), VogtError> {
    for (window, cap, label) in [
        (60, REPLIES_PER_MINUTE, "minute"),
        (86_400, REPLIES_PER_DAY, "day"),
    ] {
        let since = Moment::from_unix(now.unix_seconds() - window, now.nanos());
        if view.count_session_messages_since(own, since)? >= cap {
            let oldest = view.oldest_session_message_since(own, since)?;
            let retry_after = oldest
                .map(|oldest| (oldest.unix_seconds() + window - now.unix_seconds()).max(1))
                .unwrap_or(1);
            return Err(VogtError::ReportRefused(format!(
                "rate limited: a session posts at most {cap} replies a {label}; retry_after {retry_after}s"
            )));
        }
    }
    Ok(())
}

pub(crate) fn messages<C: Clock + 'static, I: IdFactory + 'static>(
    ctx: &AppContext<C, I>,
    params: &SessionMessagesParams,
) -> Result<SessionMessagesResult, VogtError> {
    let limit = params.limit.clamp(1, MESSAGES_MAX);
    let after_seq = match params.since.as_deref() {
        Some(since) if !since.trim().is_empty() => parse_cursor(since)?,
        _ => 0,
    };
    let view = ctx.declared.read()?;
    let mut query = SessionMessageQuery {
        after_seq,
        addressee_actor_id: None,
        engine_session_id: None,
        id: None,
        now: now_of(ctx),
        limit: limit + 1,
    };
    let named = params
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match named {
        Some(message) if message.starts_with("smg_") => query.id = Some(message.to_string()),
        Some(session) if session.starts_with("ses_") => {
            query.engine_session_id = Some(
                view.session_by_id(session)?
                    .ok_or_else(|| VogtError::NotFound(format!("no session {}", py_repr(session))))?
                    .engine_session_id,
            )
        }
        Some(engine) => query.engine_session_id = Some(engine.to_string()),
        None => {}
    }
    let empty = || SessionMessagesResult {
        messages: Vec::new(),
        next_cursor: cursor(after_seq),
        truncated: false,
    };
    if !answers_as_person(ctx)? {
        // Anyone else reads only what is addressed to their own actor. A
        // caller with no actor row was never a sender.
        match view.actor_by_identity(&ctx.principal.identity_ref)? {
            Some(actor) => query.addressee_actor_id = Some(actor.id),
            None => {
                if query.id.is_some() {
                    return Err(not_found(query.id.as_deref().unwrap_or_default()));
                }
                return Ok(empty());
            }
        }
    }
    let mut rows = view.list_session_messages(&query)?;
    if let Some(id) = &query.id {
        if rows.is_empty() {
            return Err(not_found(id));
        }
    }
    let truncated = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = rows
        .last()
        .map(|row| cursor(row.seq))
        .unwrap_or_else(|| cursor(after_seq));
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let author = view.actor_by_id(&row.author_actor_id)?;
        let addressee = view.actor_by_id(&row.addressee_actor_id)?;
        messages.push(SessionMessageView {
            cursor: cursor(row.seq),
            session: row
                .session_id
                .clone()
                .unwrap_or_else(|| row.engine_session_id.clone()),
            id: row.id,
            engine_session_id: row.engine_session_id,
            author: author.map(|actor| actor.identity_ref),
            addressee: addressee.map(|actor| actor.identity_ref),
            in_reply_to: row.in_reply_to,
            body: row.body,
            data: row.data,
            created_at: row.created_at.to_json(),
            expires_at: row.expires_at.to_json(),
        });
    }
    Ok(SessionMessagesResult {
        messages,
        next_cursor,
        truncated,
    })
}

fn not_found(id: &str) -> VogtError {
    VogtError::NotFound(format!("no session message {}", py_repr(id)))
}

pub(crate) fn inputs_recent<C: Clock + 'static, I: IdFactory + 'static>(
    ctx: &AppContext<C, I>,
    params: &SessionInputsRecentParams,
) -> Result<SessionInputsRecentResult, VogtError> {
    let Some(own) = caller_engine_session_id(ctx)? else {
        return Err(VogtError::InvalidRequest(
            "session_inputs_recent lists the calling session's own inputs; this caller is not a session Vogt started"
                .to_string(),
        ));
    };
    let limit = params.limit.clamp(1, INPUTS_MAX);
    let horizon = now_of(ctx).plus_days(-retention_days(ctx));
    let view = ctx.declared.read()?;
    let mut inputs = Vec::new();
    for row in view.recent_session_inputs(&own, horizon, limit)? {
        let sender = view.actor_by_id(&row.sender_actor_id)?;
        inputs.push(SessionInputView {
            id: row.id,
            sender: sender.as_ref().map(|actor| actor.display_name.clone()),
            sender_identity: sender.map(|actor| actor.identity_ref),
            sender_session: row.sender_session_id,
            created_at: row.created_at.to_json(),
        });
    }
    Ok(SessionInputsRecentResult { inputs })
}

/// Delete expired messages, and inputs past the window that no message
/// names. Run by the scheduled sweep. Returns (messages, inputs) removed.
pub fn prune_expired<C: Clock + 'static, I: IdFactory + 'static>(
    ctx: &AppContext<C, I>,
) -> Result<(i64, i64), VogtError> {
    let now = now_of(ctx);
    ctx.declared
        .prune_session_messages(now, now.plus_days(-retention_days(ctx)))
}

#[cfg(test)]
#[path = "session_messages_test.rs"]
mod tests;
