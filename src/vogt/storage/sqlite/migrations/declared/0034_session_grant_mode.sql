-- 0034_session_grant_mode — a credential grant reads or writes (WI-5134).
--
-- `read` (every grant before this migration) lets the session fetch the named
-- secret. `write` lets it store one value there instead, for a credential it
-- just produced or rotated, without a manifest `writable` line. A read grant
-- never stores and a write grant never fetches; the engine enforces that.
ALTER TABLE session_grants ADD COLUMN mode TEXT NOT NULL DEFAULT 'read'
    CHECK (mode IN ('read', 'write'));
