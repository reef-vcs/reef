//! What a store whose rows are a query away reads for a commit plan before the
//! plan asks for it.
//!
//! A walk down to the haves takes the commits by generation, so where branches
//! left long ago it asks for one id at a time. A query therefore starts from
//! every parent the rows name that has not been read and is near the walk, and
//! goes past no commit that is far below it. What it answers is held until the
//! walk passes it, so a row is read about once. A plan with nothing to stop at
//! asks for its whole unread edge itself, and reads as far as a query goes.

use std::collections::{HashMap, HashSet};

use reef_objects::ObjectId;

use super::{CommitPlanner, ValidFetchCommits};

/// A commit as a store holds it: its parents, and its generation where that is
/// stored.
pub type Commit = (Vec<ObjectId>, Option<u64>);

/// The most commits one query answers.
const ANCESTORS: usize = 10_000;
/// What the first query of a walk down to haves answers at most. Each is four
/// times the one before, so that a plan that stops soon reads no more of a
/// history than it comes to.
const FIRST_ANCESTORS: usize = 64;
/// How many generations below the walk the first query may go, and the least
/// one may.
const FIRST_REACH: u64 = 1_024;
const LEAST_REACH: u64 = 8;
/// The most unread parents a plan remembers, those of the highest children.
/// The walk asks for one that was forgotten when it comes to it.
const EDGE: usize = 1 << 16;

/// One query for the rows of a commit plan: the commits of `from` and their
/// ancestors, the ids of `from` answered first, at most `limit` of them. It
/// goes past no commit whose generation is `floor` or less: its row is
/// answered, and its parents are not followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    /// The ids to start from.
    pub from: Vec<ObjectId>,
    /// The generation at and below which nothing is followed.
    pub floor: u64,
    /// The most commits to answer.
    pub limit: usize,
}

/// The rows of a commit plan read and not yet fed to it.
pub struct ReadAhead {
    /// `None` for an object that is not a commit.
    rows: HashMap<ObjectId, Option<Commit>>,
    /// What the parent lists of `rows` hold.
    lists: usize,
    /// The parents that rows named and that have not been read, each with the
    /// highest generation of a child that named it.
    edge: HashMap<ObjectId, u64>,
    /// How many generations below the walk a query goes.
    pub(super) reach: u64,
    /// What the next query answers at most.
    pub(super) limit: usize,
    /// What any query answers at most.
    pub(super) most: usize,
}

impl ReadAhead {
    /// Reads for the plan of `request`.
    #[must_use]
    pub fn new(request: &ValidFetchCommits) -> ReadAhead {
        ReadAhead {
            rows: HashMap::new(),
            lists: 0,
            edge: HashMap::new(),
            reach: FIRST_REACH,
            limit: if request.haves.is_empty() {
                ANCESTORS
            } else {
                FIRST_ANCESTORS
            },
            most: ANCESTORS,
        }
    }

    /// About what this holds in memory.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.rows.capacity() * size_of::<(ObjectId, Option<Commit>)>()
            + self.lists
            + self.edge.capacity() * (size_of::<(ObjectId, u64)>() + 1)
    }

    /// The queries to make before the ids of `wanted`, which `planner` asked
    /// for, can all be fed to it. Each is to be answered to
    /// [`ReadAhead::answered`].
    pub fn reads(&mut self, planner: &CommitPlanner, wanted: &[ObjectId]) -> Vec<Read> {
        let mut from: Vec<ObjectId> = wanted
            .iter()
            .filter(|id| !self.rows.contains_key(id))
            .copied()
            .collect();
        if from.is_empty() {
            return Vec::new();
        }
        let mut floor = 0;
        if planner.is_whole() {
            if self.rows.len() > 4 * self.most {
                self.keep(wanted);
            }
        } else {
            floor = planner.at().map_or(0, |at| at.saturating_sub(self.reach));
            self.take_edge(&mut from, floor);
        }
        let limit = self.limit;
        self.limit = self.most.min(4 * limit);
        // A query answers the ids asked about before their ancestors, so no
        // more of them than it may answer.
        from.chunks(self.most / 2)
            .map(|some| Read {
                from: some.to_vec(),
                floor,
                limit: limit.max(2 * some.len()),
            })
            .collect()
    }

    /// Adds to `from` the unread parents of what lies above `floor`, those of
    /// the highest children first, as far as half of a query goes.
    fn take_edge(&mut self, from: &mut Vec<ObjectId>, floor: u64) {
        let asked: HashSet<ObjectId> = from.iter().copied().collect();
        for id in &asked {
            self.edge.remove(id);
        }
        let room = (self.limit / 2).saturating_sub(from.len());
        let mut near: Vec<(u64, ObjectId)> = self
            .edge
            .iter()
            .filter(|(_, child)| **child > floor)
            .map(|(id, child)| (*child, *id))
            .collect();
        if near.len() > room {
            near.select_nth_unstable_by(room, |a, b| b.cmp(a));
            near.truncate(room);
        }
        // In the same order every time, whatever the map's.
        near.sort_unstable_by(|a, b| b.cmp(a));
        for (_, id) in near {
            // Absent from the answer, it is not stored.
            self.edge.remove(&id);
            from.push(id);
        }
    }

    /// Holds what `read` answered: each commit it found, and `None` for each
    /// object that is not one.
    pub fn answered(
        &mut self,
        planner: &CommitPlanner,
        read: &Read,
        rows: Vec<(ObjectId, Option<Commit>)>,
    ) {
        let answered = rows.len();
        if answered >= read.limit && read.limit >= self.most {
            self.reach = LEAST_REACH.max(self.reach / 4 * 3);
        } else if answered < read.limit / 2 {
            self.reach = self.reach.saturating_mul(2).min(u64::from(u32::MAX));
        }
        let ids: Vec<ObjectId> = rows.iter().map(|(id, _)| *id).collect();
        for (id, row) in rows {
            self.edge.remove(&id);
            self.insert(id, row);
        }
        if planner.is_whole() {
            return;
        }
        for id in ids {
            let Some(Some((parents, generation))) = self.rows.get(&id) else {
                continue;
            };
            let child = generation.unwrap_or(u64::MAX);
            for parent in parents {
                // A commit the walk passed is under none that was still to be
                // read, so what is neither held here nor there is unread.
                if *parent != ObjectId::ROOT_COMMIT
                    && !self.rows.contains_key(parent)
                    && !planner.holds(parent)
                {
                    let held = self.edge.entry(*parent).or_insert(child);
                    *held = child.max(*held);
                }
                // One commit can name a thousand parents.
                if self.edge.len() >= 2 * EDGE {
                    trim(&mut self.edge);
                }
            }
        }
    }

    /// Takes the row of `id`, to be fed: `None` when no query found it, and
    /// `Some(None)` for an object that is not a commit.
    #[allow(
        clippy::option_option,
        reason = "not read, and read as no commit, are told apart"
    )]
    pub fn take(&mut self, id: ObjectId) -> Option<Option<Commit>> {
        let row = self.rows.remove(&id)?;
        self.lists -= list_bytes(row.as_ref());
        Some(row)
    }

    fn insert(&mut self, id: ObjectId, row: Option<Commit>) {
        self.lists += list_bytes(row.as_ref());
        if let Some(before) = self.rows.insert(id, row) {
            self.lists -= list_bytes(before.as_ref());
        }
    }

    /// Forgets all rows but those of `ids`.
    fn keep(&mut self, ids: &[ObjectId]) {
        let kept: HashSet<&ObjectId> = ids.iter().collect();
        self.rows.retain(|id, _| kept.contains(id));
        let rows = self.rows.values();
        self.lists = rows.map(|row| list_bytes(row.as_ref())).sum();
    }
}

/// Forgets all but the [`EDGE`] entries with the highest children.
fn trim(edge: &mut HashMap<ObjectId, u64>) {
    let mut children: Vec<(u64, ObjectId)> = edge.iter().map(|(id, c)| (*c, *id)).collect();
    children.select_nth_unstable_by(EDGE, |a, b| b.cmp(a));
    let least = children[EDGE];
    edge.retain(|id, child| (*child, *id) > least);
}

/// What a commit's parent list holds.
#[must_use]
pub fn list_bytes(commit: Option<&Commit>) -> usize {
    commit.map_or(0, |(parents, _)| parents.capacity() * size_of::<ObjectId>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::fingerprint;

    fn request(wants: &[ObjectId], haves: &[ObjectId]) -> ValidFetchCommits {
        ValidFetchCommits {
            repository: "repository".to_owned(),
            wants: wants.to_vec(),
            haves: haves.to_vec(),
            resume: None,
            fingerprint: fingerprint(&[]),
        }
    }

    /// What is read ahead of a plan is counted with its parent lists, which
    /// are most of it.
    #[test]
    fn commits_read_ahead_are_counted_with_their_parents() {
        let parents = vec![ObjectId::ROOT_COMMIT; 1_024];
        let mut ahead = ReadAhead::new(&request(&[], &[]));
        for nth in 0..100_u32 {
            let id = ObjectId::of(&nth.to_le_bytes());
            ahead.insert(id, Some((parents.clone(), None)));
        }
        let lists = 100 * 1_024 * size_of::<ObjectId>();
        assert!(ahead.held_bytes() >= lists, "{}", ahead.held_bytes());
        let id = ObjectId::of(&7_u32.to_le_bytes());
        assert!(ahead.take(id).is_some());
        ahead.keep(&[ObjectId::of(&8_u32.to_le_bytes())]);
        assert_eq!(ahead.lists, 1_024 * size_of::<ObjectId>());
    }

    /// One query's commits can name millions of parents that are not read:
    /// what is remembered of them is bounded.
    #[test]
    fn the_unread_parents_remembered_are_bounded() {
        let request = request(&[ObjectId::of(b"want")], &[ObjectId::of(b"have")]);
        let planner = CommitPlanner::new(&request);
        let mut ahead = ReadAhead::new(&request);
        let rows: Vec<(ObjectId, Option<Commit>)> = (0..200_u64)
            .map(|nth| {
                let id = ObjectId::of(&nth.to_le_bytes());
                let parents = (0..1_024_u64)
                    .map(|at| ObjectId::of(&(1_000 + nth * 1_024 + at).to_le_bytes()))
                    .collect();
                (id, Some((parents, Some(1 + nth))))
            })
            .collect();
        let read = Read {
            from: Vec::new(),
            floor: 0,
            limit: ANCESTORS,
        };
        ahead.answered(&planner, &read, rows);
        assert!(ahead.edge.len() < 2 * EDGE, "{}", ahead.edge.len());
        // Those under the highest children are kept.
        assert!(ahead.edge.values().all(|child| *child > 70), "a low child");
    }
}
