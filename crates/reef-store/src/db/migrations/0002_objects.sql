-- A commit's parents can be more than a smallint holds: 16 MiB, the largest
-- object, has room for half a million ids (ADR 0129's amendment of 2026-12-31).
ALTER TABLE objects ALTER COLUMN parent_count TYPE integer;
-- With the repository in it, this index read a whole one for a lookup by many
-- object ids: the planner takes that for cheaper than a descent for each, and
-- with no statistics for a repository it takes it for one row. A segment id is
-- 128 random bits, so it alone finds what the foreign key and the collector ask.
DROP INDEX objects_by_segment;
CREATE INDEX objects_by_segment ON objects (segment_id);
