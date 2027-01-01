//! The lease (ADR 0129 decision 8): what a replica has heard from the bucket
//! about who owns it. Nothing read from Postgres gives or extends one.

use std::time::Duration;

use super::record::{Here, OwnerRecord, Row};

/// How long a lease lasts from when the GET that gave it was sent.
pub(crate) const LEASE: Duration = Duration::from_secs(30);

/// The record a request acts under, taken before its first statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Held(OwnerRecord);

impl Held {
    /// [`OwnerRecord::covered_by`].
    pub(crate) fn covers(&self, row: &Row) -> bool {
        self.0.covered_by(row)
    }
}

/// An answer to a GET, and when the GET was sent.
struct Heard {
    record: Option<OwnerRecord>,
    sent: Duration,
}

/// What the bucket last answered. Times are
/// [`Clock::boot_now`](crate::clock::Clock::boot_now)'s.
#[derive(Default)]
pub(crate) struct Lease {
    heard: Option<Heard>,
    /// When the GET was sent that first answered the record as it is now.
    changed: Duration,
}

impl Lease {
    /// Takes in the answer to a GET sent at `sent`, unless the answer to a
    /// later one has been heard, and says whether it did. `None` is no record,
    /// which ends the lease.
    /// The order is of sending, not of generations: an operator may restore
    /// `meta/owner`, and a replica must not then refuse it for good.
    pub(crate) fn hear(&mut self, record: Option<OwnerRecord>, sent: Duration) -> bool {
        if self.heard.as_ref().is_some_and(|last| sent < last.sent) {
            return false;
        }
        if self.heard.as_ref().is_none_or(|last| last.record != record) {
            self.changed = sent;
        }
        self.heard = Some(Heard { record, sent });
        true
    }

    /// The record, where it names `here` and its GET was sent less than
    /// [`LEASE`] ago.
    pub(crate) fn held(&self, here: &Here, now: Duration) -> Option<Held> {
        let heard = self.heard.as_ref()?;
        let record = heard.record.as_ref()?;
        (record.names(here) && now < heard.sent + LEASE).then(|| Held(record.clone()))
    }

    /// Whether what `held` allowed is still allowed: the same owner, on a lease
    /// that runs.
    pub(crate) fn still(&self, held: &Held, here: &Here, now: Duration) -> bool {
        self.held(here, now)
            .is_some_and(|current| current.0.owner_id == held.0.owner_id)
    }

    /// The generation of the last record heard, however long ago, where it
    /// names `here`.
    pub(crate) fn generation(&self, here: &Here) -> Option<u64> {
        let record = self.heard.as_ref()?.record.as_ref()?;
        record.names(here).then_some(record.generation)
    }

    /// How much longer the lease of `here` runs; zero when it has none.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the collector (PR 6) is its first caller")
    )]
    pub(crate) fn left(&self, here: &Here, now: Duration) -> Duration {
        let names_it = |heard: &&Heard| {
            heard
                .record
                .as_ref()
                .is_some_and(|record| record.names(here))
        };
        self.heard
            .as_ref()
            .filter(names_it)
            .map_or(Duration::ZERO, |heard| {
                (heard.sent + LEASE).saturating_sub(now)
            })
    }

    /// How long the record has not changed; zero before the first answer.
    pub(crate) fn unchanged(&self, now: Duration) -> Duration {
        self.heard
            .as_ref()
            .map_or(Duration::ZERO, |_| now.saturating_sub(self.changed))
    }
}

#[cfg(test)]
impl Lease {
    /// The last answer heard and when its GET was sent, which the model keeps.
    pub(super) fn heard(&self) -> Option<(Option<&OwnerRecord>, Duration)> {
        self.heard
            .as_ref()
            .map(|heard| (heard.record.as_ref(), heard.sent))
    }
}

#[cfg(test)]
mod tests {
    use super::super::record::{DbIdentity, Id};
    use super::*;

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn id(byte: u8) -> Id {
        Id([byte; 16])
    }

    fn identity() -> DbIdentity {
        DbIdentity {
            system_identifier: 7,
            database_oid: 16384,
            instance: "db.internal:5432/reef".to_owned(),
        }
    }

    fn here() -> Here {
        Here {
            identity: identity(),
            home: "files.internal/reef/".to_owned(),
        }
    }

    fn record(generation: u64) -> OwnerRecord {
        OwnerRecord {
            store_id: id(10),
            owner_id: id(11),
            generation,
            write_id: id(1),
            identity: identity(),
            home: Some(here().home),
            heartbeat_ms: 0,
        }
    }

    fn heard(record: OwnerRecord, sent: u64) -> Lease {
        let mut lease = Lease::default();
        lease.hear(Some(record), at(sent));
        lease
    }

    #[test]
    fn a_lease_runs_from_when_its_get_was_sent() {
        // However late the answer came, the lease is of the GET sent at 100.
        let lease = heard(record(5), 100);
        let held = lease.held(&here(), at(129)).expect("a lease");
        assert!(lease.still(&held, &here(), at(129)));
        assert!(!lease.still(&held, &here(), at(130)));
        assert_eq!(lease.left(&here(), at(129)), at(1));
        assert!(lease.held(&here(), at(130)).is_none());
        assert_eq!(lease.left(&here(), at(130)), Duration::ZERO);
    }

    #[test]
    fn an_older_answer_changes_nothing() {
        let mut lease = heard(record(5), 100);
        let held = lease.held(&here(), at(100)).expect("a lease");
        lease.hear(None, at(99));
        assert!(lease.still(&held, &here(), at(101)));
        // Sent later, a record with a lower generation is heard all the same.
        lease.hear(Some(record(3)), at(101));
        assert_eq!(lease.held(&here(), at(101)), Some(Held(record(3))));
    }

    #[test]
    fn a_missing_record_ends_it() {
        let mut lease = heard(record(5), 100);
        let held = lease.held(&here(), at(100)).expect("a lease");
        lease.hear(None, at(101));
        assert!(lease.held(&here(), at(101)).is_none());
        assert!(!lease.still(&held, &here(), at(101)));
        assert_eq!(lease.left(&here(), at(101)), Duration::ZERO);
    }

    #[test]
    fn another_identity_gives_none() {
        // A restored copy: the same owner, another database.
        let mut copy = record(5);
        copy.identity.database_oid += 1;
        let lease = heard(copy, 100);
        assert!(lease.held(&here(), at(100)).is_none());
        assert_eq!(lease.left(&here(), at(100)), Duration::ZERO);
    }

    #[test]
    fn a_record_of_another_bucket_gives_none() {
        let mut copied = record(5);
        copied.home = Some("files.internal/copy/".to_owned());
        assert!(heard(copied, 100).held(&here(), at(100)).is_none());
        // One an older build wrote names no bucket.
        let mut older = record(5);
        older.home = None;
        assert!(heard(older, 100).held(&here(), at(100)).is_some());
    }

    #[test]
    fn a_lease_of_another_owner_ends_what_was_held() {
        let mut lease = heard(record(5), 100);
        let held = lease.held(&here(), at(100)).expect("a lease");
        let mut taken = record(6);
        taken.owner_id = id(12);
        lease.hear(Some(taken), at(105));
        assert!(!lease.still(&held, &here(), at(105)));
    }

    #[test]
    fn how_long_the_record_has_not_changed() {
        assert_eq!(Lease::default().unchanged(at(100)), Duration::ZERO);
        let mut lease = heard(record(5), 100);
        lease.hear(Some(record(5)), at(125));
        assert_eq!(lease.unchanged(at(130)), at(30));
        lease.hear(Some(record(6)), at(135));
        assert_eq!(lease.unchanged(at(136)), at(1));
    }

    #[test]
    fn a_row_covers_a_record_it_is_no_older_than() {
        let held = Held(record(5));
        let row = |generation, write_id| Row {
            store_id: id(10),
            owner_id: id(11),
            generation,
            write_id,
            system_identifier: 7,
            database_oid: 16384,
        };
        for (covers, case, row) in [
            (
                false,
                "another database",
                Row {
                    database_oid: 16385,
                    ..row(6, id(2))
                },
            ),
            (
                false,
                "another cluster",
                Row {
                    system_identifier: 8,
                    ..row(6, id(2))
                },
            ),
            (false, "lower", row(4, id(1))),
            (false, "equal, another write", row(5, id(2))),
            (true, "equal", row(5, id(1))),
            (true, "higher", row(6, id(2))),
            (
                false,
                "another owner",
                Row {
                    owner_id: id(12),
                    ..row(6, id(2))
                },
            ),
            (
                false,
                "another store",
                Row {
                    store_id: id(13),
                    ..row(6, id(2))
                },
            ),
        ] {
            assert_eq!(held.covers(&row), covers, "{case}");
        }
    }
}
