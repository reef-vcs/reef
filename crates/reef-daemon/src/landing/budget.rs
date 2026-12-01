//! Compute budgets (R3.20, ADR 0103): whom the landing service's jobs are
//! charged to, what each proposal, agent and the repository have spent, and
//! what a settled cap reads as.
//!
//! Time is the daemon's own measure: a job's `elapsed_ms`, and a running
//! attempt's time since its claim on the queue's clock. The budget never
//! reads the executor's reported `usage` (S-332).

use std::collections::HashMap;
use std::time::Duration;

use reef_lib::error::ErrorChain;

use crate::daemon::AppState;
use crate::db::{Db, DbError, Owner, SpendRows};
use crate::model::{RepoId, Timestamp, duration_millis};

/// How far back the agent and repository caps count.
pub(crate) const WINDOW: Duration = Duration::from_hours(24);

/// The agent a proposal's jobs count against (R3.20): its label, else
/// `session:<id>` for an agent's proposal, else empty for a person's.
pub(crate) fn agent_of(owner: &Owner) -> String {
    match owner.label.as_deref() {
        Some(label) if !label.is_empty() => label.to_owned(),
        _ if owner.actor.as_deref() == Some("agent") => owner
            .session
            .as_deref()
            .filter(|session| !session.is_empty())
            .map_or_else(String::new, |session| format!("session:{session}")),
        _ => String::new(),
    }
}

/// Records that `job_id` was asked for each of `changes`, under each
/// proposal's round and agent: every row in one transaction, so a job's
/// shares are all written or none, and its time is never divided by a
/// prefix of them. A failure is logged and never fails the submit.
pub(crate) fn charge(state: &AppState, repo: RepoId, job_id: &str, changes: &[String]) {
    let mut rows: Vec<(String, u32, String)> = Vec::with_capacity(changes.len());
    for change in changes {
        match state.db.proposal_owner(repo, change) {
            Ok(Some(owner)) => rows.push((change.clone(), owner.round, agent_of(&owner))),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(repo = %repo, job_id, error = %ErrorChain(&error), "cannot record whose job it is; its time is not charged");
            }
        }
    }
    if rows.is_empty() {
        return;
    }
    if let Err(error) = state.db.charge_job(repo, job_id, &rows) {
        tracing::warn!(repo = %repo, job_id, error = %ErrorChain(&error), "cannot record whose job it is; its time is not charged");
    }
}

/// What a repository has spent at one instant (R3.20).
pub(crate) struct Spend {
    rows: SpendRows,
    owners: HashMap<String, Owner>,
}

impl Spend {
    /// Reads the repository's charges at the queue's clock.
    pub(crate) fn read(state: &AppState, repo: RepoId) -> Result<Spend, DbError> {
        Self::at(&state.db, state.executor.now(), repo)
    }

    /// Reads the repository's charges at `now`.
    fn at(db: &Db, now: Timestamp, repo: RepoId) -> Result<Spend, DbError> {
        let since = Timestamp(now.0.saturating_sub(duration_millis(WINDOW)));
        Ok(Spend {
            rows: db.spend(repo, now, since)?,
            owners: db.open_owners(repo)?,
        })
    }

    /// The `budget` input for `change`: its own round and agent, and the
    /// repository's window. Zeros and an empty agent for a change that is
    /// not open.
    pub(crate) fn input(&self, change: &str) -> reef_policy::Budget {
        let agent = self.owners.get(change).map_or_else(String::new, agent_of);
        let agent_ms = if agent.is_empty() {
            0
        } else {
            self.rows.agents.get(&agent).map_or(0, |(ms, _)| *ms)
        };
        reef_policy::Budget {
            measured: true,
            proposal_ms: self.rows.proposals.get(change).copied().unwrap_or(0),
            agent,
            agent_ms,
            repository_ms: self.rows.repository.0,
        }
    }

    /// When the spent windowed caps reopen: the latest, over the spent
    /// agent and repository caps, of the oldest job they counted leaving
    /// the window. `None` when the proposal cap is spent (a person must
    /// raise it) or nothing windowed is spent.
    pub(crate) fn reopens_at(
        &self,
        caps: &reef_policy::Budgets,
        change: &str,
    ) -> Option<Timestamp> {
        let input = self.input(change);
        let spent = caps.spent(&input);
        if spent.contains(&reef_policy::Cap::Proposal) {
            return None;
        }
        let mut reopen: Option<Timestamp> = None;
        let mut consider = |oldest: Option<Timestamp>| {
            if let Some(oldest) = oldest {
                let at = Timestamp(oldest.0.saturating_add(duration_millis(WINDOW)));
                reopen = Some(reopen.map_or(at, |reopen| reopen.max(at)));
            }
        };
        if spent.contains(&reef_policy::Cap::Agent)
            && let Some((_, oldest)) = self.rows.agents.get(&input.agent)
        {
            consider(*oldest);
        }
        if spent.contains(&reef_policy::Cap::Repository) {
            consider(self.rows.repository.1);
        }
        reopen
    }

    /// What the queue's key says about `change`: `budget -` without caps,
    /// else which caps are spent, and the three figures, in whole minutes,
    /// when the policy reads `budget`, with caps or without.
    pub(crate) fn key_line(
        &self,
        caps: Option<&reef_policy::Budgets>,
        reads: bool,
        change: &str,
    ) -> String {
        let input = self.input(change);
        let mut line = match caps {
            None => "budget -".to_owned(),
            Some(caps) => {
                let spent = caps.spent(&input);
                let marks: String = reef_policy::Cap::ALL
                    .iter()
                    .map(|cap| if spent.contains(cap) { '1' } else { '0' })
                    .collect();
                format!("budget {marks}")
            }
        };
        if reads {
            // In whole minutes, the smallest cap: a running job moves the
            // figures on every pass, and each move would re-judge every
            // member. A rule whose threshold falls inside a minute can wait
            // for the hourly refresh once the figures stop moving; the gate
            // itself always measures.
            use std::fmt::Write as _;
            let minutes = |ms: i64| ms / 60_000;
            let _ = write!(
                line,
                " {} {} {}",
                minutes(input.proposal_ms),
                minutes(input.agent_ms),
                minutes(input.repository_ms)
            );
        }
        line
    }
}

/// Whether `policy` has `[budgets]` or an expression that reads `budget`:
/// the gate measures the input only then, so a repository whose policy does
/// not use budgets pays no read per judgment and never fails on one.
pub(crate) fn applies(state: &AppState, policy: Option<&[u8]>) -> bool {
    policy.is_some_and(|bytes| match &*state.policy.load(bytes) {
        crate::policy::Loaded::Policy(policy) => {
            policy.budgets().is_some() || policy.reads_budget()
        }
        crate::policy::Loaded::Invalid(_) => false,
    })
}

/// `change`'s `budget` input, measured now.
pub(crate) fn measure(
    state: &AppState,
    repo: RepoId,
    change: &str,
) -> Result<reef_policy::Budget, DbError> {
    Ok(Spend::read(state, repo)?.input(change))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(label: Option<&str>, actor: Option<&str>, session: Option<&str>) -> Owner {
        Owner {
            round: 1,
            label: label.map(str::to_owned),
            actor: actor.map(str::to_owned),
            session: session.map(str::to_owned),
        }
    }

    fn spend(proposal_ms: i64, repository_ms: i64) -> Spend {
        let mut proposals = HashMap::new();
        proposals.insert("a".to_owned(), proposal_ms);
        Spend {
            rows: SpendRows {
                proposals,
                agents: HashMap::new(),
                repository: (repository_ms, None),
            },
            owners: HashMap::new(),
        }
    }

    #[test]
    fn the_agent_a_proposal_counts_against() {
        assert_eq!(
            agent_of(&owner(Some("alpha"), None, None)),
            "alpha".to_owned()
        );
        assert_eq!(
            agent_of(&owner(None, Some("agent"), Some("ses_1"))),
            "session:ses_1".to_owned()
        );
        assert_eq!(agent_of(&owner(None, Some("human"), None)), String::new());
        assert_eq!(
            agent_of(&owner(Some(""), Some("human"), None)),
            String::new()
        );

        let caps = reef_policy::Budgets {
            proposal: Some(Duration::from_hours(1)),
            agent: None,
            repository: None,
            presence: reef_policy::Presence::None,
        };
        let reading = spend(3_600_000, 0);
        assert_eq!(reading.key_line(None, false, "a"), "budget -");
        assert_eq!(reading.key_line(Some(&caps), false, "a"), "budget 100");
        assert_eq!(
            reading.key_line(Some(&caps), true, "a"),
            "budget 100 60 0 0"
        );
        assert_eq!(reading.key_line(None, true, "a"), "budget - 60 0 0");
        assert_eq!(reading.reopens_at(&caps, "a"), None);
    }

    /// R3.20's performance check: `Spend::read`'s statements at 20,000
    /// charged jobs and 200 open proposals, in an in-memory database.
    /// `cargo nextest run -p reef-daemon --lib --run-ignored all
    /// spend_read_with_20_000_jobs --nocapture`.
    #[test]
    #[ignore = "a measurement, not an assertion; see R3.20's performance expectations"]
    fn spend_read_with_20_000_jobs() {
        use crate::db::{JobState, insert_job_in, jobs::tests::job};

        let db = Db::open_in_memory().unwrap();
        let repo: RepoId = "00000000000000aa".parse().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO repositories(id, root, jj_repo_path, colocated, registered_at)
                 VALUES (?1, '/r', '/r/.jj/repo', 0, 0)",
                [repo],
            )
        })
        .unwrap();
        let now = Timestamp(1_000 * 3_600_000);
        let changes: Vec<String> = (0..200).map(|index| format!("c{index:03}")).collect();
        for change in &changes {
            db.with(|conn| {
                conn.execute(
                    "INSERT INTO lifecycle(repo_id, change_id, state, round, commit_id,
                     transition_id, proposed_by_agent, updated_at)
                     VALUES (?1, ?2, 'proposed', 1, 'c', 'trn_x', 'alpha', 0)",
                    rusqlite::params![repo, change],
                )
            })
            .unwrap();
        }
        db.in_transaction(|tx| {
            for index in 0..20_000 {
                let mut row = job(repo, &format!("job_{index:016x}"), now.0 - 60_000);
                row.state = JobState::Completed;
                row.elapsed_ms = 60_000;
                row.finished_at = Some(Timestamp(now.0 - 60_000));
                insert_job_in(tx, &row)?;
                let change = &changes[index % changes.len()];
                tx.execute(
                    "INSERT INTO compute_charges(repo_id, job_id, change_id, round, agent)
                     VALUES (?1, ?2, ?3, 1, 'alpha')",
                    rusqlite::params![repo, row.id, change],
                )?;
            }
            Ok(())
        })
        .unwrap();

        let started = std::time::Instant::now();
        let reading = Spend::at(&db, now, repo).unwrap();
        let took = started.elapsed();
        assert_eq!(reading.input("c000").proposal_ms, 100 * 60_000);
        assert_eq!(reading.input("c000").repository_ms, 20_000 * 60_000);
        println!(
            "Spend::read with 20,000 charged jobs and 200 open proposals: {:.2} ms",
            took.as_secs_f64() * 1_000.0
        );
    }
}
