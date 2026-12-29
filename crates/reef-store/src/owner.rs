//! The ownership fence (ADR 0129 decision 8, G2): one database writes the
//! bucket prefix, and a replica writes only while it has lately seen that
//! database's generation advance.

mod beat;
mod driver;
#[cfg(test)]
mod model;
pub(crate) mod record;

use std::time::Duration;

pub(crate) use beat::renamed;
pub(crate) use driver::{Limits, Owner, Tick, identity, parse_record, record_body};

// How the waits and limits below fit in [`VALIDITY`]. A replica is owner-valid
// until 30 s after the read that dated the last advance, and the next beat
// starts [`BEAT`] later. One peer that stops answering fails that beat within
// 10 s: a step on the lock's session in [`STEP_LIMIT`], the record's PUT and
// its read back in two [`RECORD_LIMIT`]s, a new connection in 10 s. The beat
// after it starts [`RETRY`] later, at 10 + 10 + 6 = 26 s, which leaves it 4 s
// to advance. The lock is free for it: where the server still holds it for the
// session that was given up, the new session ends that one. [`RETRY`] is longer
// than [`POLL`], so that another replica, if there is one, tries for the lock
// in between.

/// How often the holder of the lock advances the generation.
pub(crate) const BEAT: Duration = Duration::from_secs(10);
/// How long the holder waits after a beat that failed: longer than a poll, so
/// that another replica can take the lock meanwhile.
pub(crate) const RETRY: Duration = Duration::from_secs(6);
/// How often a replica reads the generation, and tries for the lock.
pub(crate) const POLL: Duration = Duration::from_secs(5);
/// The one attempt at the record's GET or PUT.
pub(crate) const RECORD_LIMIT: Duration = Duration::from_secs(5);
/// The longest one step on the lock's session may take: past the server's own
/// `statement_timeout` of 5 s, so that a server that answers is heard.
pub(crate) const STEP_LIMIT: Duration = Duration::from_secs(7);
/// The longest one turn of the heartbeat may take, whatever it waits on.
pub(crate) const TURN_LIMIT: Duration = Duration::from_secs(20);
/// The longest one poll may take, which leaves a replica two more polls before
/// it would stop being owner-valid.
pub(crate) const POLL_LIMIT: Duration = Duration::from_secs(10);

/// How long a replica stays owner-valid.
pub(crate) const VALIDITY: Duration = Duration::from_secs(30);

/// When the beat after one that failed within `failed` starts, in seconds
/// after the last advance.
const fn retried_after(failed: Duration) -> u64 {
    BEAT.as_secs() + failed.as_secs() + RETRY.as_secs()
}

const _: () = assert!(RETRY.as_secs() > POLL.as_secs());
const _: () = assert!(STEP_LIMIT.as_secs() < TURN_LIMIT.as_secs());
const _: () = assert!(retried_after(STEP_LIMIT) < VALIDITY.as_secs());
const _: () = assert!(retried_after(RECORD_LIMIT.saturating_mul(2)) < VALIDITY.as_secs());
const _: () = assert!(retried_after(crate::db::CONNECT_TIMEOUT) < VALIDITY.as_secs());

/// What one replica has seen of its database's owner generation. Times are
/// [`Clock::boot_now`](crate::clock::Clock::boot_now)'s.
///
/// An advance is dated to before the PUT that carried it: to the last
/// statement that read the generation before it with no pending pair. The pair
/// is committed before the PUT is sent and cleared only with the advance, so
/// the PUT landed after that statement, however late the advance turns up. A
/// takeover waits 60 s after the record last changed, which is longer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Ownership {
    generation: Option<u64>,
    /// When the last statement that read `generation` with no pending pair
    /// was sent.
    clear_at: Option<Duration>,
    valid_until: Option<Duration>,
}

impl Ownership {
    /// Takes in one read of the generation and the pending pair, made by one
    /// statement sent at `sent`.
    pub(crate) fn observe(&mut self, generation: u64, pending: bool, sent: Duration) {
        if let Some(seen) = self.generation {
            if generation < seen {
                return;
            }
            if generation > seen {
                self.valid_until = self.clear_at.map(|at| at + VALIDITY);
            }
        }
        self.generation = Some(generation);
        if !pending {
            self.clear_at = self.clear_at.max(Some(sent));
        }
    }

    /// Judges a write by what its transaction read, with `before` the highest
    /// generation seen when that statement was sent. A lower generation is a
    /// database that fell behind. A higher one is an observation.
    pub(crate) fn admit(
        &mut self,
        before: Option<u64>,
        generation: u64,
        pending: bool,
        sent: Duration,
        now: Duration,
    ) -> bool {
        if before.is_some_and(|before| generation < before) {
            return false;
        }
        self.observe(generation, pending, sent);
        self.is_valid(now)
    }

    /// The highest generation seen.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.generation
    }

    /// How much longer the replica is owner-valid at `now`; zero when it is
    /// not.
    pub(crate) fn valid_for(&self, now: Duration) -> Duration {
        self.valid_until
            .map_or(Duration::ZERO, |until| until.saturating_sub(now))
    }

    /// Whether the replica may write at `now`.
    pub(crate) fn is_valid(&self, now: Duration) -> bool {
        !self.valid_for(now).is_zero()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_failed_holder_leaves_the_lock_for_longer_than_a_poll() {
        let wait = Tick::Failed.wait(BEAT, RETRY, POLL);
        assert!(
            wait > POLL,
            "no other replica is sure to try within {wait:?}"
        );
    }

    /// A replica that saw generation `generation` with no pending pair by a
    /// statement sent at `sent`.
    fn seen(generation: u64, sent: u64) -> Ownership {
        let mut ownership = Ownership::default();
        ownership.observe(generation, false, at(sent));
        ownership
    }

    #[test]
    fn an_advance_seen_after_a_gap_is_not_owner_valid() {
        // The host sleeps from second 100 to second 700. Heartbeats stopped
        // at 130, and a restored copy took over at 200. The first poll after
        // waking sees 10 become 13.
        let mut ownership = seen(10, 100);
        ownership.observe(13, false, at(700));
        assert!(!ownership.is_valid(at(700)));
    }

    #[test]
    fn an_advance_first_seen_long_after_its_pair_is_not_owner_valid() {
        // Step 4's commit hung: the polls kept seeing the pending pair, and
        // the generation turns up long after the record was written.
        let mut ownership = seen(10, 100);
        for poll in (105..=200).step_by(5) {
            ownership.observe(10, true, at(poll));
        }
        ownership.observe(11, false, at(205));
        assert!(!ownership.is_valid(at(205)));
    }

    #[test]
    fn a_pair_seen_by_two_polls_in_a_row_dates_from_before_it() {
        let mut ownership = seen(10, 100);
        ownership.observe(10, true, at(105));
        ownership.observe(10, true, at(110));
        ownership.observe(11, false, at(115));
        assert!(ownership.is_valid(at(129)));
        assert!(!ownership.is_valid(at(130)));
    }

    #[test]
    fn a_fresh_process_that_starts_while_a_pair_is_pending_gets_nothing_from_it() {
        let mut ownership = Ownership::default();
        ownership.observe(10, true, at(100));
        ownership.observe(11, false, at(105));
        assert!(
            !ownership.is_valid(at(105)),
            "it never saw a time before the pair"
        );
        ownership.observe(12, false, at(115));
        assert!(ownership.is_valid(at(115)));
    }

    /// A replica's least validity left, in milliseconds, at any instant after
    /// it first became valid. Heartbeats start every [`BEAT`], or [`RETRY`]
    /// after one that failed, and hold their pair for `took`. The beat at
    /// `from` and every one started in the `outage` after it commit their
    /// pair and go no further. The replica polls every [`POLL`] from `phase`.
    fn least_left(phase: u64, took: u64, outage: u64) -> u64 {
        const FROM: u64 = 50_000;
        let millis = |duration: Duration| u64::try_from(duration.as_millis()).expect("short");
        // When each generation arrived and each pair was committed.
        let (mut advances, mut pairs) = (Vec::new(), Vec::new());
        let (mut start, mut pending_since) = (0, None);
        while start < 200_000 {
            let since = *pending_since.get_or_insert(start);
            if outage > 0 && (FROM..FROM + outage).contains(&start) {
                start += took + millis(RETRY);
                continue;
            }
            pairs.push((since, start + took));
            advances.push(start + took);
            pending_since = None;
            start += millis(BEAT);
        }
        let mut ownership = Ownership::default();
        let mut least = u64::MAX;
        for now in 0..150_000 {
            if now % millis(POLL) == phase {
                let generation = advances.iter().filter(|at| **at <= now).count() as u64;
                let pending = pairs.iter().any(|(from, to)| (*from..*to).contains(&now));
                ownership.observe(generation, pending, Duration::from_millis(now));
            }
            let left = millis(ownership.valid_for(Duration::from_millis(now)));
            if left > 0 || least != u64::MAX {
                least = least.min(left);
            }
        }
        least
    }

    /// The least over every phase of the poll.
    fn least_over_phases(took: u64, outage: u64) -> u64 {
        (0..5_000)
            .step_by(50)
            .map(|phase| least_left(phase, took, outage))
            .min()
            .expect("some phase")
    }

    #[test]
    fn beats_and_polls_on_time_keep_a_replica_valid() {
        for took in [20, 500, 2_000, 4_900] {
            let least = least_over_phases(took, 0);
            assert!(
                least >= 10_000 - took,
                "a beat of {took} ms left {least} ms"
            );
        }
    }

    #[test]
    fn a_few_seconds_of_failed_beats_do_not_lapse_a_replica() {
        for took in [20, 500, 2_000] {
            for outage in [1, 3_000, 6_000, 9_000, 12_000, 15_000] {
                let least = least_over_phases(took, outage);
                if outage <= 6_000 {
                    assert!(least > 0, "beats of {took} ms, {outage} ms of failures");
                }
            }
        }
    }
}
