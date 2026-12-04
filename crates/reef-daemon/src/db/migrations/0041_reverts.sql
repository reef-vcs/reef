-- R3.47 PR 2 (review of #475): the changes RevertChange made. A revert lands only with a
-- person's touch on its own commit and never automatically, whatever its tree carries, so the
-- daemon must know a revert by its change id across rewrites, undo and restarts. A row is written
-- before the revert's operation and never deleted: a row for an operation that never committed
-- names a change that does not exist. Released migrations are never edited.
CREATE TABLE reverts(repo_id TEXT NOT NULL, change_id TEXT NOT NULL,
             destination TEXT NOT NULL,
             commits TEXT NOT NULL,                       -- the commits it reverts, as the request named them, space-separated
             created_at INTEGER NOT NULL,
             PRIMARY KEY (repo_id, change_id)) WITHOUT ROWID;
