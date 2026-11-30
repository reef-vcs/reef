-- R3.35: a person's conflict takeover, go-ahead, queueing or give-back through the web listener
-- records the web UI session it came through, as 0029_web_audit does for transitions, comments and
-- landings: 16 hex digits of the digest of the session's token, never the token. NULL for any
-- other call. Released migrations are never edited.
ALTER TABLE conflict_assignment_events ADD COLUMN by_web_session TEXT;
