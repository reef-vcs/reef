-- R3.46 (ADR 0120): one push of a pending instruction to the runner its
-- [[webhooks]] entry names. `id` is the webhook-id, the same on every attempt
-- and across restarts. An attempt is recorded (attempts, last_attempt_at, and
-- next_attempt_at for its retry) before it is sent. Rows are kept with their
-- instruction and deleted with their repository. Released migrations are never edited.
CREATE TABLE webhook_deliveries(
  id TEXT PRIMARY KEY,                 -- msg_<32 hex>
  repo_id TEXT NOT NULL,
  comment_id TEXT NOT NULL,
  endpoint TEXT NOT NULL,              -- the [[webhooks]] entry's name
  state TEXT NOT NULL CHECK (state IN ('waiting', 'sent', 'gave_up', 'skipped')),
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER,             -- ms since the epoch; NULL once final
  created_at INTEGER NOT NULL,
  last_attempt_at INTEGER,
  last_status INTEGER,                 -- the last answer's HTTP status; NULL for none
  last_error TEXT,                     -- the daemon's words: never an address, a body or a secret
  sent_at INTEGER,
  UNIQUE(repo_id, comment_id)
);
CREATE INDEX webhook_deliveries_due ON webhook_deliveries(next_attempt_at) WHERE state = 'waiting';
