//! The closure walk, as a sans-IO state machine (ADR 0127 decision 7; ADR
//! 0129 decision 1).

use reef_objects::ObjectId;

use crate::objects::{Edge, Expect, Facts};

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
    budget: Option<usize>,
    used: usize,
    roots: std::collections::HashSet<ObjectId>,
    to_fetch: Vec<ObjectId>,
    queued: std::collections::HashSet<ObjectId>,
    awaiting: std::collections::HashSet<ObjectId>,
    nodes: std::collections::HashMap<ObjectId, Node>,
    pending: std::collections::HashMap<ObjectId, Vec<Expect>>,
    expand_queue: Vec<ObjectId>,
    expanded: std::collections::HashSet<ObjectId>,
    visited_set: std::collections::HashSet<ObjectId>,
    visited: Vec<ObjectId>,
    missing: Vec<ObjectId>,
    missing_set: std::collections::HashSet<ObjectId>,
    invalid: Vec<ObjectId>,
    invalid_set: std::collections::HashSet<ObjectId>,
    exhausted: bool,
}

impl ClosureWalk {
    /// Starts a walk from `roots`, fetching at most `budget` objects when set.
    pub fn new(roots: &[ObjectId], budget: Option<usize>) -> ClosureWalk {
        let mut walk = ClosureWalk {
            budget,
            used: 0,
            roots: std::collections::HashSet::new(),
            to_fetch: Vec::new(),
            queued: std::collections::HashSet::new(),
            awaiting: std::collections::HashSet::new(),
            nodes: std::collections::HashMap::new(),
            pending: std::collections::HashMap::new(),
            expand_queue: Vec::new(),
            expanded: std::collections::HashSet::new(),
            visited_set: std::collections::HashSet::new(),
            visited: Vec::new(),
            missing: Vec::new(),
            missing_set: std::collections::HashSet::new(),
            invalid: Vec::new(),
            invalid_set: std::collections::HashSet::new(),
            exhausted: false,
        };
        for root in roots {
            if special(*root) {
                continue;
            }
            if walk.roots.insert(*root) {
                walk.request(*root);
            }
        }
        walk
    }

    fn request(&mut self, id: ObjectId) {
        if self.nodes.contains_key(&id) || self.queued.contains(&id) {
            return;
        }
        if let Some(budget) = self.budget
            && self.used >= budget
        {
            self.exhausted = true;
            return;
        }
        self.used += 1;
        self.queued.insert(id);
        self.to_fetch.push(id);
    }

    fn add_missing(&mut self, id: ObjectId) {
        if self.missing_set.insert(id) {
            self.missing.push(id);
        }
    }

    fn add_invalid(&mut self, id: ObjectId) {
        if self.invalid_set.insert(id) {
            self.invalid.push(id);
        }
    }

    fn visit_and_expand(&mut self, id: ObjectId) {
        if self.visited_set.insert(id) {
            self.visited.push(id);
        }
        if self.expanded.insert(id) {
            self.expand_queue.push(id);
        }
    }

    fn process_expand(&mut self) {
        while let Some(id) = self.expand_queue.pop() {
            let Some(node) = self.nodes.get(&id).cloned() else {
                continue;
            };
            if node.complete {
                continue;
            }
            let Some(edges) = node.edges else {
                continue;
            };
            for edge in edges {
                let child = edge.id;
                if let Some(child_node) = self.nodes.get(&child).cloned() {
                    if !crate::objects::satisfies(edge.expect, &child_node.facts) {
                        self.add_invalid(child);
                    } else if !child_node.complete {
                        self.visit_and_expand(child);
                    }
                } else if self.missing_set.contains(&child) {
                    // Already recorded missing by its own edge or as a root.
                } else {
                    self.pending.entry(child).or_default().push(edge.expect);
                    self.request(child);
                }
            }
        }
    }

    /// The next round's ids to fetch, or `None` when the walk is done.
    pub fn wants(&mut self) -> Option<Vec<ObjectId>> {
        if !self.awaiting.is_empty() {
            return None;
        }
        if self.to_fetch.is_empty() {
            return None;
        }
        let ids = std::mem::take(&mut self.to_fetch);
        self.awaiting = ids.iter().copied().collect();
        Some(ids)
    }

    /// Supplies the node for one id `wants` returned; `None` when not stored.
    pub fn feed(&mut self, id: ObjectId, node: Option<Node>) {
        self.awaiting.remove(&id);
        self.queued.remove(&id);
        match node {
            None => {
                self.add_missing(id);
                self.pending.remove(&id);
            }
            Some(node) => {
                let complete = node.complete;
                let facts = node.facts;
                self.nodes.insert(id, node);
                if let Some(checks) = self.pending.remove(&id) {
                    for expect in checks {
                        if !crate::objects::satisfies(expect, &facts) {
                            self.add_invalid(id);
                        } else if !complete {
                            self.visit_and_expand(id);
                        }
                    }
                }
                if self.roots.contains(&id) && !complete {
                    self.visit_and_expand(id);
                }
                self.process_expand();
            }
        }
    }

    /// Finishes the walk.
    pub fn finish(self) -> WalkOutcome {
        let clean = self.missing.is_empty() && self.invalid.is_empty() && !self.exhausted;
        WalkOutcome {
            missing: self.missing,
            invalid: self.invalid,
            newly_complete: if clean { self.visited } else { Vec::new() },
            exhausted: self.exhausted,
        }
    }
}

fn special(id: ObjectId) -> bool {
    id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE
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
    use crate::objects::{Known, batch_complete, verify};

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
        while let Some(ids) = walk.wants() {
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
        assert!(
            !outcome.clean(),
            "a parent without its child is not complete"
        );
        assert_eq!(outcome.missing, vec![blob_id]);
        assert_eq!(outcome.newly_complete.len(), 0);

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
        assert_eq!(outcome.newly_complete.len(), 0);
        let full = drive(ClosureWalk::new(&[tip], Some(100)), &store, None);
        assert!(!full.exhausted);
        assert!(full.clean());
        assert_eq!(full.newly_complete.len(), 5);
    }

    /// Builds a random DAG of `count` valid objects covering every kind, in
    /// dependency order.
    #[allow(
        clippy::too_many_lines,
        reason = "one generator of every object kind for the property test"
    )]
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
                1 => encode(&Object::Symlink(format!("link-{index}").as_bytes())),
                2 => {
                    let choices: Vec<usize> = chunks
                        .iter()
                        .filter(|(level, _)| *level == 0)
                        .map(|(_, idx)| *idx)
                        .collect();
                    if !blobs.is_empty() && (!choices.is_empty() && rng.random_bool(0.35)) {
                        let level = 1u8;
                        let mut children = Vec::new();
                        let take = rng.random_range(2..=3);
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
                        let take = rng.random_range(2..=4);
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
                    let names: Vec<String> = (0..take)
                        .map(|position| format!("e{position:02}"))
                        .collect();
                    for name in &names {
                        let value = if all.is_empty() {
                            EntryValue::Tree(ObjectId::EMPTY_TREE)
                        } else {
                            let source = rng.random_range(0..all.len());
                            match all[source].facts.kind {
                                Kind::Blob | Kind::ChunkList => {
                                    let size = all[source]
                                        .facts
                                        .content_size
                                        .unwrap_or(0)
                                        .saturating_add(u64::from(rng.random_bool(0.05)));
                                    EntryValue::File {
                                        id: all[source].id,
                                        executable: false,
                                        size,
                                    }
                                }
                                Kind::Symlink => EntryValue::Symlink(all[source].id),
                                Kind::Tree | Kind::Commit => EntryValue::Tree(all[source].id),
                            }
                        };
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
                let take = rng.random_range(1..=12).min(order.len() - at);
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
                // Let lazy walks mark what they can, as CheckObjects does.
                for id in flags
                    .iter()
                    .filter_map(|(id, complete)| (!*complete).then_some(*id))
                    .collect::<Vec<_>>()
                {
                    let outcome = drive(ClosureWalk::new(&[id], None), &store, Some(&flags));
                    if outcome.clean() {
                        for newly in outcome.newly_complete {
                            flags.insert(newly, true);
                        }
                    }
                }
                for id in flags.keys().copied().collect::<Vec<_>>() {
                    let expected = full_walk_clean(&store, id);
                    let actual = flags[&id];
                    assert_eq!(
                        actual,
                        expected,
                        "seed {seed}, batch {step}, object {}: flag {actual} but a full walk says {expected}",
                        id.hex()
                    );
                }
                step += 1;
            }
        }
    }
}
