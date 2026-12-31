//! One heartbeat, as a step function that does no I/O (ADR 0129 decision 8):
//! it asks for a read or a write and is told the answer. The driver runs it
//! against Postgres and the bucket, and the model in `owner/model.rs` runs it
//! against interleavings of two sessions and two servers.
//!
//! It commits the next generation and a fresh `write_id` to the row, and once
//! that commit is acknowledged PUTs the same two over the record it read. A row
//! one ahead of the record is a PUT that has not landed: the same pair is
//! committed again, on this server, and sent again. A row further ahead has
//! the generation after its own committed and sent.

use super::record::{DbIdentity, Here, Id, OwnerRecord, Row};

/// The record as read, with the `ETag` an `If-Match` PUT needs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Found {
    pub(crate) record: OwnerRecord,
    pub(crate) etag: String,
}

/// What the beat needs done next.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Ask {
    /// GET `meta/owner`.
    ReadRecord,
    /// Read [`Row`] in one statement.
    ReadRow,
    /// Commit `record`'s generation and `write_id`, where the row is still
    /// `from`. It is sent when the two are the row's already: its
    /// acknowledgement is what counts.
    Commit { from: Row, record: OwnerRecord },
    /// PUT `record` with `If-Match: etag`, and recognize its own `write_id`
    /// after a 412 or a lost answer. Asked only after [`Ask::Commit`] was
    /// acknowledged.
    Put { record: OwnerRecord, etag: String },
    /// The beat is over.
    Done(Outcome),
}

/// The answer to an [`Ask`]. A request that failed ends the beat instead,
/// and the next one starts again from the record and the row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Answer {
    Record(Option<Found>),
    Row(Row),
    /// Whether the commit found the row as it was read.
    Committed(bool),
    /// Whether the record holds this beat's write; false when another
    /// writer's is there.
    Put(bool),
}

/// How a beat ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Outcome {
    /// The record holds the next generation.
    Advanced,
    /// The record does not name this database, or this server's row lacks the
    /// record's commit.
    NotOwner,
    /// Something moved underneath.
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum State {
    Record,
    Row { found: Option<Found> },
    Commit { record: OwnerRecord, etag: String },
    Put,
    Done,
}

/// Whether `record` names the database that `row` and `identity` are of.
fn names(record: &OwnerRecord, row: &Row, identity: &DbIdentity) -> bool {
    record.store_id == row.store_id
        && record.owner_id == row.owner_id
        && record.identity == *identity
        && row.is_of(identity)
}

/// Whether `record` names this database, but under another
/// `ownership.instance`.
pub(crate) fn renamed(record: &OwnerRecord, row: &Row, identity: &DbIdentity) -> bool {
    let as_recorded = DbIdentity {
        instance: record.identity.instance.clone(),
        ..identity.clone()
    };
    record.identity.instance != identity.instance && names(record, row, &as_recorded)
}

/// One beat in progress.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Beat {
    here: Here,
    /// The `write_id` of a new generation.
    fresh: Id,
    now_ms: i64,
    state: State,
}

impl Beat {
    /// A beat, and its first ask.
    pub(crate) fn start(here: Here, fresh: Id, now_ms: i64) -> (Self, Ask) {
        let beat = Self {
            here,
            fresh,
            now_ms,
            state: State::Record,
        };
        (beat, Ask::ReadRecord)
    }

    /// The next ask, given the answer to the last. An answer that does not
    /// fit ends the beat.
    pub(crate) fn step(&mut self, answer: Answer) -> Ask {
        let (state, ask) = match (std::mem::replace(&mut self.state, State::Done), answer) {
            (State::Record, Answer::Record(found)) => (State::Row { found }, Ask::ReadRow),
            (State::Row { found }, Answer::Row(row)) => self.judge(found, row),
            (State::Commit { record, etag }, Answer::Committed(true)) => {
                (State::Put, Ask::Put { record, etag })
            }
            (State::Put, Answer::Put(true)) => (State::Done, Ask::Done(Outcome::Advanced)),
            _ => (State::Done, Ask::Done(Outcome::Retry)),
        };
        self.state = state;
        ask
    }

    /// The record must name this database and this bucket, and the row holds
    /// what the record does or a later generation. A record that names no
    /// bucket is given this one.
    fn judge(&self, found: Option<Found>, row: Row) -> (State, Ask) {
        let done = |outcome| (State::Done, Ask::Done(outcome));
        let Some(Found { record, etag }) = found else {
            return done(Outcome::NotOwner);
        };
        if !names(&record, &row, &self.here.identity) || !record.home_is(&self.here.home) {
            return done(Outcome::NotOwner);
        }
        let after_record = record.generation + 1;
        let (generation, write_id) =
            if row.generation == record.generation && row.write_id == record.write_id {
                (after_record, self.fresh)
            } else if row.generation == after_record {
                // Its PUT may still be on its way: whichever lands, the record
                // holds the write the database committed.
                (after_record, row.write_id)
            } else if row.generation > after_record {
                // Read before another holder's beats, and then the PUT's
                // `ETag` is gone, or restored by an operator from an older copy.
                (row.generation + 1, self.fresh)
            } else {
                return done(Outcome::NotOwner);
            };
        let record = OwnerRecord {
            generation,
            write_id,
            heartbeat_ms: self.now_ms,
            home: Some(self.here.home.clone()),
            ..record
        };
        let ask = Ask::Commit {
            from: row,
            record: record.clone(),
        };
        (State::Commit { record, etag }, ask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn row(generation: u64, write_id: Id) -> Row {
        Row {
            store_id: id(10),
            owner_id: id(11),
            generation,
            write_id,
            system_identifier: 7,
            database_oid: 16384,
        }
    }

    fn found(generation: u64, write_id: Id) -> Found {
        Found {
            record: OwnerRecord {
                store_id: id(10),
                owner_id: id(11),
                generation,
                write_id,
                identity: identity(),
                home: Some(here().home),
                heartbeat_ms: 0,
            },
            etag: "1".to_owned(),
        }
    }

    /// The first ask after the record and the row.
    fn judged(fresh: Id, record: Found, row: Row) -> (Beat, Ask) {
        let (mut beat, _) = Beat::start(here(), fresh, 0);
        assert_eq!(beat.step(Answer::Record(Some(record))), Ask::ReadRow);
        let ask = beat.step(Answer::Row(row));
        (beat, ask)
    }

    #[test]
    fn the_put_follows_the_commits_acknowledgement() {
        let (mut beat, ask) = judged(id(2), found(5, id(1)), row(5, id(1)));
        let Ask::Commit { from, record } = ask else {
            panic!("{ask:?}");
        };
        assert_eq!(from, row(5, id(1)));
        assert_eq!((record.generation, record.write_id), (6, id(2)));
        let ask = beat.step(Answer::Committed(true));
        assert_eq!(
            ask,
            Ask::Put {
                record,
                etag: "1".to_owned()
            }
        );
        assert_eq!(beat.step(Answer::Put(true)), Ask::Done(Outcome::Advanced));
    }

    /// The other holder's PUT may still land, so the write it committed is the
    /// one to send, or no replica's PUT would be the database's own again.
    #[test]
    fn a_row_one_ahead_is_committed_and_sent_again() {
        let (mut beat, ask) = judged(id(3), found(5, id(1)), row(6, id(2)));
        let Ask::Commit { from, record } = ask else {
            panic!("{ask:?}");
        };
        assert_eq!(from, row(6, id(2)), "committed where nothing changes");
        assert_eq!((record.generation, record.write_id), (6, id(2)));
        assert!(matches!(
            beat.step(Answer::Committed(true)),
            Ask::Put { .. }
        ));
    }

    /// The record is older than what this database has sent: an operator
    /// restored a copy. Were nothing sent, the record would never move again.
    #[test]
    fn a_row_further_ahead_is_committed_past_and_sent() {
        let (mut beat, ask) = judged(id(3), found(5, id(1)), row(7, id(2)));
        let Ask::Commit { from, record } = ask else {
            panic!("{ask:?}");
        };
        assert_eq!(from, row(7, id(2)));
        assert_eq!((record.generation, record.write_id), (8, id(3)));
        assert_eq!(
            beat.step(Answer::Committed(true)),
            Ask::Put {
                record,
                etag: "1".to_owned()
            }
        );
    }

    #[test]
    fn a_row_behind_the_record_or_with_another_write_sends_nothing() {
        for row in [row(4, id(1)), row(5, id(2))] {
            assert_eq!(
                judged(id(3), found(5, id(1)), row).1,
                Ask::Done(Outcome::NotOwner),
                "{row:?}"
            );
        }
    }

    #[test]
    fn a_record_of_another_owner_or_database_sends_nothing() {
        let mut taken = found(5, id(1));
        taken.record.owner_id = id(12);
        let mut elsewhere = found(5, id(1));
        elsewhere.record.identity.instance = "elsewhere".to_owned();
        for record in [taken, elsewhere] {
            let ask = judged(id(3), record.clone(), row(5, id(1))).1;
            assert_eq!(ask, Ask::Done(Outcome::NotOwner), "{record:?}");
        }
    }

    #[test]
    fn a_record_of_another_bucket_sends_nothing() {
        let mut copied = found(5, id(1));
        copied.record.home = Some("files.internal/copy/".to_owned());
        let ask = judged(id(3), copied, row(5, id(1))).1;
        assert_eq!(ask, Ask::Done(Outcome::NotOwner));
    }

    /// A record an older build wrote says nothing of where it lies.
    #[test]
    fn a_record_that_names_no_bucket_is_given_one() {
        let mut older = found(5, id(1));
        older.record.home = None;
        let Ask::Commit { record, .. } = judged(id(3), older, row(5, id(1))).1 else {
            panic!("no commit");
        };
        assert_eq!(record.home, Some(here().home));
    }

    #[test]
    fn a_row_from_another_database_sends_nothing() {
        let copy = Row {
            database_oid: 16385,
            ..row(5, id(1))
        };
        let ask = judged(id(3), found(5, id(1)), copy).1;
        assert_eq!(ask, Ask::Done(Outcome::NotOwner));
    }

    #[test]
    fn no_put_follows_a_row_that_moved() {
        let (mut beat, _) = judged(id(2), found(5, id(1)), row(5, id(1)));
        assert_eq!(
            beat.step(Answer::Committed(false)),
            Ask::Done(Outcome::Retry)
        );
    }
}
