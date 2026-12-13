-- #478: the one-use challenges the daemon issues for a web undo or revert.
-- Only the challenge's SHA-256 is stored. A row is used by the one UPDATE
-- that sets spent_at while it is unspent and unexpired; rows are deleted an
-- hour after they expire, past the caps, or with their repository.
CREATE TABLE web_touches(digest BLOB NOT NULL PRIMARY KEY,
             repo_id TEXT NOT NULL,
             starter TEXT NOT NULL,          -- web:<session> device:<token id>
             origin TEXT NOT NULL, rp_id TEXT NOT NULL,
             identity_id TEXT NOT NULL,
             approves TEXT NOT NULL,         -- JSON
             issued_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
             spent_at INTEGER) WITHOUT ROWID;
CREATE INDEX web_touches_pending ON web_touches(starter, issued_at) WHERE spent_at IS NULL;
CREATE INDEX web_touches_by_expiry ON web_touches(expires_at);
-- #480: revert's read counts a landing's group by operation (R3.47), and
-- StartRevert runs that read a second time before the touch.
CREATE INDEX landings_by_operation ON landings(repo_id, operation_id) WHERE operation_id IS NOT NULL;
