-- 0036_forge_triage — forge triage state (WI-5662, design docs/design/forge-triage.md).
--
-- Thread content (bodies, comments) is never copied here: these tables hold
-- only triage state and Vogt's own outputs. `triage_threads.seq` gives the
-- `TT-<seq>` id. A run is unique per (thread, trigger) so re-polls and
-- duplicate webhooks never double-reply.
CREATE TABLE triage_settings (
    project_id    TEXT PRIMARY KEY REFERENCES projects (id),
    mode          TEXT NOT NULL DEFAULT 'off'
                  CHECK (mode IN ('off', 'draft', 'auto_reply')),
    auto_act      INTEGER NOT NULL DEFAULT 0,
    max_turns     INTEGER NOT NULL DEFAULT 8 CHECK (max_turns BETWEEN 5 AND 10),
    sandbox_repro INTEGER NOT NULL DEFAULT 0,
    triage_labels TEXT NOT NULL DEFAULT '[]',
    watermark     TEXT,
    revision      INTEGER NOT NULL DEFAULT 1,
    updated_by    TEXT,
    updated_at    TEXT NOT NULL
);

CREATE TABLE triage_threads (
    id               TEXT PRIMARY KEY,
    seq              INTEGER NOT NULL UNIQUE,
    project_id       TEXT NOT NULL REFERENCES projects (id),
    forge            TEXT NOT NULL CHECK (forge IN ('github', 'forgejo')),
    repo             TEXT NOT NULL,
    number           INTEGER NOT NULL,
    kind             TEXT NOT NULL CHECK (kind IN ('issue', 'pr', 'discussion')),
    url              TEXT NOT NULL,
    title            TEXT NOT NULL,
    author           TEXT NOT NULL,
    state            TEXT NOT NULL CHECK (state IN
                     ('new', 'triaging', 'drafted', 'needs_maintainer',
                      'replied', 'waiting', 'handled')),
    tier             INTEGER CHECK (tier IS NULL OR tier BETWEEN 1 AND 3),
    category         TEXT,
    summary          TEXT,
    linked_work_ref  TEXT,
    trigger_id       TEXT NOT NULL,
    seen_comments    INTEGER NOT NULL DEFAULT 0,
    last_external_at TEXT NOT NULL,
    last_reply_at    TEXT,
    revision         INTEGER NOT NULL DEFAULT 1,
    updated_at       TEXT NOT NULL,
    UNIQUE (project_id, forge, repo, number)
);

CREATE INDEX idx_triage_threads_state ON triage_threads (state, last_external_at);
CREATE INDEX idx_triage_threads_work ON triage_threads (linked_work_ref);

CREATE TABLE triage_runs (
    id                 TEXT PRIMARY KEY,
    thread_id          TEXT NOT NULL REFERENCES triage_threads (id),
    trigger_comment_id TEXT NOT NULL,
    model              TEXT NOT NULL,
    turns              INTEGER NOT NULL DEFAULT 0,
    tokens_in          INTEGER NOT NULL DEFAULT 0,
    tokens_out         INTEGER NOT NULL DEFAULT 0,
    cost_usd           REAL,
    outcome            TEXT CHECK (outcome IS NULL OR outcome IN
                       ('replied', 'acted', 'drafted', 'deferred', 'error')),
    error              TEXT,
    started_at         TEXT NOT NULL,
    finished_at        TEXT,
    UNIQUE (thread_id, trigger_comment_id)
);

CREATE INDEX idx_triage_runs_thread ON triage_runs (thread_id, started_at);

CREATE TABLE triage_actions (
    id           TEXT PRIMARY KEY,
    run_id       TEXT NOT NULL REFERENCES triage_runs (id),
    kind         TEXT NOT NULL CHECK (kind IN ('comment', 'label', 'link_work', 'request_info')),
    payload_json TEXT NOT NULL DEFAULT '{}',
    status       TEXT NOT NULL CHECK (status IN ('proposed', 'applied', 'rejected')),
    applied_by   TEXT,
    forge_ref    TEXT,
    created_at   TEXT NOT NULL
);

CREATE INDEX idx_triage_actions_run ON triage_actions (run_id);
