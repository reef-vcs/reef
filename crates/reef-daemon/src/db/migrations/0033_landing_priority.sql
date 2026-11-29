-- R3.21: landing queue priority (ADR 0096). What the change's last judgment
-- found: the [[priority.rule]] adds, the policy's `human`, why a person waits
-- (request, proposal, signoff, comma-separated; empty when only an agent does),
-- and the rules that matched (a JSON array of indexes). Released migrations
-- are never edited.
ALTER TABLE landings ADD COLUMN priority_add INTEGER NOT NULL DEFAULT 0;
ALTER TABLE landings ADD COLUMN priority_human INTEGER NOT NULL DEFAULT 100;
ALTER TABLE landings ADD COLUMN waiting TEXT NOT NULL DEFAULT '';
ALTER TABLE landings ADD COLUMN priority_rules TEXT NOT NULL DEFAULT '[]';
