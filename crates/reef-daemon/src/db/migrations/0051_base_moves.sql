-- #424: the notice a moved workspace carries, one open row per moved workspace: the latest
-- operation of another workspace (or of none) that moved its change onto a new parent, and how
-- many since the row opened. `from_commit_id` and `first_at` are the first move's and stay; the
-- upsert replaces the rest. Cleared when the workspace's own write moves its change, its change is
-- abandoned, or it is released or reclaimed. Released migrations are never edited.
CREATE TABLE workspace_base_moves(repo_id TEXT NOT NULL,
             workspace_id TEXT NOT NULL REFERENCES workspaces(id),
             by_workspace_id TEXT,                                  -- NULL: the write named no workspace
             by_owner TEXT NOT NULL,                                -- untrusted text, at most 256 bytes
             kind TEXT NOT NULL,                                    -- OPERATION_KIND_SNAPSHOT, ...
             operation_id TEXT NOT NULL,                            -- full hex
             below_change_id TEXT NOT NULL,                         -- the change whose write moved it
             from_commit_id TEXT NOT NULL,                          -- before the first move
             to_commit_id TEXT NOT NULL,                            -- after the latest
             moves INTEGER NOT NULL,                                -- since the row opened
             first_at INTEGER NOT NULL, last_at INTEGER NOT NULL,
             PRIMARY KEY (workspace_id));
