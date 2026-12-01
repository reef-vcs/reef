-- R3.20: compute budgets (ADR 0103). compute_charges records on whose behalf the landing service
-- asked executors for each job: one row per job and proposal it was asked for (a proposal's own
-- job: its change; a batch trial's: each member of the prefix it tests), with the proposal's round
-- and the agent it counts against when it was asked (an agent label, `session:<id>` for an agent
-- with none, empty for a person's proposal). A job's time is read from jobs (elapsed_ms, and a
-- running attempt from its claim) and shared equally among its rows. Rows are deleted with their
-- job by GC's job retention, and with their repository. Released migrations are never edited.
CREATE TABLE compute_charges(repo_id TEXT NOT NULL, job_id TEXT NOT NULL, change_id TEXT NOT NULL,
             round INTEGER NOT NULL, agent TEXT NOT NULL,
             PRIMARY KEY (repo_id, job_id, change_id)) WITHOUT ROWID;
CREATE INDEX compute_charges_by_change ON compute_charges(repo_id, change_id, round);
CREATE INDEX compute_charges_by_agent ON compute_charges(repo_id, agent);
