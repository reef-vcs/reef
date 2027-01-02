//! The `FetchCommits` plan (ADR 0127 decision 8).
//!
//! The plan is the commits that a want reaches and no have does, ordered by
//! (generation, id). The walk goes down from the wants and the haves together,
//! highest generation first. A parent's generation is lower than its child's,
//! so every descendant of a commit has been passed when the walk comes to it,
//! and which side reached it is settled. So the walk forgets what it passes,
//! and stops once nothing ahead of it is wanted and not had: what lies below is
//! had too. Where commits are fed with their generations, a plan costs what it
//! sends and what the haves reach above that, not the history. A request with
//! no have stops nowhere, so it walks as [`whole`] does.

use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use reef_objects::ObjectId;

use super::ValidFetchCommits;

mod whole;
use whole::Whole;

/// Which side of the request reached an id. One that a have reaches is not
/// sent, and a commit passes on to its parents only that.
const WANTED: u8 = 1;
const HAD: u8 = 2;

/// About the most commits and parents one call of [`CommitPlanner::wants`]
/// passes or numbers.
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
    unqueued: VecDeque<ObjectId>,
    /// Whether the wants and haves have their marks.
    seeded: bool,
    /// The plan of a request with no have the store holds a commit for.
    whole: Option<Whole>,
    /// The generation the walk down to the haves is at.
    at: Option<u64>,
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
            unqueued: VecDeque::new(),
            seeded: false,
            whole: request.haves.is_empty().then(Whole::default),
            at: None,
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
            + self.whole.as_ref().map_or(0, Whole::held_bytes)
    }

    /// Whether the plan is everything the wants reach, so that it needs no
    /// order while it walks.
    pub(super) fn is_whole(&self) -> bool {
        self.whole.is_some()
    }

    /// The generation the walk down to the haves is at.
    pub(super) fn at(&self) -> Option<u64> {
        self.at
    }

    /// Whether `id` was fed and the walk has not passed it.
    pub(super) fn holds(&self, id: &ObjectId) -> bool {
        self.rows.contains_key(id)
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
            if self.seeded && self.is_whole() {
                return self.walk_whole();
            }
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
            self.at = Some(level);
            while steps < STEPS
                && let Some((_, id)) = self.queue.peek().filter(|(at, _)| *at == level).copied()
            {
                self.queue.pop();
                steps += self.pass(id);
            }
        }
    }

    /// [`CommitPlanner::wants`] of a plan with nothing to stop at: passes
    /// what was fed before that was known, then asks for all of the parents
    /// named since at once. What is fed after is passed as it arrives.
    fn walk_whole(&mut self) -> Option<Vec<ObjectId>> {
        let mut steps = 0;
        while steps < STEPS
            && let Some(id) = self.unqueued.pop_front()
        {
            steps += self.pass_whole(id);
        }
        if let Some(whole) = &mut self.whole {
            whole.forget();
        }
        if !self.unqueued.is_empty() {
            return Some(Vec::new());
        }
        let ids = std::mem::take(&mut self.to_fetch);
        (!ids.is_empty()).then_some(ids)
    }

    /// Passes a reached id that has been fed, and answers what that cost.
    fn pass_whole(&mut self, id: ObjectId) -> usize {
        let Some(whole) = &mut self.whole else {
            return 1;
        };
        let (parents, generation) = match self.rows.remove(&id) {
            Some(Row::Commit {
                parents,
                generation,
            }) => (parents, generation),
            // Kept, so that it is not asked for again.
            Some(row) => {
                whole.drop_reached(&id);
                if matches!(row, Row::Other) {
                    self.others.insert(id);
                }
                self.rows.insert(id, row);
                return 1;
            }
            None => return 1,
        };
        self.lists -= size_of_val(&*parents);
        let bound = whole.pass(id, &parents, generation);
        for parent in &parents {
            self.reach_whole(*parent, bound);
        }
        parents.len().max(1)
    }

    /// Reaches `id` from a child whose generation is at most `bound`.
    fn reach_whole(&mut self, id: ObjectId, bound: u32) {
        let Some(whole) = &mut self.whole else {
            return;
        };
        if !whole.reach(id, bound) {
            return;
        }
        if self.rows.contains_key(&id) {
            self.unqueued.push_back(id);
        } else {
            self.load(id);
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
        if generation.is_none() && !self.is_whole() {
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
        let order = if let Some(whole) = self.whole {
            let mut order = whole.finish();
            order.reserve_exact(others.len());
            order.splice(0..0, others.into_iter().rev());
            order
        } else {
            self.order.append(&mut others);
            self.order.reverse();
            self.order
        };
        CommitPlan {
            order,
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
        if self.is_whole() {
            return self.seeded && self.unqueued.is_empty() && self.to_fetch.is_empty();
        }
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
        // With nothing to stop at there is no order to wait for, and no row
        // to hold.
        if self.seeded && self.whole.as_ref().is_some_and(|w| w.is_reached(&id)) {
            self.pass_whole(id);
        }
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
        let had = |id: &ObjectId| matches!(self.rows.get(id), Some(Row::Commit { .. }));
        if !self.haves_input.iter().any(had) {
            self.whole.get_or_insert_default();
        }
        for (ids, side) in [
            (std::mem::take(&mut self.wants_input), WANTED),
            (std::mem::take(&mut self.haves_input), HAD),
        ] {
            for id in ids {
                if matches!(self.rows.get(&id), Some(Row::Commit { .. })) {
                    if self.is_whole() {
                        self.reach_whole(id, u32::MAX);
                    } else {
                        self.reach(id, side);
                    }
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
            }) => self.unqueued.push_back(id),
            Some(_) => self.place(id),
            None => {
                self.load(id);
                self.unqueued.push_back(id);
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

    /// Settles a commit whose descendants have all been passed, forgets it,
    /// and answers what that cost.
    fn pass(&mut self, id: ObjectId) -> usize {
        let mark = self.marks.remove(&id).unwrap_or(0);
        if mark == WANTED {
            self.open -= 1;
            self.order.push(id);
        }
        let Some(Row::Commit { parents, .. }) = self.rows.remove(&id) else {
            return 1;
        };
        self.lists -= size_of_val(&*parents);
        let side = if mark & HAD == 0 { WANTED } else { HAD };
        for parent in &parents {
            self.reach(*parent, side);
        }
        parents.len().max(1)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::super::{Commit, Read, ReadAhead};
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

        fn request(&self, wants: &[usize], haves: &[usize]) -> ValidFetchCommits {
            let named = |roots: &[usize]| roots.iter().map(|&n| self.ids[n]).collect();
            ValidFetchCommits {
                repository: "r".to_owned(),
                wants: named(wants),
                haves: named(haves),
                resume: None,
                fingerprint: crate::tokens::fingerprint(&[]),
            }
        }

        fn numbers(&self) -> HashMap<ObjectId, usize> {
            let numbered = self.ids.iter().enumerate();
            numbered.map(|(n, id)| (*id, n)).collect()
        }

        /// What a store holds of the node `n`: `None` for one that is no
        /// commit.
        fn row(&self, n: usize, generations: &[u64]) -> Option<Commit> {
            let Node::Commit(parents) = &self.nodes[n] else {
                return None;
            };
            let parents = parents.iter().map(|&p| self.ids[p]).collect();
            Some((parents, self.stored[n].then(|| generations[n])))
        }

        /// What the planner makes, and how many ids it asked for.
        fn planned(&self, wants: &[usize], haves: &[usize]) -> (CommitPlan, usize) {
            let (numbers, generations) = (self.numbers(), self.generations());
            let mut planner = CommitPlanner::new(&self.request(wants, haves));
            let mut asked = 0;
            while let Some(ids) = planner.wants() {
                asked += ids.len();
                for id in ids {
                    let n = numbers[&id];
                    match self.row(n, &generations) {
                        None if matches!(self.nodes[n], Node::Other) => planner.feed_other(id),
                        row => planner.feed(id, row),
                    }
                }
            }
            (planner.finish(), asked)
        }

        /// A store's query, as [`Read`] describes it.
        fn query(
            &self,
            read: &Read,
            numbers: &HashMap<ObjectId, usize>,
            generations: &[u64],
        ) -> Vec<(ObjectId, Option<Commit>)> {
            let stored = |n: &usize| !matches!(self.nodes[*n], Node::Missing);
            let from = read.from.iter().map(|id| numbers[id]);
            let mut seen = HashSet::new();
            let mut walk: VecDeque<usize> = from.filter(|n| stored(n) && seen.insert(*n)).collect();
            let mut found = Vec::new();
            for _ in 0..read.limit {
                let Some(n) = walk.pop_front() else { break };
                if !stored(&n) {
                    continue;
                }
                let row = self.row(n, generations);
                let deep = self.stored[n] && generations[n] <= read.floor;
                if let Node::Commit(parents) = &self.nodes[n]
                    && !deep
                {
                    walk.extend(parents.iter().filter(|p| seen.insert(**p)));
                }
                found.push((self.ids[n], row));
            }
            found
        }

        /// What the planner makes with its rows a query away, and how many
        /// queries it took. The queries are as the store makes them, unless
        /// `window` sets how far the first goes and how much any answers.
        fn read_ahead(
            &self,
            wants: &[usize],
            haves: &[usize],
            window: Option<(u64, usize)>,
        ) -> (CommitPlan, usize) {
            let (numbers, generations) = (self.numbers(), self.generations());
            let request = self.request(wants, haves);
            let mut planner = CommitPlanner::new(&request);
            let mut ahead = ReadAhead::new(&request);
            if let Some((reach, most)) = window {
                (ahead.reach, ahead.most) = (reach, most);
                ahead.limit = ahead.limit.min(most);
            }
            let mut queries = 0;
            while let Some(ids) = planner.wants() {
                for read in ahead.reads(&planner, &ids) {
                    queries += 1;
                    assert!(queries < 100_000, "the queries do not end");
                    let found = self.query(&read, &numbers, &generations);
                    ahead.answered(&planner, &read, found);
                }
                for id in ids {
                    match ahead.take(id) {
                        Some(Some(commit)) => planner.feed(id, Some(commit)),
                        Some(None) => planner.feed_other(id),
                        None => planner.feed(id, None),
                    }
                }
            }
            (planner.finish(), queries)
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
            let full = graph.planned_in_full(&wants, &haves);
            assert_eq!(got, full, "case {case}");
            // Small queries, so that a plan takes many.
            let window = (random.below(6) as u64, 2 + random.below(8));
            let (got, _) = graph.read_ahead(&wants, &haves, Some(window));
            assert_eq!(got, full, "case {case}, window {window:?}");
        }
    }

    /// `merges` commits on a trunk, each merging a branch of 1 to `each`
    /// commits that left the trunk up to `back` merges before. The trunk's
    /// commits are listed from the tip down.
    fn merged(merges: usize, back: usize, each: usize) -> (Graph, Vec<usize>) {
        let mut random = Random(821);
        let mut nodes = vec![Node::Commit(Vec::new())];
        let mut trunk = vec![0];
        for _ in 0..merges {
            let from = trunk.len() - 1 - random.below(back.min(trunk.len()));
            let mut tip = trunk[from];
            for _ in 0..=random.below(each) {
                nodes.push(Node::Commit(vec![tip]));
                tip = nodes.len() - 1;
            }
            nodes.push(Node::Commit(vec![trunk[trunk.len() - 1], tip]));
            trunk.push(nodes.len() - 1);
        }
        trunk.reverse();
        let graph = Graph {
            ids: (0..nodes.len()).map(id).collect(),
            stored: vec![true; nodes.len()],
            nodes,
        };
        (graph, trunk)
    }

    /// Branches that left long before they were merged ask for one id at a
    /// time. The queries stay few: each starts from all that is unread near the
    /// walk, and what it answers is held until the walk passes it.
    #[test]
    fn merges_of_old_branches_take_few_queries() {
        let (graph, trunk) = merged(12_000, 2_000, 12);
        let tip = [trunk[0]];
        for (case, haves, most) in [
            ("a clone", vec![], 50),
            ("one new merge", vec![trunk[1]], 10),
            ("100 new merges", vec![trunk[100]], 10),
            ("1,000 new merges", vec![trunk[1_000]], 10),
        ] {
            let (plan, queries) = graph.read_ahead(&tip, &haves, None);
            assert_eq!(plan, graph.planned_in_full(&tip, &haves), "{case}");
            assert!(queries <= most, "{case}: {queries} queries");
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
