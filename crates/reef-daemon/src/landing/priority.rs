//! Priority in the landing path (R3.21, ADR 0096): why a person waits on a
//! landing or a proposal, what a change's priority is, how age raises it,
//! and how the queue and the executor's jobs order by it.
//!
//! The policy computes a change's base priority with each judgment
//! (`reef_policy::PriorityDecision`); the gate and formation store it on the
//! landing row, and the queue reads it back with [`Priority::of_row`] plus
//! [`effective`]. Nothing here admits or blocks a change.

use reef_api::v1;
use reef_policy::PriorityDecision;

use crate::db::landings::{LandingRow, StoredLanding};
use crate::model::Timestamp;

/// Why a person waits on a landing or a proposal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Waiting {
    /// A person asked to land it.
    pub(crate) request: bool,
    /// A person proposed it.
    pub(crate) proposal: bool,
    /// A person signed it off.
    pub(crate) signoff: bool,
}

impl Waiting {
    /// Whether a person waits on it at all.
    pub(crate) fn human(self) -> bool {
        self.request || self.proposal || self.signoff
    }

    /// Its `waiting` column: the reasons in order, comma-separated.
    pub(crate) fn column(self) -> String {
        self.words().join(",")
    }

    /// The reasons `text`, a `waiting` column, names; unknown words are
    /// ignored.
    pub(crate) fn parse(text: &str) -> Self {
        let mut waiting = Self::default();
        for word in text.split(',') {
            match word {
                "request" => waiting.request = true,
                "proposal" => waiting.proposal = true,
                "signoff" => waiting.signoff = true,
                _ => {}
            }
        }
        waiting
    }

    /// The reasons, in the protocol's order.
    pub(crate) fn reasons(self) -> Vec<v1::WaitingReason> {
        let mut reasons = Vec::new();
        if self.request {
            reasons.push(v1::WaitingReason::Request);
        }
        if self.proposal {
            reasons.push(v1::WaitingReason::Proposal);
        }
        if self.signoff {
            reasons.push(v1::WaitingReason::Signoff);
        }
        reasons
    }

    /// The reasons as the words `column` and `parse` use.
    pub(crate) fn words(self) -> Vec<&'static str> {
        let mut words = Vec::new();
        if self.request {
            words.push("request");
        }
        if self.proposal {
            words.push("proposal");
        }
        if self.signoff {
            words.push("signoff");
        }
        words
    }
}

/// What a landing's last judgment found, and why a person waits on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Priority {
    /// The `[[priority.rule]]` adds, clamped to ±1,000.
    pub(crate) add: i64,
    /// The policy's `[priority] human`.
    pub(crate) human: i64,
    /// The rules that matched, by index.
    pub(crate) rules: Vec<u32>,
    /// Why a person waits.
    pub(crate) waiting: Waiting,
}

impl Default for Priority {
    fn default() -> Self {
        Self {
            add: 0,
            human: reef_policy::DEFAULT_HUMAN_PRIORITY,
            rules: Vec::new(),
            waiting: Waiting::default(),
        }
    }
}

impl Priority {
    /// The priority before age: what the rules add, plus what a person's
    /// wait adds, clamped to ±1,000.
    pub(crate) fn base(&self) -> i64 {
        let base = self.add + if self.waiting.human() { self.human } else { 0 };
        base.clamp(*reef_policy::PRIORITY.start(), *reef_policy::PRIORITY.end())
    }

    /// The priority a landing row's columns record.
    pub(crate) fn of_row(row: &LandingRow) -> Self {
        Self {
            add: row.priority_add,
            human: row.priority_human,
            rules: row.priority_rules.clone(),
            waiting: Waiting::parse(&row.waiting),
        }
    }

    /// Writes it to `row`'s columns.
    pub(crate) fn record(&self, row: &mut LandingRow) {
        row.priority_add = self.add;
        row.priority_human = self.human;
        row.priority_rules.clone_from(&self.rules);
        self.waiting.column().clone_into(&mut row.waiting);
    }

    /// What the policy decided, with why a person waits.
    pub(crate) fn from_decision(decision: &PriorityDecision, waiting: Waiting) -> Self {
        Self {
            add: decision.add,
            human: decision.human,
            rules: decision.rules.clone(),
            waiting,
        }
    }
}

/// The most points age adds, and the most minutes a landing's age counts.
pub(crate) const MAX_AGE: i64 = 1_000;

/// `base` plus one point for each whole minute `since` is old, at most
/// [`MAX_AGE`].
pub(crate) fn effective(base: i64, since: Timestamp, now: Timestamp) -> i64 {
    let minutes = now.0.saturating_sub(since.0) / 60_000;
    base + minutes.clamp(0, MAX_AGE)
}

/// `landing`'s effective priority at `now`: its base plus its age. This is
/// the one number `queue_key`, `Landing.effective_priority` and the queue's
/// cursor report, so they cannot disagree.
pub(crate) fn effective_of(landing: &StoredLanding, now: Timestamp) -> i64 {
    effective(
        Priority::of_row(&landing.row).base(),
        landing.row.created_at,
        now,
    )
}

/// What the worker orders queued landings by at `now`: highest effective
/// priority, then oldest, then id. `order`, `ListLandings`' `queue_order`
/// and its cursor all use it.
pub(crate) fn queue_key(
    landing: &StoredLanding,
    now: Timestamp,
) -> (std::cmp::Reverse<i64>, Timestamp, String) {
    (
        std::cmp::Reverse(effective_of(landing, now)),
        landing.row.created_at,
        landing.row.id.clone(),
    )
}

/// Orders queued landings for the worker: highest effective priority
/// first, then oldest, then id.
pub(crate) fn order(landings: &mut [StoredLanding], now: Timestamp) {
    landings.sort_by_cached_key(|landing| queue_key(landing, now));
}

/// What an executor job is for: a proposal's check or a batch's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// A proposal's own checks, the automatic service's.
    Proposal = 0,
    /// A landing batch's checks.
    Batch = 1,
}

/// The base of every landing job's priority.
pub(crate) const JOB_BASE: i32 = 4_000;

/// A landing job's priority: `JOB_BASE` plus twice the effective priority,
/// plus the stage, so at equal priority a batch's job is claimed first.
pub(crate) fn job_priority(effective: i64, stage: Stage) -> i32 {
    let offset = match stage {
        Stage::Proposal => 0,
        Stage::Batch => 1,
    };
    let priority = i64::from(JOB_BASE) + 2 * effective + offset;
    i32::try_from(priority).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RepoId;

    fn landing(id: &str, add: i64, human: bool, created: Timestamp) -> StoredLanding {
        let waiting = if human { "request" } else { "" };
        StoredLanding {
            row: LandingRow {
                repo_id: RepoId::generate(),
                id: id.to_owned(),
                destination: "main".to_owned(),
                destination_before: None,
                destination_after: None,
                outcome: "queued".to_owned(),
                reason: None,
                message: None,
                policy_commit: None,
                policy_blob: None,
                policy_sha256: None,
                attempts: 1,
                enqueue_operation_id: None,
                operation_id: None,
                operation_collected: false,
                agent: None,
                actor: None,
                identity_name: None,
                remote_token: None,
                remote_token_name: None,
                web_session: None,
                created_at: created,
                finished_at: None,
                batch_id: None,
                history: None,
                pushed_at: None,
                push_operation_id: None,
                stack: None,
                stack_position: None,
                automatic_key: None,
                priority_add: add,
                priority_human: reef_policy::DEFAULT_HUMAN_PRIORITY,
                waiting: waiting.to_owned(),
                priority_rules: Vec::new(),
            },
            changes: Vec::new(),
            pinned: Vec::new(),
        }
    }

    // Test 6.
    #[test]
    fn waiting_round_trips() {
        for bits in 0..8 {
            let waiting = Waiting {
                request: bits & 1 != 0,
                proposal: bits & 2 != 0,
                signoff: bits & 4 != 0,
            };
            assert_eq!(Waiting::parse(&waiting.column()), waiting);
            assert_eq!(waiting.words().len(), waiting.reasons().len());
        }
        assert_eq!(
            Waiting::parse("signoff,request").column(),
            "request,signoff"
        );
        assert_eq!(
            Waiting::parse("request,unknown,signoff"),
            Waiting {
                request: true,
                proposal: false,
                signoff: true,
            }
        );
    }

    // Test 7.
    #[test]
    fn age_adds_a_point_a_minute_up_to_the_cap() {
        let queued = Timestamp(0);
        assert_eq!(effective(0, queued, Timestamp(59_000)), 0);
        assert_eq!(effective(0, queued, Timestamp(60_000)), 1);
        assert_eq!(effective(0, queued, Timestamp(2_000 * 60_000)), MAX_AGE);
        assert_eq!(effective(-5, queued, Timestamp(60_000)), -4);
    }

    // Test 8.
    #[test]
    fn a_person_goes_first_then_age() {
        let now = Timestamp(1_000 * 60_000);
        let minute = 60_000;
        let mut landings = vec![
            landing("agent-10", 0, false, Timestamp(now.0 - 10 * minute)),
            landing("person-new", 0, true, now),
            landing("agent-new", 0, false, now),
            landing("agent-150", 0, false, Timestamp(now.0 - 150 * minute)),
        ];
        order(&mut landings, now);
        let ids: Vec<&str> = landings
            .iter()
            .map(|landing| landing.row.id.as_str())
            .collect();
        assert_eq!(ids, ["agent-150", "person-new", "agent-10", "agent-new"]);

        // At the same effective priority and age, the older row wins, then
        // the id.
        let at = Timestamp(now.0 - 2 * minute);
        let mut tied = vec![
            landing("b", 0, true, at),
            landing("a", 0, true, at),
            landing("older", 0, true, Timestamp(at.0 - minute)),
        ];
        order(&mut tied, now);
        let ids: Vec<&str> = tied.iter().map(|landing| landing.row.id.as_str()).collect();
        assert_eq!(ids, ["older", "a", "b"]);
    }

    // R3.34 review: one effective priority, reported three ways.
    #[test]
    fn effective_of_is_the_key_and_the_message() {
        let now = Timestamp(1_000 * 60_000);
        let row = landing(
            "lnd_0000000000000001",
            0,
            true,
            Timestamp(now.0 - 5 * 60_000),
        );
        assert_eq!(effective_of(&row, now), 105);
        assert_eq!(
            std::cmp::Reverse(effective_of(&row, now)),
            queue_key(&row, now).0
        );

        let message = crate::landing::messages::landing_message(&row, false, now);
        assert_eq!(message.effective_priority, Some(105));
        assert_eq!(
            i64::from(message.effective_priority.unwrap_or_default()),
            effective_of(&row, now)
        );
    }

    // Test 1.
    #[test]
    fn queue_key_is_the_order() {
        let now = Timestamp(1_000 * 60_000);
        let minute = 60_000;
        let mut landings = [
            landing("agent-10", 0, false, Timestamp(now.0 - 10 * minute)),
            landing("person-new", 0, true, now),
            landing("agent-new", 0, false, now),
            landing("agent-150", 0, false, Timestamp(now.0 - 150 * minute)),
        ];
        landings.sort_by_cached_key(|landing| queue_key(landing, now));
        let ids: Vec<&str> = landings
            .iter()
            .map(|landing| landing.row.id.as_str())
            .collect();
        assert_eq!(ids, ["agent-150", "person-new", "agent-10", "agent-new"]);

        let at = Timestamp(now.0 - 2 * minute);
        let mut tied = [
            landing("b", 0, true, at),
            landing("a", 0, true, at),
            landing("older", 0, true, Timestamp(at.0 - minute)),
        ];
        tied.sort_by_cached_key(|landing| queue_key(landing, now));
        let ids: Vec<&str> = tied.iter().map(|landing| landing.row.id.as_str()).collect();
        assert_eq!(ids, ["older", "a", "b"]);
    }

    // Test 9.
    #[test]
    fn job_priority_ranks_priority_then_stage() {
        assert!(job_priority(100, Stage::Batch) > job_priority(100, Stage::Proposal));
        assert!(job_priority(101, Stage::Proposal) > job_priority(100, Stage::Batch));
        assert!(job_priority(-1_000, Stage::Proposal) > 0);
    }
}
