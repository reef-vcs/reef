//! The closure walk, as a sans-IO state machine (ADR 0127 decision 7; ADR
//! 0129 decision 1).

use reef_objects::ObjectId;

use crate::names::special;
use crate::objects::{Edge, Expect, Facts, satisfies};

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
    /// Whether the driver called `finish` while ids were still wanted or
    /// awaiting an answer; such a walk is never clean.
    pub unanswered: bool,
}

impl WalkOutcome {
    /// Whether the closure is complete: nothing missing, nothing invalid and
    /// not stopped at the budget.
    pub fn clean(&self) -> bool {
        self.missing.is_empty() && self.invalid.is_empty() && !self.exhausted && !self.unanswered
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
    /// Starts a walk from `roots`, fetching at most `budget` objects below
    /// them when set. The roots do not count: a caller may name as many as a
    /// budget holds.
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
                walk.queued.insert(*root);
                walk.to_fetch.push(*root);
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
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
            if node.complete {
                continue;
            }
            // Lent out for the loop and put back. A node is never copied: its
            // edges are as many as its bytes allow, and a parent may name one
            // child in every one of its own.
            let Some(edges) = node.edges.take() else {
                self.add_invalid(id);
                continue;
            };
            for edge in &edges {
                let child = edge.id;
                let loaded = self.nodes.get(&child);
                if let Some((facts, complete)) = loaded.map(|node| (node.facts, node.complete)) {
                    if !satisfies(edge.expect, &facts) {
                        self.add_invalid(child);
                    } else if !complete {
                        self.visit_and_expand(child);
                    }
                } else if self.missing_set.contains(&child) {
                    // Already recorded missing by its own edge or as a root.
                } else {
                    self.request(child);
                    // What the budget leaves unasked for is never fed, so
                    // nothing is kept to check it by.
                    if self.queued.contains(&child) {
                        self.pending.entry(child).or_default().push(edge.expect);
                    }
                }
            }
            if let Some(node) = self.nodes.get_mut(&id) {
                node.edges = Some(edges);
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
                debug_assert!(
                    node.complete || node.edges.is_some(),
                    "an incomplete Node must carry its edges"
                );
                let complete = node.complete;
                let facts = node.facts;
                self.nodes.insert(id, node);
                if let Some(checks) = self.pending.remove(&id) {
                    for expect in checks {
                        if !satisfies(expect, &facts) {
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

    /// The objects the walk loaded as incomplete whose closures it found
    /// whole, each after its children. It says so of one root when another's
    /// closure has a hole, where [`ClosureWalk::finish`] answers for all of
    /// them together.
    pub fn whole(&self) -> Vec<ObjectId> {
        let mut known: std::collections::HashMap<ObjectId, bool> = std::collections::HashMap::new();
        let mut whole = Vec::new();
        // An explicit stack: a commit chain is as deep as it is long.
        let mut stack: Vec<(ObjectId, bool)> = self.nodes.keys().map(|id| (*id, false)).collect();
        while let Some((id, children_known)) = stack.pop() {
            if known.contains_key(&id) {
                continue;
            }
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            if node.complete {
                known.insert(id, true);
                continue;
            }
            let edges = node.edges.as_deref();
            if !children_known {
                stack.push((id, true));
                stack.extend(
                    edges
                        .unwrap_or_default()
                        .iter()
                        .map(|edge| (edge.id, false)),
                );
                continue;
            }
            let is_whole = edges.is_some_and(|edges| {
                edges.iter().all(|edge| {
                    known.get(&edge.id) == Some(&true)
                        && self
                            .nodes
                            .get(&edge.id)
                            .is_some_and(|child| satisfies(edge.expect, &child.facts))
                })
            });
            known.insert(id, is_whole);
            if is_whole {
                whole.push(id);
            }
        }
        whole
    }

    /// Finishes the walk.
    pub fn finish(self) -> WalkOutcome {
        let unanswered = !self.to_fetch.is_empty() || !self.awaiting.is_empty();
        let clean =
            self.missing.is_empty() && self.invalid.is_empty() && !self.exhausted && !unanswered;
        WalkOutcome {
            missing: self.missing,
            invalid: self.invalid,
            newly_complete: if clean { self.visited } else { Vec::new() },
            exhausted: self.exhausted,
            unanswered,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use rand::{RngExt as _, SeedableRng as _};
    use rand_chacha::ChaCha8Rng;
    use reef_objects::{
        ChunkList, Commit, Entry, EntryValue, Kind, Object, ObjectId, Person, Tree,
    };

    use super::*;
    use crate::objects::{Edge, Facts, Known, batch_complete, verify};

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

    #[test]
    fn a_whole_closure_is_found_beside_a_holed_one() {
        let file = |name, id, size| Entry {
            name,
            value: EntryValue::File {
                id,
                executable: false,
                size,
            },
            git_mode: None,
        };
        let held = encode(&Object::Blob(b"held"));
        let held_id = ObjectId::of(&held);
        let absent = ObjectId::of(b"never stored");
        let tree = |entries| encode(&Object::Tree(Tree { entries }));
        let whole = tree(vec![file("a", held_id, 4)]);
        let holed = tree(vec![file("a", held_id, 4), file("b", absent, 1)]);
        let lying = tree(vec![file("a", held_id, 5)]);
        let mut store = Store::new();
        for bytes in [&held, &whole, &holed, &lying] {
            store.insert(
                ObjectId::of(bytes),
                crate::objects::inspect(bytes).expect("decodes"),
            );
        }
        let roots = [&whole, &holed, &lying].map(|bytes| ObjectId::of(bytes));
        let mut walk = ClosureWalk::new(&roots, None);
        while let Some(ids) = walk.wants() {
            for id in ids {
                let node = store.get(&id).map(|(facts, edges)| Node {
                    facts: *facts,
                    complete: false,
                    edges: Some(edges.clone()),
                });
                walk.feed(id, node);
            }
        }
        let mut found = walk.whole();
        found.sort_unstable_by_key(|id| *id.as_bytes());
        let mut wanted = vec![held_id, ObjectId::of(&whole)];
        wanted.sort_unstable_by_key(|id| *id.as_bytes());
        assert_eq!(found, wanted);
        assert!(!walk.finish().clean());
    }

    /// A parent whose every entry names one large tree. A walk that copies the
    /// child's edges for each of the parent's takes hours here.
    #[test]
    fn two_wide_trees_are_walked_in_the_time_of_their_edges() {
        const WIDTH: u32 = 400_000;
        let tree = Facts {
            kind: Kind::Tree,
            content_size: None,
            level: None,
        };
        let [parent, child, absent] = [b"parent".as_slice(), b"child", b"absent"].map(ObjectId::of);
        let node = |edge: Edge| Node {
            facts: tree,
            complete: false,
            edges: Some(vec![edge; WIDTH as usize]),
        };
        let started = std::time::Instant::now();
        let mut walk = ClosureWalk::new(&[child, parent], None);
        while let Some(ids) = walk.wants() {
            for id in ids {
                let found = if id == parent {
                    Some(node(Edge {
                        id: child,
                        expect: Expect::Tree,
                    }))
                } else if id == child {
                    Some(node(Edge {
                        id: absent,
                        expect: Expect::File { size: 1 },
                    }))
                } else {
                    None
                };
                walk.feed(id, found);
            }
        }
        assert_eq!(walk.whole(), Vec::new());
        assert_eq!(walk.finish().missing, vec![absent]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    /// As many roots as the budget holds, over one child, which is under it.
    #[test]
    fn the_roots_do_not_use_up_the_budget() {
        let facts = Facts {
            kind: Kind::Tree,
            content_size: None,
            level: None,
        };
        let child = ObjectId::of(b"child");
        let roots: Vec<ObjectId> = (0..100_u32)
            .map(|at| ObjectId::of(&at.to_le_bytes()))
            .collect();
        let mut walk = ClosureWalk::new(&roots, Some(roots.len()));
        while let Some(ids) = walk.wants() {
            for id in ids {
                let edges = (id != child).then_some(Edge {
                    id: child,
                    expect: Expect::Tree,
                });
                walk.feed(
                    id,
                    Some(Node {
                        facts,
                        complete: false,
                        edges: Some(edges.into_iter().collect()),
                    }),
                );
            }
        }
        assert_eq!(walk.whole().len(), roots.len() + 1);
        assert!(walk.finish().clean());
    }

    #[test]
    fn a_walk_finished_with_unanswered_wants_is_not_clean() {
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
        let (facts, edges) = crate::objects::inspect(&tree).expect("tree decodes");

        // The driver never answers the request for the child.
        let mut walk = ClosureWalk::new(&[tree_id], None);
        let first = walk.wants().expect("asks for the root");
        assert_eq!(first, vec![tree_id]);
        walk.feed(
            tree_id,
            Some(Node {
                facts,
                complete: false,
                edges: Some(edges),
            }),
        );
        let second = walk.wants().expect("asks for the child");
        assert_eq!(second, vec![blob_id]);
        let outcome = walk.finish();
        assert!(!outcome.clean(), "an unanswered want is not clean");
        assert!(outcome.unanswered);
        assert_eq!(outcome.newly_complete.len(), 0);
    }

    /// Builds a random DAG of `count` objects of every kind, in dependency
    /// order, with valid encodings whose edges sometimes violate ADR 0127
    /// decision 7's kind, size and level rules.
    #[allow(
        clippy::too_many_lines,
        reason = "one generator of every object kind for the property test"
    )]
    fn random_dag(rng: &mut ChaCha8Rng, count: usize) -> Vec<crate::objects::Verified> {
        let mut all: Vec<crate::objects::Verified> = Vec::new();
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
                    // Any earlier object as a child, any level and any positive
                    // child sizes: valid encoding, often invalid edge facts.
                    let take = rng.random_range(2..=4);
                    let level = rng.random_range(0..=2u8);
                    let mut children = Vec::new();
                    let mut total = 0u64;
                    for _ in 0..take {
                        let child = rng.random_range(0..all.len());
                        let actual = all[child].facts.content_size.unwrap_or(3).max(1);
                        let size = if rng.random_bool(0.6) {
                            actual
                        } else {
                            actual.saturating_add(rng.random_range(1..=9))
                        };
                        children.push((all[child].id, size));
                        total = total.saturating_add(size);
                    }
                    encode(&Object::ChunkList(ChunkList {
                        level,
                        total_size: total,
                        children,
                    }))
                }
                3 => {
                    let mut entries = Vec::new();
                    let take = rng.random_range(0..=5);
                    let names: Vec<String> = (0..take)
                        .map(|position| format!("e{position:02}"))
                        .collect();
                    for name in &names {
                        let source = rng.random_range(0..all.len());
                        let pick_special = rng.random_bool(0.06);
                        let value = match rng.random_range(0..3u8) {
                            0 => {
                                let id = if pick_special {
                                    ObjectId::EMPTY_TREE
                                } else {
                                    all[source].id
                                };
                                let actual = all[source].facts.content_size.unwrap_or(3).max(1);
                                let size = if rng.random_bool(0.5) {
                                    actual
                                } else {
                                    actual.saturating_add(rng.random_range(1..=9))
                                };
                                EntryValue::File {
                                    id,
                                    executable: rng.random_bool(0.2),
                                    size,
                                }
                            }
                            1 => {
                                let id = if pick_special {
                                    ObjectId::ROOT_COMMIT
                                } else {
                                    all[source].id
                                };
                                EntryValue::Symlink(id)
                            }
                            _ => {
                                let id = if pick_special {
                                    ObjectId::EMPTY_TREE
                                } else {
                                    all[source].id
                                };
                                EntryValue::Tree(id)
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
                        if rng.random_bool(0.25) {
                            parents.push(ObjectId::ROOT_COMMIT);
                        } else {
                            let pick = rng.random_range(0..all.len());
                            parents.push(all[pick].id);
                        }
                    }
                    parents.sort();
                    parents.dedup();
                    let tree = if rng.random_bool(0.2) {
                        ObjectId::EMPTY_TREE
                    } else {
                        let pick = rng.random_range(0..all.len());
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
            all.push(checked);
        }
        all
    }

    /// The oracle's copy of one object's facts, decoded from the canonical
    /// encoding without the code under test's `inspect`/`verify`.
    #[derive(Clone)]
    struct OFacts {
        kind: Kind,
        content_size: Option<u64>,
        level: Option<u8>,
    }

    /// The oracle's copy of one edge requirement (ADR 0127 decision 7).
    #[derive(Clone, Copy)]
    enum OExpect {
        Commit,
        Tree,
        Symlink,
        File(u64),
        Chunk {
            parent_level: u8,
            last: bool,
            size: u64,
        },
    }

    #[derive(Clone, Copy)]
    struct OEdge {
        id: ObjectId,
        expect: OExpect,
    }

    #[derive(Clone)]
    struct Spec {
        facts: OFacts,
        edges: Vec<OEdge>,
    }

    /// Extracts facts and edges straight from `reef_objects::decode`, apart
    /// from `crate::objects::describe` and `Verified.edges`.
    #[allow(
        clippy::too_many_lines,
        reason = "one written-out match over the five object kinds, from decode alone"
    )]
    fn oracle_spec(encoding: &[u8]) -> Spec {
        match reef_objects::decode(encoding).expect("a generated object decodes") {
            Object::Blob(bytes) => Spec {
                facts: OFacts {
                    kind: Kind::Blob,
                    content_size: Some(bytes.len() as u64),
                    level: None,
                },
                edges: Vec::new(),
            },
            Object::Symlink(_) => Spec {
                facts: OFacts {
                    kind: Kind::Symlink,
                    content_size: None,
                    level: None,
                },
                edges: Vec::new(),
            },
            Object::ChunkList(list) => {
                let count = list.children.len();
                let edges = list
                    .children
                    .iter()
                    .enumerate()
                    .map(|(index, (child, size))| OEdge {
                        id: *child,
                        expect: OExpect::Chunk {
                            parent_level: list.level,
                            last: index + 1 == count,
                            size: *size,
                        },
                    })
                    .collect();
                Spec {
                    facts: OFacts {
                        kind: Kind::ChunkList,
                        content_size: Some(list.total_size),
                        level: Some(list.level),
                    },
                    edges,
                }
            }
            Object::Tree(tree) => {
                let mut edges = Vec::new();
                for entry in &tree.entries {
                    match &entry.value {
                        EntryValue::File { id, size, .. } => edges.push(OEdge {
                            id: *id,
                            expect: OExpect::File(*size),
                        }),
                        EntryValue::Symlink(id) => edges.push(OEdge {
                            id: *id,
                            expect: OExpect::Symlink,
                        }),
                        EntryValue::Tree(id) => {
                            if *id != ObjectId::EMPTY_TREE {
                                edges.push(OEdge {
                                    id: *id,
                                    expect: OExpect::Tree,
                                });
                            }
                        }
                        EntryValue::GitSubmodule(_) => {}
                    }
                }
                Spec {
                    facts: OFacts {
                        kind: Kind::Tree,
                        content_size: None,
                        level: None,
                    },
                    edges,
                }
            }
            Object::Commit(commit) => {
                let mut edges = Vec::new();
                for parent in &commit.parents {
                    if *parent != ObjectId::ROOT_COMMIT {
                        edges.push(OEdge {
                            id: *parent,
                            expect: OExpect::Commit,
                        });
                    }
                }
                for tree in &commit.trees {
                    if *tree != ObjectId::EMPTY_TREE {
                        edges.push(OEdge {
                            id: *tree,
                            expect: OExpect::Tree,
                        });
                    }
                }
                Spec {
                    facts: OFacts {
                        kind: Kind::Commit,
                        content_size: None,
                        level: None,
                    },
                    edges,
                }
            }
        }
    }

    /// ADR 0127 decision 7's edge rules, written apart from
    /// `objects::satisfies`.
    fn oracle_satisfies(expect: OExpect, facts: &OFacts) -> bool {
        match expect {
            OExpect::Commit => facts.kind == Kind::Commit,
            OExpect::Tree => facts.kind == Kind::Tree,
            OExpect::Symlink => facts.kind == Kind::Symlink,
            OExpect::File(size) => {
                matches!(facts.kind, Kind::Blob | Kind::ChunkList)
                    && facts.content_size == Some(size)
            }
            OExpect::Chunk {
                parent_level,
                last,
                size,
            } => {
                if facts.content_size != Some(size) {
                    return false;
                }
                if parent_level == 0 {
                    facts.kind == Kind::Blob
                } else if last {
                    match facts.kind {
                        Kind::Blob => true,
                        Kind::ChunkList => facts.level.is_some_and(|level| level < parent_level),
                        _ => false,
                    }
                } else {
                    facts.kind == Kind::ChunkList
                        && facts.level.is_some_and(|level| level + 1 == parent_level)
                }
            }
        }
    }

    /// ADR 0129 decision 6's insert rule: a new object is complete when each
    /// child in this batch is complete the same way and each child stored
    /// earlier satisfies its expectation and holds a true stored flag (a
    /// stale false flag stays false until a lazy walk).
    fn oracle_batch(
        specs: &HashMap<ObjectId, Spec>,
        stored_flags: &HashMap<ObjectId, bool>,
        new_ids: &HashSet<ObjectId>,
        id: ObjectId,
        memo: &mut HashMap<ObjectId, bool>,
    ) -> bool {
        if let Some(known) = memo.get(&id) {
            return *known;
        }
        let Some(spec) = specs.get(&id) else {
            return false;
        };
        let complete = spec.edges.iter().all(|edge| {
            let Some(child) = specs.get(&edge.id) else {
                return false;
            };
            if !oracle_satisfies(edge.expect, &child.facts) {
                return false;
            }
            if new_ids.contains(&edge.id) {
                oracle_batch(specs, stored_flags, new_ids, edge.id, memo)
            } else {
                stored_flags.get(&edge.id).copied().unwrap_or(false)
            }
        });
        memo.insert(id, complete);
        complete
    }

    /// Whole stored-closure completeness, for every flag after the lazy walks.
    fn oracle_complete(
        specs: &HashMap<ObjectId, Spec>,
        id: ObjectId,
        memo: &mut HashMap<ObjectId, bool>,
    ) -> bool {
        if let Some(known) = memo.get(&id) {
            return *known;
        }
        let Some(spec) = specs.get(&id) else {
            return false;
        };
        let complete = spec.edges.iter().all(|edge| {
            let Some(child) = specs.get(&edge.id) else {
                return false;
            };
            oracle_satisfies(edge.expect, &child.facts) && oracle_complete(specs, edge.id, memo)
        });
        memo.insert(id, complete);
        complete
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the property test's generator, decision-6 oracle, lazy walks and whole-closure oracle read in order"
    )]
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
            let mut specs: HashMap<ObjectId, Spec> = HashMap::new();
            let mut flags: HashMap<ObjectId, bool> = HashMap::new();
            let mut order: Vec<usize> = (0..objects.len()).collect();
            for i in (1..order.len()).rev() {
                let j = rng.random_range(0..=i);
                order.swap(i, j);
            }
            // Some seeds leave one object unuploaded, still missing at the end.
            if rng.random_bool(0.1) && !order.is_empty() {
                let dropped = rng.random_range(0..order.len());
                order.remove(dropped);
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
                for index in &batch_indices {
                    let checked = &objects[*index];
                    store.insert(checked.id, (checked.facts, checked.edges.clone()));
                    specs.insert(checked.id, oracle_spec(&checked.encoding));
                }
                // Before any lazy walk runs, batch_complete is checked against
                // ADR 0129 decision 6's insert rule: a child in this batch
                // recurses, and a child stored earlier uses its stored flag.
                let new_ids: HashSet<ObjectId> = batch_indices
                    .iter()
                    .map(|index| objects[*index].id)
                    .collect();
                let mut batch_memo = HashMap::new();
                for (index, computed_flag) in batch_indices.iter().zip(&computed) {
                    let checked = &objects[*index];
                    let expected =
                        oracle_batch(&specs, &flags, &new_ids, checked.id, &mut batch_memo);
                    assert_eq!(
                        *computed_flag,
                        expected,
                        "seed {seed}, batch {step}, object {}: batch_complete said {computed_flag} but the decision-6 oracle says {expected}",
                        checked.id.hex()
                    );
                }
                for (index, computed_flag) in batch_indices.iter().zip(computed) {
                    flags.insert(objects[*index].id, computed_flag);
                }
                // Then let lazy walks mark what they can, as CheckObjects does,
                // and check both the walk's answer and every final flag against
                // the whole stored-closure oracle.
                let mut memo = HashMap::new();
                // One walk from every incomplete object finds each whole one,
                // whatever holes the others have.
                let incomplete: Vec<ObjectId> = flags
                    .iter()
                    .filter_map(|(id, complete)| (!*complete).then_some(*id))
                    .collect();
                let mut all = ClosureWalk::new(&incomplete, None);
                while let Some(ids) = all.wants() {
                    for id in ids {
                        let node = store.get(&id).map(|(facts, edges)| {
                            let complete = flags.get(&id) == Some(&true);
                            Node {
                                facts: *facts,
                                complete,
                                edges: (!complete).then(|| edges.clone()),
                            }
                        });
                        all.feed(id, node);
                    }
                }
                let whole: HashSet<ObjectId> = all.whole().into_iter().collect();
                for id in &incomplete {
                    assert_eq!(
                        whole.contains(id),
                        oracle_complete(&specs, *id, &mut memo),
                        "seed {seed}, batch {step}: whole() of {}",
                        id.hex()
                    );
                }
                for id in incomplete {
                    let expected = oracle_complete(&specs, id, &mut memo);
                    let outcome = drive(ClosureWalk::new(&[id], None), &store, Some(&flags));
                    assert_eq!(
                        outcome.clean(),
                        expected,
                        "seed {seed}, batch {step}, object {}: lazy walk said {} but the oracle says {expected}",
                        id.hex(),
                        outcome.clean()
                    );
                    if outcome.clean() {
                        for newly in outcome.newly_complete {
                            assert!(
                                oracle_complete(&specs, newly, &mut memo),
                                "seed {seed}, batch {step}: lazy walk completed {}, which the oracle says is incomplete",
                                newly.hex()
                            );
                            flags.insert(newly, true);
                        }
                    }
                }
                for id in flags.keys().copied().collect::<Vec<_>>() {
                    let expected = oracle_complete(&specs, id, &mut memo);
                    let actual = flags[&id];
                    assert_eq!(
                        actual,
                        expected,
                        "seed {seed}, batch {step}, object {}: flag {actual} but the oracle says {expected}",
                        id.hex()
                    );
                }
                step += 1;
            }
        }
    }
}
