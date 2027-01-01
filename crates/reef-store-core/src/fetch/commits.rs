//! The `FetchCommits` plan (ADR 0127 decision 8).
//!
//! The plan is the commits that a want reaches and no have does, ordered by
//! (generation, id). The walk goes down from the wants and the haves together,
//! highest generation first. A parent's generation is lower than its child's,
//! so every descendant of a commit has been passed when the walk comes to it,
//! and which side reached it is settled. So the walk forgets what it passes,
//! and stops once nothing ahead of it is wanted and not had: what lies below is
//! had too. Where commits are fed with their generations, a plan costs what it
//! sends and what the haves reach above that, not the history.

use std::collections::{BinaryHeap, HashMap, HashSet};

use reef_objects::ObjectId;

use super::ValidFetchCommits;

/// Which side of the request reached an id. One that a have reaches is not
/// sent, and a commit passes on to its parents only that.
const WANTED: u8 = 1;
const HAD: u8 = 2;

/// The most commits one call of [`CommitPlanner::wants`] passes or numbers.
const STEPS: usize = 4_096;

/// What the planner was told an id is.
enum Row {
    Commit {
        parents: Box<[ObjectId]>,
        /// The longest path from the root. The planner computes it where the
        /// store has none.
        generation: Option<u64>,
    },
    /// Stored, and not a commit.
    Other,
    /// Not stored.
    Missing,
}

/// The `FetchCommits` plan, as a sans-IO state machine.
pub struct CommitPlanner {
    wants_input: Vec<ObjectId>,
    haves_input: Vec<ObjectId>,
    /// What was fed and the walk has not passed.
    rows: HashMap<ObjectId, Row>,
    /// What the parent lists of `rows` hold.
    lists: usize,
    /// Ids to be fed: those of `to_fetch`, and those handed out.
    asked: HashSet<ObjectId>,
    to_fetch: Vec<ObjectId>,
    /// Commits fed without a generation, whose ancestors are read down to
    /// commits that have one.
    unnumbered: Vec<ObjectId>,
    /// Which side reached what the walk has reached and not passed.
    marks: HashMap<ObjectId, u8>,
    /// How many of `marks` are wanted and not had.
    open: usize,
    /// The marked commits, the highest (generation, id) first.
    queue: BinaryHeap<(u64, ObjectId)>,
    /// The marked ids whose rows are still to be fed.
    unqueued: Vec<ObjectId>,
    /// Whether the wants and haves have their marks.
    seeded: bool,
    /// The commits to send, the highest (generation, id) first.
    order: Vec<ObjectId>,
    /// Parents to send that are not commits. Their generation is 0.
    others: HashSet<ObjectId>,
    missing: Vec<ObjectId>,
    unknown_haves: Vec<ObjectId>,
}

/// A finished commit plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitPlan {
    /// Commits to send, ordered by (generation, id).
    pub order: Vec<ObjectId>,
    /// Wants the store does not hold.
    pub missing: Vec<ObjectId>,
    /// Haves the store does not know.
    pub unknown_haves: Vec<ObjectId>,
}

impl CommitPlanner {
    /// Starts a plan for `request`.
    pub fn new(request: &ValidFetchCommits) -> CommitPlanner {
        let mut planner = CommitPlanner {
            wants_input: request.wants.clone(),
            haves_input: request.haves.clone(),
            rows: HashMap::new(),
            lists: 0,
            asked: HashSet::new(),
            to_fetch: Vec::new(),
            unnumbered: Vec::new(),
            marks: HashMap::new(),
            open: 0,
            queue: BinaryHeap::new(),
            unqueued: Vec::new(),
            seeded: false,
            order: Vec::new(),
            others: HashSet::new(),
            missing: Vec::new(),
            unknown_haves: Vec::new(),
        };
        for id in request.wants.iter().chain(&request.haves) {
            if *id != ObjectId::ROOT_COMMIT {
                planner.load(*id);
            }
        }
        planner
    }

    /// About what the plan holds in memory, and finishing it takes.
    pub fn held_bytes(&self) -> usize {
        const ID: usize = size_of::<ObjectId>();
        self.rows.capacity() * size_of::<(ObjectId, Row)>()
            + self.lists
            + (self.asked.capacity() + self.marks.capacity()) * (ID + 2)
            + (self.to_fetch.capacity() + self.unnumbered.capacity() + self.unqueued.capacity())
                * ID
            + self.queue.capacity() * size_of::<(u64, ObjectId)>()
            + self.order.capacity() * ID
            + self.others.capacity() * 3 * ID
    }

    /// The next round's ids to feed, or `None` when the plan is made. A round
    /// with no ids asks to be called again: one call does a bounded share of
    /// the work.
    pub fn wants(&mut self) -> Option<Vec<ObjectId>> {
        if self.is_awaiting() {
            return None;
        }
        if !self.seeded && !self.to_fetch.is_empty() {
            return Some(std::mem::take(&mut self.to_fetch));
        }
        let mut steps = 0;
        loop {
            if self.is_made() {
                return None;
            }
            if !self.to_fetch.is_empty() {
                return Some(std::mem::take(&mut self.to_fetch));
            }
            if steps >= STEPS {
                return Some(Vec::new());
            }
            if !self.unnumbered.is_empty() {
                steps += self.number(STEPS - steps);
                continue;
            }
            if !self.seeded {
                self.seed();
                continue;
            }
            if !self.unqueued.is_empty() {
                for id in std::mem::take(&mut self.unqueued) {
                    self.place(id);
                }
                continue;
            }
            // One generation at a time: none of it is an ancestor of another,
            // and the parents of all of it are placed before the next.
            let level = self.queue.peek()?.0;
            while let Some((_, id)) = self.queue.peek().filter(|(at, _)| *at == level).copied() {
                self.queue.pop();
                self.pass(id);
                steps += 1;
            }
        }
    }

    /// Supplies one commit's parents and stored generation; `None` when the
    /// id is not a stored commit.
    pub fn feed(&mut self, id: ObjectId, commit: Option<(Vec<ObjectId>, Option<u64>)>) {
        let Some((mut parents, generation)) = commit else {
            self.know(id, Row::Missing);
            return;
        };
        parents.retain(|parent| *parent != ObjectId::ROOT_COMMIT);
        if generation.is_none() {
            self.unnumbered.push(id);
            for parent in &parents {
                self.load(*parent);
            }
        }
        let parents = parents.into_boxed_slice();
        self.lists += size_of_val(&*parents);
        self.know(
            id,
            Row::Commit {
                parents,
                generation,
            },
        );
    }

    /// Supplies that `id` is stored but is not a commit (a commit whose parent
    /// id names a blob or tree, or a have of another kind, still plans as the
    /// old fetch did).
    pub fn feed_other(&mut self, id: ObjectId) {
        self.know(id, Row::Other);
    }

    /// Finishes the plan.
    pub fn finish(mut self) -> CommitPlan {
        debug_assert!(
            !self.is_awaiting() && self.is_made(),
            "CommitPlanner finished with unanswered wants"
        );
        let mut others: Vec<ObjectId> = self.others.into_iter().collect();
        others.sort_unstable_by(|a, b| b.cmp(a));
        self.order.append(&mut others);
        self.order.reverse();
        CommitPlan {
            order: self.order,
            missing: self.missing,
            unknown_haves: self.unknown_haves,
        }
    }

    /// Whether the walk needs no more: nothing ahead of it is wanted and not
    /// had. A parent that is not a commit is sent however a have reaches it,
    /// so one that a want has reached is dealt with first, once it is fed.
    fn is_made(&self) -> bool {
        let owed = |id: &ObjectId| {
            !matches!(self.rows.get(id), Some(Row::Commit { .. }))
                && self.marks.get(id).is_some_and(|mark| mark & WANTED != 0)
        };
        self.seeded && self.open == 0 && !self.unqueued.iter().any(owed)
    }

    /// Has `id` asked for, unless it is known or asked for.
    fn load(&mut self, id: ObjectId) {
        if !self.rows.contains_key(&id) && self.asked.insert(id) {
            self.to_fetch.push(id);
        }
    }

    /// Whether ids handed out are still to be fed.
    fn is_awaiting(&self) -> bool {
        self.asked.len() > self.to_fetch.len()
    }

    fn know(&mut self, id: ObjectId, row: Row) {
        self.asked.remove(&id);
        self.rows.insert(id, row);
    }

    /// Computes generations, all that it needs having been fed, and answers
    /// how many of `most` steps it took.
    fn number(&mut self, most: usize) -> usize {
        let mut steps = 0;
        while steps < most
            && let Some(&id) = self.unnumbered.last()
        {
            steps += 1;
            let Some(Row::Commit {
                parents,
                generation: None,
            }) = self.rows.get(&id)
            else {
                self.unnumbered.pop();
                continue;
            };
            let waiting = self.unnumbered.len();
            let mut highest = 0;
            for parent in parents {
                match self.rows.get(parent) {
                    Some(Row::Commit {
                        generation: Some(generation),
                        ..
                    }) => highest = highest.max(*generation),
                    Some(Row::Commit { .. }) => self.unnumbered.push(*parent),
                    _ => {}
                }
            }
            // An id is the hash of what names its parents, so none is under
            // itself.
            if self.unnumbered.len() == waiting {
                if let Some(Row::Commit { generation, .. }) = self.rows.get_mut(&id) {
                    *generation = Some(highest + 1);
                }
                self.unnumbered.pop();
            }
        }
        steps
    }

    /// Marks the wants and the haves, and lists those that are no commits.
    fn seed(&mut self) {
        self.seeded = true;
        for (ids, side) in [
            (std::mem::take(&mut self.wants_input), WANTED),
            (std::mem::take(&mut self.haves_input), HAD),
        ] {
            for id in ids {
                if matches!(self.rows.get(&id), Some(Row::Commit { .. })) {
                    self.reach(id, side);
                } else if side == WANTED {
                    self.missing.push(id);
                } else {
                    self.unknown_haves.push(id);
                }
            }
        }
    }

    /// Marks `id` as reached from `side`.
    fn reach(&mut self, id: ObjectId, side: u8) {
        if let Some(mark) = self.marks.get_mut(&id) {
            let was = *mark;
            *mark |= side;
            if was == WANTED && *mark != WANTED {
                self.open -= 1;
            }
            return;
        }
        self.marks.insert(id, side);
        if side == WANTED {
            self.open += 1;
        }
        match self.rows.get(&id) {
            // Placed once its generation is computed.
            Some(Row::Commit {
                generation: None, ..
            }) => self.unqueued.push(id),
            Some(_) => self.place(id),
            None => {
                self.load(id);
                self.unqueued.push(id);
            }
        }
    }

    /// Queues a marked commit. What is no commit has no parents to pass on to,
    /// so it is done with at once.
    fn place(&mut self, id: ObjectId) {
        match self.rows.get(&id) {
            Some(Row::Commit {
                generation: Some(generation),
                ..
            }) => self.queue.push((*generation, id)),
            row => {
                let other = matches!(row, Some(Row::Other));
                let mark = self.marks.remove(&id).unwrap_or(0);
                if mark == WANTED {
                    self.open -= 1;
                }
                if other && mark & WANTED != 0 {
                    self.others.insert(id);
                }
            }
        }
    }

    /// Settles a commit whose descendants have all been passed, and forgets
    /// it.
    fn pass(&mut self, id: ObjectId) {
        let mark = self.marks.remove(&id).unwrap_or(0);
        if mark == WANTED {
            self.open -= 1;
            self.order.push(id);
        }
        let Some(Row::Commit { parents, .. }) = self.rows.remove(&id) else {
            return;
        };
        self.lists -= size_of_val(&*parents);
        let side = if mark & HAD == 0 { WANTED } else { HAD };
        for parent in parents {
            self.reach(parent, side);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored or absent id of a test's graph. Each names only earlier ones.
    enum Node {
        Commit(Vec<usize>),
        Other,
        Missing,
    }

    struct Graph {
        ids: Vec<ObjectId>,
        nodes: Vec<Node>,
        /// Whether the store holds each commit's generation.
        stored: Vec<bool>,
    }

    impl Graph {
        /// The longest path from the root to each commit; 0 for the rest.
        fn generations(&self) -> Vec<u64> {
            let mut generations: Vec<u64> = Vec::new();
            for node in &self.nodes {
                generations.push(match node {
                    Node::Commit(parents) => {
                        1 + parents.iter().map(|&p| generations[p]).max().unwrap_or(0)
                    }
                    Node::Other | Node::Missing => 0,
                });
            }
            generations
        }

        /// The plan as ADR 0127 decision 8 reads: what a want reaches and no
        /// have does, by (generation, id), from the whole ancestry.
        fn planned_in_full(&self, wants: &[usize], haves: &[usize]) -> CommitPlan {
            let commit = |n: usize| matches!(self.nodes[n], Node::Commit(_));
            let roots = |of: &[usize]| of.iter().copied().filter(|&n| commit(n)).collect();
            let parents = |n: usize| match &self.nodes[n] {
                Node::Commit(parents) => parents.as_slice(),
                Node::Other | Node::Missing => &[],
            };
            // Only a commit is ever had: a parent that is none is sent.
            let mut had = vec![false; self.nodes.len()];
            let mut stack: Vec<usize> = roots(haves);
            while let Some(n) = stack.pop() {
                if commit(n) && !had[n] {
                    had[n] = true;
                    stack.extend(parents(n));
                }
            }
            let mut wanted = vec![false; self.nodes.len()];
            let mut stack: Vec<usize> = roots(wants);
            while let Some(n) = stack.pop() {
                if !had[n] && !wanted[n] {
                    wanted[n] = true;
                    stack.extend(parents(n));
                }
            }
            let generations = self.generations();
            let mut order: Vec<usize> = (0..self.nodes.len())
                .filter(|&n| wanted[n] && !matches!(self.nodes[n], Node::Missing))
                .collect();
            order.sort_by_key(|&n| (generations[n], self.ids[n]));
            let not_commits = |roots: &[usize]| {
                roots
                    .iter()
                    .filter(|&&n| !commit(n))
                    .map(|&n| self.ids[n])
                    .collect()
            };
            CommitPlan {
                order: order.into_iter().map(|n| self.ids[n]).collect(),
                missing: not_commits(wants),
                unknown_haves: not_commits(haves),
            }
        }

        /// What the planner makes, and how many ids it asked for.
        fn planned(&self, wants: &[usize], haves: &[usize]) -> (CommitPlan, usize) {
            let named = |roots: &[usize]| roots.iter().map(|&n| self.ids[n]).collect();
            let valid = ValidFetchCommits {
                repository: "r".to_owned(),
                wants: named(wants),
                haves: named(haves),
                resume: None,
                fingerprint: crate::tokens::fingerprint(&[]),
            };
            let numbers: HashMap<ObjectId, usize> = self
                .ids
                .iter()
                .enumerate()
                .map(|(n, id)| (*id, n))
                .collect();
            let generations = self.generations();
            let mut planner = CommitPlanner::new(&valid);
            let mut asked = 0;
            while let Some(ids) = planner.wants() {
                asked += ids.len();
                for id in ids {
                    let n = numbers[&id];
                    match &self.nodes[n] {
                        Node::Commit(parents) => {
                            let parents = parents.iter().map(|&p| self.ids[p]).collect();
                            let generation = self.stored[n].then(|| generations[n]);
                            planner.feed(id, Some((parents, generation)));
                        }
                        Node::Other => planner.feed_other(id),
                        Node::Missing => planner.feed(id, None),
                    }
                }
            }
            (planner.finish(), asked)
        }
    }

    fn id(n: usize) -> ObjectId {
        ObjectId::of(&n.to_le_bytes())
    }

    /// A line of `length` commits with their generations, and `side` more that
    /// branch from the commit at `from`.
    fn line(length: usize, from: usize, side: usize) -> Graph {
        let mut nodes: Vec<Node> = (0..length)
            .map(|n| Node::Commit(n.checked_sub(1).into_iter().collect()))
            .collect();
        for n in length..length + side {
            let parent = if n == length { from } else { n - 1 };
            nodes.push(Node::Commit(vec![parent]));
        }
        Graph {
            ids: (0..nodes.len()).map(id).collect(),
            stored: vec![true; nodes.len()],
            nodes,
        }
    }

    /// `SplitMix64`: the graphs are the same on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            usize::try_from((z ^ (z >> 31)) % bound as u64).unwrap_or(0)
        }
    }

    fn random_graph(random: &mut Random) -> Graph {
        let length = 1 + random.below(40);
        // Out of 8: how often a generation is stored.
        let stored = [0, 1, 4, 7, 8][random.below(5)];
        // Mostly long lines with merges, sometimes bushes.
        let reach = 1 + random.below(8);
        let nodes: Vec<Node> = (0..length)
            .map(|n| match random.below(20) {
                0 => Node::Other,
                1 => Node::Missing,
                _ => {
                    let parents = if n == 0 {
                        0
                    } else {
                        [0, 1, 1, 1, 2, 3][random.below(6)]
                    };
                    Node::Commit(
                        (0..parents)
                            .map(|_| n - 1 - random.below(n.min(reach)))
                            .collect(),
                    )
                }
            })
            .collect();
        Graph {
            ids: (0..length).map(id).collect(),
            stored: (0..length).map(|_| random.below(8) < stored).collect(),
            nodes,
        }
    }

    #[test]
    fn a_plan_that_stops_at_the_haves_is_the_plan_of_the_whole_ancestry() {
        let mut random = Random(811);
        for case in 0..30_000 {
            let graph = random_graph(&mut random);
            let mut some = || {
                (0..random.below(4))
                    .map(|_| random.below(graph.nodes.len()))
                    .collect::<Vec<usize>>()
            };
            let (wants, haves) = (some(), some());
            let (got, _) = graph.planned(&wants, &haves);
            assert_eq!(got, graph.planned_in_full(&wants, &haves), "case {case}");
        }
    }

    #[test]
    fn one_new_commit_asks_for_no_more_on_a_long_history() {
        let graph = line(100_000, 0, 0);
        let (plan, asked) = graph.planned(&[99_999], &[99_998]);
        assert_eq!(plan.order, vec![id(99_999)]);
        assert_eq!(asked, 2);
    }

    /// A branch from the start of a long history, beside a have at its tip: the
    /// walk goes down to the branch point and holds none of what it passed.
    #[test]
    fn an_old_branch_sends_only_itself_and_holds_little() {
        let graph = line(100_000, 4, 3);
        let (plan, _) = graph.planned(&[100_002], &[99_999]);
        assert_eq!(plan.order, vec![id(100_000), id(100_001), id(100_002)]);

        let valid = ValidFetchCommits {
            repository: "r".to_owned(),
            wants: vec![id(100_002)],
            haves: vec![id(99_999)],
            resume: None,
            fingerprint: crate::tokens::fingerprint(&[]),
        };
        let numbers: HashMap<ObjectId, usize> = graph
            .ids
            .iter()
            .enumerate()
            .map(|(n, id)| (*id, n))
            .collect();
        let generations = graph.generations();
        let mut planner = CommitPlanner::new(&valid);
        let mut most = 0;
        while let Some(ids) = planner.wants() {
            for id in ids {
                let n = numbers[&id];
                let Node::Commit(parents) = &graph.nodes[n] else {
                    panic!("a line of commits");
                };
                let parents = parents.iter().map(|&p| graph.ids[p]).collect();
                planner.feed(id, Some((parents, Some(generations[n]))));
            }
            most = most.max(planner.held_bytes());
        }
        assert!(most < 16 << 10, "{most} bytes held");
    }
}
