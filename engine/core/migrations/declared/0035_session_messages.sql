-- 0035_session_messages — a reply channel back to the sender of session_input (WI-5314).
--
-- `session_inputs` records who typed into a session, one row per
-- `session.input` call, never the text. A `session.reply` names one of those
-- rows, and its sender becomes the reply's addressee: only the addressee and
-- people read it. `seq` is the read cursor (`m<seq>`), strictly increasing
-- across the store, because ULIDs minted in one millisecond can tie. Both
-- tables are kept for `session_messages_retention_days` and then pruned by
-- the scheduled sweep; reads also hide a message past `expires_at`.
CREATE TABLE session_inputs (
    id                TEXT PRIMARY KEY,
    engine_session_id TEXT NOT NULL,
    session_id        TEXT,
    sender_actor_id   TEXT NOT NULL REFERENCES actors (id),
    sender_session_id TEXT,
    created_at        TEXT NOT NULL
);

CREATE INDEX idx_session_inputs_session
    ON session_inputs (engine_session_id, created_at);
CREATE INDEX idx_session_inputs_created ON session_inputs (created_at);

CREATE TABLE session_messages (
    id                 TEXT PRIMARY KEY,
    seq                INTEGER NOT NULL UNIQUE,
    engine_session_id  TEXT NOT NULL,
    session_id         TEXT,
    author_actor_id    TEXT NOT NULL REFERENCES actors (id),
    in_reply_to        TEXT NOT NULL REFERENCES session_inputs (id),
    addressee_actor_id TEXT NOT NULL REFERENCES actors (id),
    body               TEXT NOT NULL CHECK (length(trim(body)) > 0),
    data               TEXT NOT NULL DEFAULT '{}',
    created_at         TEXT NOT NULL,
    expires_at         TEXT NOT NULL
);

CREATE INDEX idx_session_messages_addressee
    ON session_messages (addressee_actor_id, seq);
CREATE INDEX idx_session_messages_session
    ON session_messages (engine_session_id, seq);
CREATE INDEX idx_session_messages_created
    ON session_messages (engine_session_id, created_at);
CREATE INDEX idx_session_messages_expires ON session_messages (expires_at);
