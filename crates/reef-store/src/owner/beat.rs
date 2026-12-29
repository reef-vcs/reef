//! One heartbeat, as a step function that does no I/O (ADR 0129 decision 8):
//! it asks for a read or a write and is told the answer. The driver runs it
//! against Postgres and the bucket, and the model in `owner/model.rs` runs it
//! against every interleaving of two replicas.
//!
//! The two database writes are compare-and-sets on what the beat read:
//!
//! - [`Ask::Prepare`] sets the pending pair `pending`, where the generation
//!   is still `pending.generation - 1` and the pair's `write_id` is still
//!   `seen`'s;
//! - [`Ask::Finish`] sets the generation to `pending.generation` and clears
//!   the pair, where the generation is still one below and the pair is still
//!   `pending`.

use super::record::{DbIdentity, Id, OwnerRecord, Pending, Row};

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
    /// Read [`Row`] in one statement. The answer is also an observation.
    ReadRow,
    /// Commit the pending pair.
    Prepare {
        owner_id: Id,
        pending: Pending,
        seen: Option<Id>,
    },
    /// PUT `record` with `If-Match: etag`, and recognize its own `write_id`
    /// after a 412 or a lost answer. Sent only after [`Ask::Prepare`]
    /// committed.
    Put { record: OwnerRecord, etag: String },
    /// Commit the generation.
    Finish { owner_id: Id, pending: Pending },
    /// The beat is over.
    Done(Outcome),
}

/// The answer to an [`Ask`]. A request that failed ends the beat instead,
/// and the next one starts again from the record and the row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Answer {
    Record(Option<Found>),
    Row(Row),
    /// Whether the pair was committed.
    Prepared(bool),
    /// Whether the record holds this beat's write; false when another
    /// writer's is there.
    Put(bool),
    /// Whether the generation was committed.
    Finished(bool),
}

/// How a beat ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Outcome {
    /// The generation advanced.
    Advanced,
    /// A step 4 that was lost is committed. Beat again at once: this advance
    /// may give no validity.
    Recovered,
    /// The record does not name this database. Release the lock.
    NotOwner,
    /// Something moved underneath. Release the lock and try again.
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum State {
    Record,
    Row { found: Option<Found> },
    RecordAgain { row: Row },
    Prepare { record: OwnerRecord, etag: String },
    Put { owner_id: Id, pending: Pending },
    Finish { recovered: bool },
    Done,
}

/// Whether `record` names the database that `row` and `identity` are of.
pub(crate) fn names(record: &OwnerRecord, row: &Row, identity: &DbIdentity) -> bool {
    record.store_id == row.store_id
        && record.owner_id == row.owner_id
        && record.identity == *identity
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
    identity: DbIdentity,
    /// The `write_id` of a pair, where none is pending.
    fresh: Id,
    now_ms: i64,
    state: State,
}

impl Beat {
    /// A beat, and its first ask.
    pub(crate) fn start(identity: DbIdentity, fresh: Id, now_ms: i64) -> (Self, Ask) {
        let beat = Self {
            identity,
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
            (State::Row { found }, Answer::Row(row)) => {
                // A record behind the row was read before the row's last
                // commit, unless it is still behind when read again. The
                // record is read first so that a record ahead of the row is
                // never ahead only because it was read later.
                if found
                    .as_ref()
                    .is_some_and(|found| found.record.generation < row.generation)
                {
                    (State::RecordAgain { row }, Ask::ReadRecord)
                } else {
                    self.judge(found, row)
                }
            }
            (State::RecordAgain { row }, Answer::Record(found)) => self.judge(found, row),
            (State::Prepare { record, etag }, Answer::Prepared(true)) => (
                State::Put {
                    owner_id: record.owner_id,
                    pending: Pending {
                        generation: record.generation,
                        write_id: record.write_id,
                    },
                },
                Ask::Put { record, etag },
            ),
            (State::Put { owner_id, pending }, Answer::Put(true)) => (
                State::Finish { recovered: false },
                Ask::Finish { owner_id, pending },
            ),
            (State::Finish { recovered }, Answer::Finished(true)) => {
                let outcome = if recovered {
                    Outcome::Recovered
                } else {
                    Outcome::Advanced
                };
                (State::Done, Ask::Done(outcome))
            }
            _ => (State::Done, Ask::Done(Outcome::Retry)),
        };
        self.state = state;
        ask
    }

    /// Step 1: the record must name this database.
    fn judge(&self, found: Option<Found>, row: Row) -> (State, Ask) {
        let not_owner = (State::Done, Ask::Done(Outcome::NotOwner));
        let Some(Found { record, etag }) = found else {
            return not_owner;
        };
        if !names(&record, &row, &self.identity) {
            return not_owner;
        }
        if record.generation == row.generation {
            // A pair already pending for this generation may have a PUT in
            // flight. Its `write_id` is kept, so that whichever PUT lands,
            // the record holds the write the database is waiting for.
            let write_id = match row.pending {
                Some(pair) if pair.generation == row.generation + 1 => pair.write_id,
                _ => self.fresh,
            };
            let pending = Pending {
                generation: row.generation + 1,
                write_id,
            };
            let next = OwnerRecord {
                generation: pending.generation,
                write_id: pending.write_id,
                heartbeat_ms: self.now_ms,
                ..record
            };
            let ask = Ask::Prepare {
                owner_id: row.owner_id,
                pending,
                seen: row.pending.map(|pending| pending.write_id),
            };
            return (State::Prepare { record: next, etag }, ask);
        }
        let landed = Pending {
            generation: record.generation,
            write_id: record.write_id,
        };
        if record.generation == row.generation + 1 && row.pending == Some(landed) {
            let ask = Ask::Finish {
                owner_id: row.owner_id,
                pending: landed,
            };
            return (State::Finish { recovered: true }, ask);
        }
        not_owner
    }
}

#[cfg(test)]
impl Beat {
    pub(super) fn visit(&mut self, visit: &mut impl super::record::Visit) {
        visit.write_id(&mut self.fresh);
        match &mut self.state {
            State::Row { found: Some(found) } => {
                visit.record(&mut found.record);
                visit.etag(&mut found.etag);
            }
            State::RecordAgain { row } => {
                visit.generation(&mut row.generation);
                row.pending.iter_mut().for_each(|p| visit.pending(p));
            }
            State::Prepare { record, etag } => {
                visit.record(record);
                visit.etag(etag);
            }
            State::Put { pending, .. } => visit.pending(pending),
            State::Record | State::Row { found: None } | State::Finish { .. } | State::Done => {}
        }
    }
}

#[cfg(test)]
impl Ask {
    pub(super) fn visit(&mut self, visit: &mut impl super::record::Visit) {
        match self {
            Self::Prepare { pending, seen, .. } => {
                visit.pending(pending);
                for id in seen.iter_mut() {
                    visit.write_id(id);
                }
            }
            Self::Put { record, etag } => {
                visit.record(record);
                visit.etag(etag);
            }
            Self::Finish { pending, .. } => visit.pending(pending),
            Self::ReadRecord | Self::ReadRow | Self::Done(_) => {}
        }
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

    fn row(generation: u64, pending: Option<Pending>) -> Row {
        Row {
            store_id: id(10),
            owner_id: id(11),
            generation,
            pending,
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
                heartbeat_ms: 0,
            },
            etag: "1".to_owned(),
        }
    }

    /// A beat from the record and row to the PUT it asks for.
    fn up_to_the_put(fresh: Id, record: Option<Found>, row: Row) -> (Beat, Pending, OwnerRecord) {
        let (mut beat, _) = Beat::start(identity(), fresh, 0);
        assert_eq!(beat.step(Answer::Record(record)), Ask::ReadRow);
        let Ask::Prepare { pending, .. } = beat.step(Answer::Row(row)) else {
            panic!("the record names this database");
        };
        let Ask::Put { record, .. } = beat.step(Answer::Prepared(true)) else {
            panic!("a prepared beat PUTs");
        };
        (beat, pending, record)
    }

    #[test]
    fn a_new_holder_finishes_the_old_holders_put() {
        // A commits its pair and sends its PUT, then loses the lock.
        let (_, pair, a_put) = up_to_the_put(id(1), Some(found(1, id(0))), row(1, None));

        // B takes the lock before the PUT lands.
        let (mut b, _, b_put) = up_to_the_put(id(2), Some(found(1, id(0))), row(1, Some(pair)));

        // A's PUT lands first, so B's gets 412, and B reads A's write there.
        let ask = b.step(Answer::Put(a_put.write_id == b_put.write_id));
        assert_eq!(
            ask,
            Ask::Finish {
                owner_id: id(11),
                pending: pair
            },
            "B must take A's write for its own, or no replica can ever advance again"
        );
        assert_eq!(b.step(Answer::Finished(true)), Ask::Done(Outcome::Advanced));
    }
}
