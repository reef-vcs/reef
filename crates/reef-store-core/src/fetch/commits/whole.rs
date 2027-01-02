//! The plan of a request with no have to stop at: everything the wants reach.
//! It needs no order while it walks, so the whole unread edge is asked for at
//! once, and the commits are sorted when it ends.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use reef_objects::ObjectId;

const ID: usize = size_of::<ObjectId>();

/// How many of [`Whole::passed`] are looked through for those that can be
/// forgotten, and then only once they have doubled.
const FORGET: usize = 1 << 15;

/// A commit of the plan, its generation before its id so that the order of
/// these is the plan's order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Placed([u8; 4], ObjectId);

impl Placed {
    fn new(generation: u32, id: ObjectId) -> Placed {
        Placed(generation.to_be_bytes(), id)
    }
}

/// A history has fewer commits than this holds.
fn narrow(generation: u64) -> u32 {
    u32::try_from(generation).unwrap_or(u32::MAX)
}

#[derive(Default)]
pub(super) struct Whole {
    /// The ids reached and not passed, each with the least generation of a
    /// child of it: its own is lower.
    reached: HashMap<ObjectId, u32>,
    /// Commits passed that one still to be passed may name.
    passed: HashMap<ObjectId, u32>,
    /// What `passed` held when it was last looked through.
    kept: usize,
    /// Commits passed that have no stored generation, with their parents.
    late: HashMap<ObjectId, Box<[ObjectId]>>,
    /// What the parent lists of `late` hold.
    lists: usize,
    /// Commits passed that none can name again.
    found: Vec<Placed>,
}

impl Whole {
    /// Reaches `id` from a child whose generation is at most `bound`, and
    /// answers whether the walk has still to take it up.
    pub(super) fn reach(&mut self, id: ObjectId, bound: u32) -> bool {
        if self.passed.contains_key(&id) || self.late.contains_key(&id) {
            return false;
        }
        match self.reached.entry(id) {
            Entry::Occupied(mut held) => {
                *held.get_mut() = bound.min(*held.get());
                false
            }
            Entry::Vacant(new) => {
                new.insert(bound);
                true
            }
        }
    }

    pub(super) fn is_reached(&self, id: &ObjectId) -> bool {
        self.reached.contains_key(id)
    }

    /// Takes a reached id that is no commit.
    pub(super) fn drop_reached(&mut self, id: &ObjectId) {
        self.reached.remove(id);
    }

    /// Passes a reached commit, and answers the bound to reach its parents
    /// with.
    pub(super) fn pass(
        &mut self,
        id: ObjectId,
        parents: &[ObjectId],
        generation: Option<u64>,
    ) -> u32 {
        let bound = self.reached.remove(&id).unwrap_or(u32::MAX);
        if let Some(generation) = generation {
            let generation = narrow(generation);
            self.passed.insert(id, generation);
            return generation;
        }
        self.lists += size_of_val(parents);
        self.late.insert(id, parents.into());
        bound
    }

    /// Forgets the passed commits that no commit still to be passed can name.
    /// Every one of those lies under a reached id, so under its bound.
    pub(super) fn forget(&mut self) {
        if self.passed.len() < FORGET.max(2 * self.kept) {
            return;
        }
        let bound = self.reached.values().copied().max().unwrap_or(0);
        let found = &mut self.found;
        self.passed.retain(|id, generation| {
            let named = *generation < bound;
            if !named {
                found.push(Placed::new(*generation, *id));
            }
            named
        });
        self.kept = self.passed.len();
    }

    /// About what this holds, and finishing it takes.
    pub(super) fn held_bytes(&self) -> usize {
        let found = self.found.len() + self.passed.len() + self.late.len();
        (self.reached.capacity() + self.passed.capacity()) * (ID + size_of::<u32>() + 1)
            + self.late.capacity() * (ID + size_of::<Box<[ObjectId]>>() + 1)
            + self.lists
            + self.found.capacity().max(found) * size_of::<Placed>()
    }

    /// The commits passed, ordered by (generation, id).
    pub(super) fn finish(mut self) -> Vec<ObjectId> {
        let mut found = std::mem::take(&mut self.found);
        found.reserve_exact(self.passed.len() + self.late.len());
        found.extend(
            std::mem::take(&mut self.passed)
                .into_iter()
                .map(|(id, generation)| Placed::new(generation, id)),
        );
        number(&self.late, &mut found);
        // One that a wrong generation had forgotten too soon is here twice.
        found.sort_unstable();
        found.dedup();
        found.into_iter().map(|placed| placed.1).collect()
    }
}

/// Adds the commits of `late` to `found`, each one above its highest parent.
/// A parent that is in neither is no commit, and counts for nothing.
fn number(late: &HashMap<ObjectId, Box<[ObjectId]>>, found: &mut Vec<Placed>) {
    if late.is_empty() {
        return;
    }
    let mut known: HashMap<ObjectId, u32> = late
        .values()
        .flatten()
        .filter(|parent| !late.contains_key(parent))
        .map(|parent| (*parent, 0))
        .collect();
    for Placed(generation, id) in found.iter() {
        if let Some(held) = known.get_mut(id) {
            *held = u32::from_be_bytes(*generation);
        }
    }
    let mut stack: Vec<ObjectId> = late.keys().copied().collect();
    while let Some(&id) = stack.last() {
        if known.contains_key(&id) {
            stack.pop();
            continue;
        }
        let waiting = stack.len();
        let mut highest = 0;
        for parent in late.get(&id).into_iter().flatten() {
            match known.get(parent) {
                Some(generation) => highest = highest.max(*generation),
                None => stack.push(*parent),
            }
        }
        // An id is the hash of what names its parents, so none is under
        // itself.
        if stack.len() == waiting {
            let generation = highest.saturating_add(1);
            known.insert(id, generation);
            found.push(Placed::new(generation, id));
            stack.pop();
        }
    }
}
