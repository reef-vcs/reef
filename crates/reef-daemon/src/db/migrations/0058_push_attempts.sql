-- Pushes not yet recorded (R4.14, ADR 0070): a push is written here before git
-- runs and deleted when a push of its branch is recorded. A later push or
-- fetch that finds commit_id on the remote records it from `record`.
CREATE TABLE push_attempts (
    repo_id TEXT NOT NULL,
    git_remote TEXT NOT NULL,
    branch TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    record TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    PRIMARY KEY (repo_id, git_remote, branch, commit_id)
);
