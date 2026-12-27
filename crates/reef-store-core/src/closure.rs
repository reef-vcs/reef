//! The closure walk, as a sans-IO state machine (ADR 0127 decision 7; ADR
//! 0129 decision 1).

use reef_objects::ObjectId;

use crate::objects::{Edge, Facts};

/// What the caller knows about one object when the walk asks for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The object's facts.
    pub facts: Facts,
    /// Whether its closure is already known complete.
    pub complete: bool,
    /// Its edges, present when it is not known complete.
    pub edges: Option<Vec<Edge>>,
}

/// What a finished walk found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkOutcome {
    /// Objects the walk needed but the store lacks.
    pub missing: Vec<ObjectId>,
    /// Objects present but failing a kind, size or level check.
    pub invalid: Vec<ObjectId>,
    /// When clean, every visited object not already complete.
    pub newly_complete: Vec<ObjectId>,
    /// Whether the walk stopped at its budget before finishing.
    pub exhausted: bool,
}

impl WalkOutcome {
    /// Whether the closure is complete: nothing missing, nothing invalid and
    /// not stopped at the budget.
    pub fn clean(&self) -> bool {
        self.missing.is_empty() && self.invalid.is_empty() && !self.exhausted
    }
}

/// A sans-IO walk of a set of roots' closures.
pub struct ClosureWalk {
    // Filled in by the implementation.
    _private: (),
}

impl ClosureWalk {
    /// Starts a walk from `roots`, fetching at most `budget` objects when set.
    pub fn new(_roots: &[ObjectId], _budget: Option<usize>) -> ClosureWalk {
        todo!()
    }

    /// The next round's ids to fetch, or `None` when the walk is done.
    pub fn wants(&mut self) -> Option<Vec<ObjectId>> {
        todo!()
    }

    /// Supplies the node for one id `wants` returned; `None` when not stored.
    pub fn feed(&mut self, _id: ObjectId, _node: Option<Node>) {
        todo!()
    }

    /// Finishes the walk.
    pub fn finish(self) -> WalkOutcome {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rand::{RngExt as _, SeedableRng as _};
    use rand_chacha::ChaCha8Rng;
    use reef_objects::{
        ChunkList, Commit, Entry, EntryValue, Kind, Object, ObjectId, Person, Tree,
    };

    use super::*;
    use crate::objects::{batch_complete, verify, Known};

    fn encode(object: &Object<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        object.encode(&mut bytes);
        bytes
    }

    type Store = HashMap<ObjectId, (Facts, Vec<Edge>)>;

    fn drive(
        mut walk: ClosureWalk,
        store: &Store,
        flags: Option<&HashMap<ObjectId, bool>>,
    ) -> WalkOutcome {
        loop {
            let Some(ids) = walk.wants() else {
                break;
            };
            for id in ids {
                let node = store.get(&id).map(|(facts, edges)| {
                    let complete = flags
                        .and_then(|flags| flags.get(&id).copied())
                        .unwrap_or(false);
                    Node {
                        facts: *facts,
                        complete,
                        edges: if complete { None } else { Some(edges.clone()) },
                    }
                });
                walk.feed(id, node);
            }
        }
        walk.finish()
    }

    #[test]
    fn a_parent_stored_before_its_child_is_incomplete_until_the_child_arrives() {
        let blob = encode(&Object::Blob(b"child"));
        let blob_id = ObjectId::of(&blob);
        let tree = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: blob_id,
                    executable: false,
                    size: 5,
                },
                git_mode: None,
            }],
        }));
        let tree_id = ObjectId::of(&tree);

        let mut store = Store::new();
        let (facts, edges) = crate::objects::inspect(&tree).expect("tree decodes");
        store.insert(tree_id, (facts, edges));
        let outcome = drive(ClosureWalk::new(&[tree_id], None), &store, None);
        assert!(!outcome.clean(), "a parent without its child is not complete");
        assert_eq!(outcome.missing, vec![blob_id]);
        assert!(outcome.newly_complete.is_empty());

        let (facts, edges) = crate::objects::inspect(&blob).expect("blob decodes");
        store.insert(blob_id, (facts, edges));
        let outcome = drive(ClosureWalk::new(&[tree_id], None), &store, None);
        assert!(outcome.clean(), "with the child the closure is complete");
        assert_eq!(outcome.missing, vec![]);
        assert!(outcome.newly_complete.contains(&tree_id));
        assert!(outcome.newly_complete.contains(&blob_id));
    }

    #[test]
    fn a_wrong_size_child_is_invalid_not_missing() {
        let blob = encode(&Object::Blob(b"child"));
        let blob_id = ObjectId::of(&blob);
        let tree = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: blob_id,
                    executable: false,
                    size: 99,
                },
                git_mode: None,
            }],
        }));
        let tree_id = ObjectId::of(&tree);
        let mut store = Store::new();
        let (facts, edges) = crate::objects::inspect(&tree).expect("tree decodes");
        store.insert(tree_id, (facts, edges));
        let (facts, edges) = crate::objects::inspect(&blob).expect("blob decodes");
        store.insert(blob_id, (facts, edges));
        let outcome = drive(ClosureWalk::new(&[tree_id], None), &store, None);
        assert!(!outcome.clean());
        assert_eq!(outcome.missing, vec![]);
        assert_eq!(outcome.invalid, vec![blob_id]);
    }

    #[test]
    fn a_budget_stops_the_walk_and_says_so() {
        let person = Person {
            name: "Budget",
            email: "budget@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        let mut store = Store::new();
        let mut parent = ObjectId::ROOT_COMMIT;
        let mut ids = Vec::new();
        for index in 0..5u8 {
            let object = Object::Commit(Commit {
                parents: vec![parent],
                predecessors: Vec::new(),
                trees: vec![ObjectId::EMPTY_TREE],
                labels: Vec::new(),
                change_id: [index; 16],
                description: "chain",
                author: person.clone(),
                committer: person.clone(),
                git_origin: &[],
                signature: &[],
            });
            let encoding = encode(&object);
            let id = ObjectId::of(&encoding);
            let (facts, edges) = crate::objects::inspect(&encoding).expect("commit decodes");
            store.insert(id, (facts, edges));
            ids.push(id);
            parent = id;
        }
        let tip = *ids.last().expect("chain");
        let outcome = drive(ClosureWalk::new(&[tip], Some(2)), &store, None);
        assert!(outcome.exhausted, "the budget must be reported");
        assert!(!outcome.clean());
        assert!(outcome.newly_complete.is_empty());
        let full = drive(ClosureWalk::new(&[tip], Some(100)), &store, None);
        assert!(!full.exhausted);
        assert!(full.clean());
        assert_eq!(full.newly_complete.len(), 5);
    }

    /// Builds a random DAG of `count` valid objects covering every kind, in
    /// dependency order.
    fn random_dag(rng: &mut ChaCha8Rng, count: usize) -> Vec<crate::objects::Verified> {
        let mut all: Vec<crate::objects::Verified> = Vec::new();
        let mut blobs: Vec<usize> = Vec::new();
        let mut symlinks: Vec<usize> = Vec::new();
        let mut chunks: Vec<(u8, usize)> = Vec::new();
        let mut trees: Vec<usize> = Vec::new();
        let mut commits: Vec<usize> = Vec::new();
        let person = Person {
            name: "Property",
            email: "property@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        for index in 0..count {
            let kind = match index {
                0 => 0,
                1 => 1,
                2 => 2,
                3 => 3,
                4 => 4,
                _ => rng.random_range(0..5),
            };
            let encoding = match kind {
                0 => encode(&Object::Blob(
                    format!("blob-{index}-{}", rng.random_range(0..1000)).as_bytes(),
                )),
                1 => encode(&Object::Symlink(
                    format!("link-{index}").as_bytes(),
                )),
                2 => {
                    let choices: Vec<usize> = chunks
                        .iter()
                        .filter(|(level, _)| *level == 0)
                        .map(|(_, idx)| *idx)
                        .collect();
                    if !blobs.is_empty() && (!choices.is_empty() && rng.random_bool(0.35)) {
                        let level = 1u8;
                        let mut children = Vec::new();
                        let take = rng.random_range(1..=3);
                        for position in 0..take {
                            let last = position + 1 == take;
                            let child = if !last || rng.random_bool(0.5) {
                                let pool = if choices.is_empty() { &blobs } else { &choices };
                                pool[rng.random_range(0..pool.len())]
                            } else {
                                blobs[rng.random_range(0..blobs.len())]
                            };
                            let child_facts = all[child].facts;
                            children.push((all[child].id, child_facts.content_size.unwrap_or(0)));
                        }
                        let total = children.iter().map(|(_, size)| *size).sum();
                        encode(&Object::ChunkList(ChunkList {
                            level,
                            total_size: total,
                            children,
                        }))
                    } else if !blobs.is_empty() {
                        let mut children = Vec::new();
                        let take = rng.random_range(1..=4);
                        let mut total = 0u64;
                        for _ in 0..take {
                            let child = blobs[rng.random_range(0..blobs.len())];
                            let size = all[child].facts.content_size.unwrap_or(0);
                            children.push((all[child].id, size));
                            total += size;
                        }
                        encode(&Object::ChunkList(ChunkList {
                            level: 0,
                            total_size: total,
                            children,
                        }))
                    } else {
                        encode(&Object::Blob(format!("forced-blob-{index}").as_bytes()))
                    }
                }
                3 => {
                    let mut entries = Vec::new();
                    let take = rng.random_range(0..=4);
                    let names: Vec<String> = (0..take).map(|position| format!("e{position:02}")).collect();
                    for name in &names {
                        let pick = rng.random_range(0..all.len().max(1));
                        let source = if all.is_empty() { None } else { Some(pick) };
                        let (value, owned_id) = match source {
                            Some(source) => match all[source].facts.kind {
                                Kind::Blob | Kind::ChunkList => {
                                    let size = all[source]
                                        .facts
                                        .content_size
                                        .unwrap_or(0)
                                        .saturating_add(u64::from(rng.random_bool(0.05)));
                                    let id = all[source].id;
                                    (EntryValue::File {
                                        id,
                                        executable: false,
                                        size,
                                    }, id)
                                }
                                Kind::Symlink => {
                                    let id = all[source].id;
                                    (EntryValue::Symlink(id), id)
                                }
                                Kind::Tree => {
                                    let id = all[source].id;
                                    (EntryValue::Tree(id), id)
                                }
                                Kind::Commit => {
                                    let id = all[source].id;
                                    (EntryValue::Tree(id), id)
                                }
                            },
                            None => {
                                let id = ObjectId::EMPTY_TREE;
                                (EntryValue::Tree(id), id)
                            }
                        };
                        let _ = owned_id;
                        entries.push(Entry {
                            name: name.as_str(),
                            value,
                            git_mode: None,
                        });
                    }
                    entries.sort_by(|a, b| a.name.cmp(b.name));
                    encode(&Object::Tree(Tree { entries }))
                }
                _ => {
                    let mut parents = Vec::new();
                    let parent_count = rng.random_range(1..=2);
                    for _ in 0..parent_count {
                        if commits.is_empty() || rng.random_bool(0.25) {
                            parents.push(ObjectId::ROOT_COMMIT);
                        } else {
                            let pick = commits[rng.random_range(0..commits.len())];
                            parents.push(all[pick].id);
                        }
                    }
                    parents.sort();
                    parents.dedup();
                    let tree = if trees.is_empty() || rng.random_bool(0.2) {
                        ObjectId::EMPTY_TREE
                    } else {
                        let pick = trees[rng.random_range(0..trees.len())];
                        all[pick].id
                    };
                    let mut change = [0u8; 16];
                    change[..8].copy_from_slice(&(index as u64).to_le_bytes());
                    change[8..].copy_from_slice(&(rng.random::<u64>()).to_le_bytes());
                    encode(&Object::Commit(Commit {
                        parents,
                        predecessors: Vec::new(),
                        trees: vec![tree],
                        labels: Vec::new(),
                        change_id: change,
                        description: "property commit",
                        author: person.clone(),
                        committer: person.clone(),
                        git_origin: &[],
                        signature: &[],
                    }))
                }
            };
            let checked = verify(&encoding).expect("generated object decodes");
            let position = all.len();
            match checked.facts.kind {
                Kind::Blob => blobs.push(position),
                Kind::Symlink => symlinks.push(position),
                Kind::ChunkList => chunks.push((checked.facts.level.unwrap_or(0), position)),
                Kind::Tree => trees.push(position),
                Kind::Commit => commits.push(position),
            }
            all.push(checked);
        }
        let _ = symlinks;
        all
    }

    /// A walk from scratch, ignoring every stored flag.
    fn full_walk_clean(store: &Store, id: ObjectId) -> bool {
        drive(ClosureWalk::new(&[id], None), store, None).clean()
    }

    #[test]
    fn complete_flags_equal_a_full_walk() {
        for seed in 0..200u64 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let count = if rng.random_bool(0.1) {
                rng.random_range(100..=300)
            } else {
                rng.random_range(5..=40)
            };
            let objects = random_dag(&mut rng, count);
            let mut store: Store = HashMap::new();
            let mut flags: HashMap<ObjectId, bool> = HashMap::new();
            let mut order: Vec<usize> = (0..objects.len()).collect();
            // Shuffle.
            for i in (1..order.len()).rev() {
                let j = rng.random_range(0..=i);
                order.swap(i, j);
            }
            let mut at = 0usize;
            let mut step = 0usize;
            while at < order.len() {
                let take = rng
                    .random_range(1..=12)
                    .min(order.len() - at);
                let batch_indices: Vec<usize> = order[at..at + take].to_vec();
                at += take;
                let new: Vec<crate::objects::Verified> = batch_indices
                    .iter()
                    .map(|index| objects[*index].clone())
                    .collect();
                let known: HashMap<ObjectId, Known> = store
                    .iter()
                    .map(|(id, (facts, _))| {
                        (
                            *id,
                            Known {
                                facts: *facts,
                                complete: flags.get(id).copied().unwrap_or(false),
                            },
                        )
                    })
                    .collect();
                let computed = batch_complete(&new, &known);
                for (index, complete) in batch_indices.iter().zip(computed) {
                    let checked = &objects[*index];
                    store.insert(checked.id, (checked.facts, checked.edges.clone()));
                    flags.insert(checked.id, complete);
                }
                // Sometimes let a lazy walk mark what it can, as CheckObjects does.
                if rng.random_bool(0.5) {
                    let root = batch_indices[rng.random_range(0..batch_indices.len())];
                    let outcome = drive(
                        ClosureWalk::new(&[objects[root].id], None),
                        &store,
                        Some(&flags),
                    );
                    if outcome.clean() {
                        for id in outcome.newly_complete {
                            flags.insert(id, true);
                        }
                    }
                }
                for id in flags.keys().copied().collect::<Vec<_>>() {
                    let expected = full_walk_clean(&store, id);
                    let actual = flags[&id];
                    assert_eq!(
                        actual, expected,
                        "seed {seed}, batch {step}, object {}: flag {actual} but a full walk says {expected}",
                        id.hex()
                    );
                }
                step += 1;
            }
        }
    }
}
