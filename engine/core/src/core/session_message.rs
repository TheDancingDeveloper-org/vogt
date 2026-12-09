//! A reply channel from a session back to the sender of a `session.input`
//! (WI-5314).

use super::Moment;

/// Who typed into a session, once per `session.input` call. Never the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInputRecord {
    /// `sin_<ulid>`.
    pub id: String,
    pub engine_session_id: String,
    /// The `ses_` id when the target is a session Vogt started.
    pub session_id: Option<String>,
    pub sender_actor_id: String,
    /// The sender's own `ses_` id when the sender is a session.
    pub sender_session_id: Option<String>,
    pub created_at: Moment,
}

/// A session's reply, addressed to the sender of one of its inputs.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMessage {
    /// `smg_<ulid>`.
    pub id: String,
    /// The store-wide cursor. The store assigns it on insert.
    pub seq: i64,
    pub engine_session_id: String,
    pub session_id: Option<String>,
    pub author_actor_id: String,
    pub in_reply_to: String,
    pub addressee_actor_id: String,
    pub body: String,
    pub data: serde_json::Value,
    pub created_at: Moment,
    pub expires_at: Moment,
}

/// Which messages a read may return.
#[derive(Debug, Clone)]
pub struct SessionMessageQuery {
    /// Only messages with a `seq` above this.
    pub after_seq: i64,
    /// Only messages addressed to this actor; `None` for a person's read.
    pub addressee_actor_id: Option<String>,
    /// Only messages from this engine session.
    pub engine_session_id: Option<String>,
    /// Only this message.
    pub id: Option<String>,
    /// Hide messages that expired at or before this moment.
    pub now: Moment,
    pub limit: i64,
}
