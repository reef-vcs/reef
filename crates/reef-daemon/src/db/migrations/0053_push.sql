-- R3.40 (ADR 0119): a paired device's Web Push subscription, one per token.
-- `endpoint`, `p256dh` and `auth` come from the phone's `PushSubscription`;
-- `vapid_key` is the fingerprint of the daemon key it was made for, so a
-- restored daemon skips it until the phone subscribes again. The cursor
-- (`raise_epoch`, `raised_through`) is the raise ledger's news line and is
-- NULL until the first ready board. A token's row goes with the token.
CREATE TABLE push_subscriptions(
  id TEXT PRIMARY KEY,                       -- psh_<16 hex>
  token_id TEXT NOT NULL UNIQUE REFERENCES remote_tokens(id) ON DELETE CASCADE,
  endpoint TEXT NOT NULL UNIQUE,             -- at most 1,024 bytes, allowlisted host
  p256dh BLOB NOT NULL,                      -- 65-byte uncompressed P-256 point
  auth BLOB NOT NULL,                        -- 16 bytes
  vapid_key TEXT NOT NULL,                   -- fingerprint of the key it was made for
  raise_epoch TEXT,
  raised_through INTEGER,                    -- NULL until the first ready board
  created_at INTEGER NOT NULL,
  last_sent_at INTEGER,
  last_status INTEGER,
  last_error TEXT,
  failing_since INTEGER
);
