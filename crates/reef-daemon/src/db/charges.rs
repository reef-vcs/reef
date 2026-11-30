//! Queries on `compute_charges` (R3.20, ADR 0103): on whose behalf the
//! landing service asked executors for each job, and the time those jobs
//! spent, per proposal, per agent and for the repository.
//!
//! A job's time stays in `jobs`; a charge row never holds a time. A job's
//! time is shared equally among its rows, so a batch trial's members each
//! pay their share and the repository pays the whole.

use std::collections::HashMap;

use rusqlite::{OptionalExtension as _, params};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

/// What a proposal's charge rows count against (R3.20): its round, and the
/// agent it had when they were written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owner {
    /// The proposal's round.
    pub round: u32,
    /// `lifecycle.proposed_by_agent`: the agent label, when it had one.
    pub label: Option<String>,
    /// The actor of its newest committed `proposed` transition with cause
    /// `request`: `human`, `agent` or `daemon`.
    pub actor: Option<String>,
    /// That transition's session.
    pub session: Option<String>,
}

/// The time charged in one repository (R3.20): each open proposal's round,
/// each agent in the window, and the repository in the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpendRows {
    /// Each open proposal's round, in milliseconds.
    pub proposals: HashMap<String, i64>,
    /// Each agent's time in the window, and the oldest `finished_at` the
    /// window counted for it.
    pub agents: HashMap<String, (i64, Option<Timestamp>)>,
    /// The repository's time in the window, and its oldest `finished_at`.
    pub repository: (i64, Option<Timestamp>),
}

impl Db {
    /// Records that `job_id` was asked for each `(change, round, agent)`:
    /// one row per proposal, keeping a row already written.
    pub fn charge_job(
        &self,
        repo: RepoId,
        job_id: &str,
        rows: &[(String, u32, String)],
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO compute_charges(repo_id, job_id, change_id, round, agent)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (change, round, agent) in rows {
                insert.execute(params![repo, job_id, change, round, agent])?;
            }
            Ok(())
        })
    }

    /// The round and agent a proposal's jobs are charged under, or `None`
    /// when the change has no lifecycle row.
    pub fn proposal_owner(&self, repo: RepoId, change: &str) -> Result<Option<Owner>, DbError> {
        self.with(|conn| {
            let row: Option<(u32, Option<String>)> = conn
                .query_row(
                    "SELECT round, proposed_by_agent FROM lifecycle
                     WHERE repo_id = ?1 AND change_id = ?2",
                    params![repo, change],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((round, label)) = row else {
                return Ok(None);
            };
            let transition: Option<(String, Option<String>)> = conn
                .query_row(TRANSITION, params![repo, change], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            let (actor, session) =
                transition.map_or((None, None), |(actor, session)| (Some(actor), session));
            Ok(Some(Owner {
                round,
                label,
                actor,
                session,
            }))
        })
    }

    /// The owner of every open proposal in `repo`, in one statement.
    pub fn open_owners(&self, repo: RepoId) -> Result<HashMap<String, Owner>, DbError> {
        self.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT l.change_id, l.round, l.proposed_by_agent,
                        (SELECT t.actor FROM lifecycle_transitions t
                         WHERE t.repo_id = l.repo_id AND t.change_id = l.change_id
                           AND t.status = 'committed' AND t.to_state = 'proposed'
                           AND t.cause = 'request'
                         ORDER BY t.seq DESC LIMIT 1),
                        (SELECT t.session_id FROM lifecycle_transitions t
                         WHERE t.repo_id = l.repo_id AND t.change_id = l.change_id
                           AND t.status = 'committed' AND t.to_state = 'proposed'
                           AND t.cause = 'request'
                         ORDER BY t.seq DESC LIMIT 1)
                 FROM lifecycle l
                 WHERE l.repo_id = ?1 AND l.state IN ('proposed', 'queued')",
            )?;
            let rows = stmt.query_map(params![repo], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Owner {
                        round: row.get(1)?,
                        label: row.get(2)?,
                        actor: row.get(3)?,
                        session: row.get(4)?,
                    },
                ))
            })?;
            let mut owners = HashMap::new();
            for row in rows {
                let (change, owner) = row?;
                owners.insert(change, owner);
            }
            Ok(owners)
        })
    }

    /// The time charged in `repo` at `now`: each open proposal over its
    /// round, and each agent and the repository over jobs open or finished
    /// at or after `since`.
    pub fn spend(
        &self,
        repo: RepoId,
        now: Timestamp,
        since: Timestamp,
    ) -> Result<SpendRows, DbError> {
        self.with(|conn| {
            let mut proposals = HashMap::new();
            let mut stmt = conn.prepare(&format!("{CHARGED} {PROPOSALS}"))?;
            let rows = stmt.query_map(params![repo, now], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (change, ms) = row?;
                proposals.insert(change, ms);
            }

            let mut agents = HashMap::new();
            let mut stmt = conn.prepare(&format!("{CHARGED} {AGENTS}"))?;
            let rows = stmt.query_map(params![repo, now, since], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<Timestamp>>(2)?,
                ))
            })?;
            for row in rows {
                let (agent, ms, oldest) = row?;
                agents.insert(agent, (ms, oldest));
            }

            let mut stmt = conn.prepare(&format!("{CHARGED} {REPOSITORY}"))?;
            let repository = stmt.query_row(params![repo, now, since], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Timestamp>>(1)?))
            })?;
            Ok(SpendRows {
                proposals,
                agents,
                repository,
            })
        })
    }
}

/// The newest committed `proposed` transition with cause `request`: the
/// actor and session a proposal without a label counts against.
const TRANSITION: &str = "SELECT actor, session_id FROM lifecycle_transitions
     WHERE repo_id = ?1 AND change_id = ?2 AND status = 'committed'
       AND to_state = 'proposed' AND cause = 'request'
     ORDER BY seq DESC LIMIT 1";

/// Each charged job once, with its shares and its time: `elapsed_ms`, and
/// for a running attempt the time since its claim.
const CHARGED: &str = "WITH charged AS (
  SELECT c.job_id, COUNT(*) AS shares, j.state, j.finished_at,
         j.elapsed_ms + CASE WHEN j.state = 'running' AND j.claimed_at IS NOT NULL
                             THEN MAX(0, ?2 - j.claimed_at) ELSE 0 END AS ms
  FROM compute_charges c JOIN jobs j ON j.repo_id = c.repo_id AND j.id = c.job_id
  WHERE c.repo_id = ?1 GROUP BY c.job_id)";

/// Open proposals' rounds, each row's share summed.
const PROPOSALS: &str = "SELECT c.change_id, SUM(k.ms / k.shares) FROM compute_charges c
  JOIN charged k ON k.job_id = c.job_id
  JOIN lifecycle l ON l.repo_id = c.repo_id AND l.change_id = c.change_id AND l.round = c.round
                  AND l.state IN ('proposed', 'queued')
  WHERE c.repo_id = ?1 GROUP BY c.change_id";

/// Agents in the window, each with the oldest `finished_at` it counted.
const AGENTS: &str = "SELECT c.agent, SUM(k.ms / k.shares), MIN(k.finished_at)
  FROM compute_charges c
  JOIN charged k ON k.job_id = c.job_id
  WHERE c.repo_id = ?1 AND c.agent != ''
    AND (k.state IN ('queued', 'running') OR k.finished_at >= ?3) GROUP BY c.agent";

/// The repository in the window, and the oldest `finished_at` it counted.
const REPOSITORY: &str = "SELECT COALESCE(SUM(k.ms), 0), MIN(k.finished_at) FROM charged k
  WHERE k.state IN ('queued', 'running') OR k.finished_at >= ?3";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::jobs::tests::job;
    use crate::db::{JobState, insert_job_in};
    use crate::model::Timestamp;

    const HOUR: i64 = 3_600_000;

    fn repo(db: &Db) -> RepoId {
        let id: RepoId = "00000000000000aa".parse().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO repositories(id, root, jj_repo_path, colocated, registered_at)
                 VALUES (?1, '/r', '/r/.jj/repo', 0, 0)",
                [id],
            )
        })
        .unwrap();
        id
    }

    /// An open proposal of `repo` in round `round`.
    fn proposal(db: &Db, repo: RepoId, change: &str, round: u32) {
        db.with(|conn| {
            conn.execute(
                "INSERT INTO lifecycle(repo_id, change_id, state, round, commit_id, transition_id,
                 proposed_by_agent, updated_at) VALUES (?1, ?2, 'proposed', ?3, 'c', 'trn_x', 'a', 0)",
                params![repo, change, i64::from(round)],
            )
        })
        .unwrap();
    }

    fn insert(db: &Db, row: &crate::db::JobRow) {
        db.in_transaction(|tx| insert_job_in(tx, row)).unwrap();
    }

    #[test]
    fn charges_share_jobs_and_count_the_window() {
        let db = Db::open_in_memory().unwrap();
        let repo = repo(&db);
        let now = Timestamp(1_000 * HOUR);
        let since = Timestamp(now.0 - 24 * HOUR);

        let mut first = job(repo, "job_00000000000000a1", now.0 - 10 * HOUR);
        first.state = JobState::Completed;
        first.elapsed_ms = 60_000;
        first.finished_at = Some(Timestamp(now.0 - HOUR));
        let mut running = job(repo, "job_00000000000000b2", now.0 - 30_000);
        running.state = JobState::Running;
        running.claimed_at = Some(Timestamp(now.0 - 30_000));
        running.attempt = 1;
        let mut old = job(repo, "job_00000000000000c3", now.0 - 30 * HOUR);
        old.state = JobState::Completed;
        old.elapsed_ms = 600_000;
        old.finished_at = Some(Timestamp(now.0 - 25 * HOUR));
        let next = job(repo, "job_00000000000000d4", now.0 - 30_000);
        for row in [&first, &running, &old, &next] {
            insert(&db, row);
        }
        proposal(&db, repo, "a", 1);
        proposal(&db, repo, "b", 1);

        db.charge_job(
            repo,
            &first.id,
            &[
                ("a".to_owned(), 1, "alpha".to_owned()),
                ("b".to_owned(), 1, "beta".to_owned()),
            ],
        )
        .unwrap();
        db.charge_job(
            repo,
            &running.id,
            &[("a".to_owned(), 1, "alpha".to_owned())],
        )
        .unwrap();
        // J3 is charged to A and to a change that is not open: A pays its
        // share, and the other change takes none of the open proposals.
        db.charge_job(
            repo,
            &old.id,
            &[
                ("a".to_owned(), 1, "alpha".to_owned()),
                ("d".to_owned(), 1, "alpha".to_owned()),
            ],
        )
        .unwrap();
        // A round-2 row of A is left out of A's round 1.
        db.charge_job(repo, &next.id, &[("a".to_owned(), 2, "alpha".to_owned())])
            .unwrap();

        let spend = db.spend(repo, now, since).unwrap();
        assert_eq!(spend.proposals.get("a"), Some(&360_000));
        assert_eq!(spend.proposals.get("b"), Some(&30_000));
        assert_eq!(spend.agents.get("alpha").map(|(ms, _)| *ms), Some(60_000));
        assert_eq!(spend.agents.get("beta").map(|(ms, _)| *ms), Some(30_000));
        assert_eq!(
            spend.agents.get("alpha").and_then(|(_, oldest)| *oldest),
            Some(Timestamp(now.0 - HOUR))
        );
        assert_eq!(spend.repository.0, 90_000);
        assert_eq!(spend.repository.1, Some(Timestamp(now.0 - HOUR)));

        // A second write of the same (job, change) row is ignored.
        db.charge_job(repo, &old.id, &[("a".to_owned(), 2, "alpha".to_owned())])
            .unwrap();
        assert_eq!(
            db.spend(repo, now, since).unwrap().proposals.get("a"),
            Some(&360_000)
        );

        // GC's job retention deletes the job's rows too.
        db.delete_finished_jobs(repo, now).unwrap();
        let left: i64 = db
            .with(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM compute_charges WHERE job_id = ?1",
                    [&first.id],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(left, 0);
    }
}
