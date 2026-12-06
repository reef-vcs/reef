-- R3.26: every undo the daemon writes, for the dependents it rebased. A row is written pending
-- before the undo's operation, whose reef.undo attribute carries its id, and committed with the
-- operation's id after; the next start commits or drops a pending row by finding its operation.
-- Released migrations are never edited.
CREATE TABLE undo_records(repo_id TEXT NOT NULL, id TEXT NOT NULL,   -- und_<16 hex>
             status TEXT NOT NULL,                                   -- pending committed
             undone_operation_id TEXT NOT NULL,                      -- full hex, as checked
             operation_id TEXT,                                      -- the undo's own, once committed
             actor TEXT NOT NULL,                                    -- human agent
             scope TEXT NOT NULL,                                    -- own person
             agent TEXT, workspace_id TEXT, session_id TEXT, identity_id TEXT,
             client_session TEXT, remote_token_id TEXT, remote_token_name TEXT, web_session TEXT,
             operation_collected INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL,
             PRIMARY KEY (repo_id, id)) WITHOUT ROWID;
CREATE INDEX undo_records_by_operation ON undo_records(repo_id, operation_id);
CREATE TABLE undo_dependents(repo_id TEXT NOT NULL, undo_id TEXT NOT NULL,
             change_id TEXT NOT NULL,                                -- the dependent
             below_change_id TEXT NOT NULL,                          -- the nearest written change below it
             from_commit_id TEXT NOT NULL, to_commit_id TEXT NOT NULL,
             conflicted INTEGER NOT NULL,                            -- jj's conflict in to_commit_id
             closed_at INTEGER, close_reason TEXT,                   -- proposed redone abandoned
             close_transition_id TEXT,
             PRIMARY KEY (repo_id, undo_id, change_id)) WITHOUT ROWID;
CREATE INDEX undo_dependents_open ON undo_dependents(repo_id, change_id) WHERE closed_at IS NULL;
