-- 0037_triage_escalation — Tier-2 escalation to isolated workers (WI-5664).
--
-- Widens the CHECKs from 0036: a thread may be `escalated` (an isolated worker
-- is reviewing or reproducing it), a run may end `escalated` or `reviewed`
-- (the worker's verdict), and an action may be `escalate` (the worker spawn,
-- with its session id). SQLite cannot alter a CHECK, so the three tables are
-- copied aside, dropped children first, recreated and copied back.
CREATE TABLE triage_threads_0037 AS SELECT * FROM triage_threads;
CREATE TABLE triage_runs_0037 AS SELECT * FROM triage_runs;
CREATE TABLE triage_actions_0037 AS SELECT * FROM triage_actions;

DROP TABLE triage_actions;
DROP TABLE triage_runs;
DROP TABLE triage_threads;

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
                      'replied', 'waiting', 'escalated', 'handled')),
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
                       ('replied', 'acted', 'drafted', 'deferred', 'escalated',
                        'reviewed', 'error')),
    error              TEXT,
    started_at         TEXT NOT NULL,
    finished_at        TEXT,
    UNIQUE (thread_id, trigger_comment_id)
);

CREATE INDEX idx_triage_runs_thread ON triage_runs (thread_id, started_at);

CREATE TABLE triage_actions (
    id           TEXT PRIMARY KEY,
    run_id       TEXT NOT NULL REFERENCES triage_runs (id),
    kind         TEXT NOT NULL CHECK (kind IN
                 ('comment', 'label', 'link_work', 'request_info', 'escalate')),
    payload_json TEXT NOT NULL DEFAULT '{}',
    status       TEXT NOT NULL CHECK (status IN ('proposed', 'applied', 'rejected')),
    applied_by   TEXT,
    forge_ref    TEXT,
    created_at   TEXT NOT NULL
);

CREATE INDEX idx_triage_actions_run ON triage_actions (run_id);

INSERT INTO triage_threads SELECT * FROM triage_threads_0037;
INSERT INTO triage_runs SELECT * FROM triage_runs_0037;
INSERT INTO triage_actions SELECT * FROM triage_actions_0037;

DROP TABLE triage_actions_0037;
DROP TABLE triage_runs_0037;
DROP TABLE triage_threads_0037;
