-- R3.22: behavioral diff jobs (ADR 0105). A behavioral-diff job names the base tree its test
-- outcomes are compared against, and a commit with that tree; both NULL for every other job.
-- The base is part of spec_digest, so the same tree against another base is another job.
-- Released migrations are never edited.
ALTER TABLE jobs ADD COLUMN base_tree_id TEXT;
ALTER TABLE jobs ADD COLUMN base_commit_id TEXT;
