-- R3.29: intent conflict escalation (ADR 0114). A resolver that finds the sides disagree on what
-- to build escalates its assignment: BLOCKED, reason intent, until a person's go-ahead after
-- intent_at. Times are milliseconds since the Unix epoch. Released migrations are never edited.
ALTER TABLE conflict_assignments ADD COLUMN intent_at INTEGER;          -- the last escalation
ALTER TABLE conflict_assignments ADD COLUMN intent_session_id TEXT;     -- the session that escalated
ALTER TABLE conflict_assignments ADD COLUMN intent_agent TEXT;          -- its agent
ALTER TABLE conflict_assignments ADD COLUMN intent_comment_id TEXT;     -- the help request: the question
ALTER TABLE conflict_assignments ADD COLUMN intent_answer_id TEXT;      -- the person's answer that let it go on
ALTER TABLE conflict_assignments ADD COLUMN escalations INTEGER NOT NULL DEFAULT 0;
