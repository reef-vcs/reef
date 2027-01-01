//! Ids numbered in the order first seen, so that what is known of a large
//! graph holds each id once and names it in 4 bytes.

use std::hash::{BuildHasher as _, RandomState};

use reef_objects::ObjectId;

/// A slot that holds no number.
const FREE: u32 = u32::MAX;

#[derive(Default)]
pub(crate) struct Ids {
    seen: Vec<ObjectId>,
    /// Open addressing over a power of two of slots, never more than three
    /// quarters full.
    slots: Vec<u32>,
    /// Keyed, since a client chooses the ids that a commit names.
    hasher: RandomState,
}

impl Ids {
    pub(crate) fn len(&self) -> usize {
        self.seen.len()
    }

    /// The id numbered `number`.
    pub(crate) fn id(&self, number: u32) -> ObjectId {
        self.seen[number as usize]
    }

    /// The number of `id`, when it has one.
    pub(crate) fn find(&self, id: ObjectId) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        Some(self.slots[self.slot(id)]).filter(|number| *number != FREE)
    }

    /// The number of `id`, and whether this gave it one.
    pub(crate) fn number(&mut self, id: ObjectId) -> (u32, bool) {
        if (self.seen.len() + 1) * 4 > self.slots.len() * 3 {
            self.widen();
        }
        let slot = self.slot(id);
        if self.slots[slot] != FREE {
            return (self.slots[slot], false);
        }
        // Four billion ids would be 128 GB of them.
        let number = u32::try_from(self.seen.len()).unwrap_or(FREE - 1);
        grow(&mut self.seen);
        self.seen.push(id);
        self.slots[slot] = number;
        (number, true)
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.seen.capacity() * size_of::<ObjectId>() + self.slots.capacity() * size_of::<u32>()
    }

    /// The slot that holds `id`, or the free one where it would go.
    fn slot(&self, id: ObjectId) -> usize {
        let mask = self.slots.len() - 1;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "only the low bits of a hash are used"
        )]
        let mut at = self.hasher.hash_one(id) as usize & mask;
        while self.slots[at] != FREE && self.seen[self.slots[at] as usize] != id {
            at = (at + 1) & mask;
        }
        at
    }

    fn widen(&mut self) {
        let wider = (self.slots.len() * 2).max(16);
        self.slots = vec![FREE; wider];
        for number in 0..self.seen.len() {
            let slot = self.slot(self.seen[number]);
            self.slots[slot] = u32::try_from(number).unwrap_or(FREE - 1);
        }
    }
}

/// Makes room in `vec` for one more, a quarter of its size at a time, so that
/// little of what it holds is unused.
pub(crate) fn grow<T>(vec: &mut Vec<T>) {
    if vec.len() == vec.capacity() {
        vec.reserve_exact((vec.capacity() / 4).max(64));
    }
}
