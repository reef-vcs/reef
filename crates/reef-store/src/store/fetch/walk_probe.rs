//! The share of the walk limit that honest requests take, counted as a plan
//! counts it, with no database and no bucket. Each row of the tables states
//! it. A change to what a walk counts moves it, and has to be stated there,
//! where one that is past the limit shows. The rows too slow to walk each time
//! run with the rest when asked for:
//!
//! ```text
//! REEF_WALK_PROBE_FULL=1 cargo test --release -p reef-store --lib walk_probe -- --nocapture
//! ```

use std::collections::{BTreeSet, HashMap, VecDeque};

use reef_api::store::v1;
use reef_objects::{Entry, EntryValue, Kind, Object, ObjectId, Tree};
use reef_store_core::fetch::{TreeWalker, validate_fetch_objects};
use reef_store_core::objects::Facts;

use super::Round;
use crate::db::objects::Stored;
use crate::segment::SegmentId;
use crate::streams::{ROUND_COST, WALK_WORK};

/// How far a row may be from what it states, in thousandths of the limit. The
/// walks are the same on every host, and a weight doubled or halved moves some
/// row by more.
const MAY_MOVE: u64 = 5;

/// What one `PutObjects` of a push takes.
const BATCH_BYTES: usize = 3 << 20;
const BATCH_OBJECTS: usize = 4096;

/// How the objects lie in the segments.
#[derive(Clone, Copy, Debug)]
enum Layout {
    /// As a push leaves them: in the order they were made, a batch at a time,
    /// sorted by id within it. Each file has this many bytes.
    Pushed { file: u32 },
    /// Each tree alone behind this many bytes that no walk wants.
    Apart { between: u32 },
}

struct Repository {
    layout: Layout,
    rows: HashMap<ObjectId, Stored>,
    trees: HashMap<ObjectId, Vec<u8>>,
    batch: Vec<(ObjectId, Kind, u32)>,
    batch_bytes: usize,
    segments: u64,
    made: u64,
}

impl Repository {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            rows: HashMap::new(),
            trees: HashMap::new(),
            batch: Vec::new(),
            batch_bytes: 0,
            segments: 0,
            made: 0,
        }
    }

    fn put(&mut self, id: ObjectId, kind: Kind, size: u32) {
        if self.rows.contains_key(&id) {
            return;
        }
        if self.batch.len() >= BATCH_OBJECTS || self.batch_bytes + size as usize > BATCH_BYTES {
            self.seal();
        }
        self.batch.push((id, kind, size));
        self.batch_bytes += size as usize;
    }

    fn seal(&mut self) {
        if let Layout::Pushed { .. } = self.layout {
            self.batch.sort_unstable_by_key(|(id, ..)| *id);
        }
        let mut segment = [0; 16];
        segment[..8].copy_from_slice(&self.segments.to_le_bytes());
        self.segments += 1;
        let mut offset = 0;
        for (id, kind, size) in self.batch.drain(..) {
            if let Layout::Apart { between } = self.layout
                && kind == Kind::Tree
            {
                offset += between;
            }
            let facts = Facts {
                kind,
                content_size: None,
                level: None,
            };
            let row = Stored {
                facts,
                complete: true,
                segment: SegmentId(segment),
                offset,
                size,
            };
            self.rows.insert(id, row);
            offset += size;
        }
        self.batch_bytes = 0;
    }

    /// A new file, of which only the row is read.
    fn file(&mut self) -> ObjectId {
        self.made += 1;
        let id = ObjectId::of(&self.made.to_le_bytes());
        let size = match self.layout {
            Layout::Pushed { file } => file,
            Layout::Apart { .. } => 1,
        };
        self.put(id, Kind::Blob, size);
        id
    }

    fn tree(&mut self, entries: &[(String, Child)]) -> ObjectId {
        let entries = entries
            .iter()
            .map(|(name, child)| Entry {
                name,
                value: match *child {
                    Child::File(id) => EntryValue::File {
                        id,
                        executable: false,
                        size: 1,
                    },
                    Child::Tree(id) => EntryValue::Tree(id),
                },
                git_mode: None,
            })
            .collect();
        let mut bytes = Vec::new();
        Object::Tree(Tree { entries }).encode(&mut bytes);
        let id = ObjectId::of(&bytes);
        let size = u32::try_from(bytes.len()).expect("a tree under 4 GiB");
        self.put(id, Kind::Tree, size);
        self.trees.insert(id, bytes);
        id
    }
}

#[derive(Clone, Copy)]
enum Child {
    File(ObjectId),
    Tree(ObjectId),
}

/// A directory of `files` new files, named in order.
fn files(repository: &mut Repository, files: usize) -> Vec<(String, Child)> {
    (0..files)
        .map(|at| (format!("f{at:06}"), Child::File(repository.file())))
        .collect()
}

/// What a request asks for.
struct Request {
    ids: Vec<ObjectId>,
    haves: Vec<ObjectId>,
    closure: v1::Closure,
}

impl Request {
    fn files(ids: Vec<ObjectId>) -> Self {
        Self {
            ids,
            haves: Vec::new(),
            closure: v1::Closure::Files,
        }
    }
}

/// The roots of `commits` commits of a repository `depth` directories deep
/// below its root, each `width` wide. A commit changes one file in `changed`
/// of the deepest directories, going round the `leaves` there are.
fn history(
    repository: &mut Repository,
    commits: usize,
    depth: usize,
    width: usize,
    leaves: usize,
    changed: usize,
) -> Vec<ObjectId> {
    // Each level is one directory of `width` entries; the level above the
    // deepest names the `leaves` deepest ones among its files.
    let mut deepest: Vec<Vec<(String, Child)>> =
        (0..leaves).map(|_| files(repository, width)).collect();
    let mut deepest_ids: Vec<ObjectId> = deepest.iter().map(|leaf| repository.tree(leaf)).collect();
    let mut above: Vec<Vec<(String, Child)>> = (0..depth)
        .map(|level| {
            let named = if level + 1 == depth { leaves } else { 1 };
            files(repository, width.saturating_sub(named))
        })
        .collect();
    let mut next = 0;
    let mut roots = VecDeque::new();
    for _ in 0..commits {
        for _ in 0..changed {
            let leaf = next % leaves;
            let at = (next / leaves) % width;
            next += 1;
            deepest[leaf][at].1 = Child::File(repository.file());
        }
        for leaf in (next.saturating_sub(changed)..next).map(|n| n % leaves) {
            deepest_ids[leaf] = repository.tree(&deepest[leaf]);
        }
        let mut below: Vec<(String, Child)> = deepest_ids
            .iter()
            .enumerate()
            .map(|(at, id)| (format!("d{at:06}"), Child::Tree(*id)))
            .collect();
        for level in above.iter_mut().rev() {
            let mut entries = below;
            entries.extend(level.iter().cloned());
            let id = repository.tree(&entries);
            below = vec![("d000000".to_owned(), Child::Tree(id))];
        }
        let Child::Tree(root) = below[0].1 else {
            unreachable!("the last made is a tree")
        };
        roots.push_back(root);
    }
    repository.seal();
    roots.into()
}

/// The roots of `commits` commits of a repository `levels` levels of
/// directories deep, each with `dirs` directories but the deepest, and `files`
/// files. A commit changes `changed` files, picked all over it, so that a
/// clone of it reads trees that lie among files and other trees.
fn busy(
    repository: &mut Repository,
    commits: usize,
    (levels, dirs, files_each, changed): (u32, usize, usize, usize),
) -> Vec<ObjectId> {
    // The directory `at` has the directories `at * dirs + 1` and those after.
    let all = (0..levels).map(|level| dirs.pow(level)).sum();
    let mut held: Vec<Vec<(String, Child)>> =
        (0..all).map(|_| files(repository, files_each)).collect();
    let mut ids: Vec<Option<ObjectId>> = vec![None; all];
    let mut dirty = BTreeSet::from_iter(0..all);
    let mut picked = 0x9e37_79b9_7f4a_7c15_u64;
    let mut pick = |bound: usize| {
        picked ^= picked << 13;
        picked ^= picked >> 7;
        picked ^= picked << 17;
        usize::try_from(picked % bound as u64).expect("below the bound")
    };
    let mut roots = Vec::new();
    for _ in 0..commits {
        while let Some(at) = dirty.pop_last() {
            let mut entries: Vec<(String, Child)> = (1..=dirs)
                .filter_map(|child| {
                    let id = (*ids.get(at * dirs + child)?)?;
                    Some((format!("d{child:06}"), Child::Tree(id)))
                })
                .collect();
            entries.extend(held[at].iter().cloned());
            ids[at] = Some(repository.tree(&entries));
        }
        roots.push(ids[0].expect("the root was made"));
        for _ in 0..changed {
            let mut at = pick(all);
            let file = pick(files_each);
            held[at][file].1 = Child::File(repository.file());
            while dirty.insert(at) && at > 0 {
                at = (at - 1) / dirs;
            }
        }
    }
    repository.seal();
    roots
}

/// The last `new` of a history's roots, beside the 16 before them.
fn up_to_date(roots: &[ObjectId], new: usize) -> Request {
    let (old, new) = roots.split_at(roots.len() - new);
    Request {
        haves: old[old.len() - 16..].to_vec(),
        ..Request::files(new.to_vec())
    }
}

/// What the walk of `request` is counted as, and the rounds it takes.
fn walk(repository: &Repository, request: &Request) -> (u64, u64) {
    let raw = |ids: &[ObjectId]| ids.iter().map(|id| id.as_bytes().to_vec()).collect();
    let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
        repository: "0000000000000001".to_owned(),
        ids: raw(&request.ids),
        closure: request.closure.into(),
        path_prefixes: Vec::new(),
        have_ids: raw(&request.haves),
        resume_token: String::new(),
    })
    .expect("a valid fetch");
    let mut walker = TreeWalker::new(&valid);
    let mut rounds = 0;
    loop {
        while walker.next().is_some() {}
        let wanted = walker.wants();
        if wanted.is_empty() {
            return (walker.work() + rounds * ROUND_COST, rounds);
        }
        rounds += 1;
        let rows = wanted
            .iter()
            .filter_map(|id| Some((*id, *repository.rows.get(id)?)))
            .collect();
        let round = Round::of(true, wanted, &rows);
        for id in round.absent {
            walker.feed(id, None);
        }
        for id in round.leaves {
            walker.feed_leaf(id);
        }
        for id in round.chosen.into_keys() {
            walker.feed(id, repository.trees.get(&id).map(Vec::as_slice));
        }
    }
}

/// One request, and what its walk takes.
struct Row {
    name: &'static str,
    layout: Layout,
    /// What it takes of the limit today, in thousandths.
    takes: u64,
    /// Walked only when the whole table is asked for.
    slow: bool,
    build: fn(&mut Repository) -> Request,
}

const PUSHED: Layout = Layout::Pushed { file: 4 << 10 };
const PUSHED_10K: Layout = Layout::Pushed { file: 10 << 10 };
const PUSHED_20K: Layout = Layout::Pushed { file: 20 << 10 };
/// Each tree read alone, behind as much as a round reads along with it, or
/// behind little.
const FAR_APART: Layout = Layout::Apart { between: 63 << 10 };
const APART: Layout = Layout::Apart { between: 1 << 10 };

const fn row(
    name: &'static str,
    layout: Layout,
    takes: u64,
    build: fn(&mut Repository) -> Request,
) -> Row {
    Row {
        name,
        layout,
        takes,
        slow: false,
        build,
    }
}

const fn slow(mut row: Row) -> Row {
    row.slow = true;
    row
}

fn chain(repository: &mut Repository) -> Request {
    let mut root = repository.file();
    let mut child = Child::File(root);
    for _ in 0..4_000 {
        root = repository.tree(&[("d".to_owned(), child)]);
        child = Child::Tree(root);
    }
    repository.seal();
    Request::files(vec![root])
}

fn wide_root(repository: &mut Repository) -> Request {
    let entries: Vec<(String, Child)> = (0..100_000)
        .map(|at| {
            let six = files(repository, 6);
            (format!("d{at:06}"), Child::Tree(repository.tree(&six)))
        })
        .collect();
    let root = repository.tree(&entries);
    repository.seal();
    Request::files(vec![root])
}

fn two_levels(repository: &mut Repository) -> Request {
    Request::files(history(repository, 10_000, 1, 1_500, 1, 1))
}

fn one_level(repository: &mut Repository) -> Request {
    Request {
        closure: v1::Closure::Trees,
        ..Request::files(history(repository, 10_000, 0, 5_000, 1, 1))
    }
}

fn thirty_down(repository: &mut Repository) -> Request {
    Request::files(history(repository, 10_000, 30, 8, 1, 1))
}

/// Clones of repositories in which each commit changes files all over.
fn clone_of_3s(repository: &mut Repository) -> Request {
    Request::files(busy(repository, 10_000, (8, 3, 10, 12)))
}

fn clone_of_5s(repository: &mut Repository) -> Request {
    Request::files(busy(repository, 10_000, (7, 5, 10, 12)))
}

#[rustfmt::skip]
const NO_HAVES: &[Row] = &[
    row("a chain of 4,000 directories", PUSHED, 977, chain),
    row("one root, 100,000 directories of 6", PUSHED, 195, wide_root),
    slow(row("10,000 roots, 2 levels of 1,500", PUSHED, 930, two_levels)),
    slow(row("10,000 roots, 1 level of 5,000, trees", PUSHED, 931, one_level)),
    slow(row("10,000 roots, 30 directories down", PUSHED, 416, thirty_down)),
    slow(row("10,000 roots, 30 directories down", APART, 528, thirty_down)),
    slow(row("10,000 roots of 12 changes, 8 deep, 3 wide", PUSHED, 445, clone_of_3s)),
    slow(row("10,000 roots of 12 changes, 8 deep, 3 wide", PUSHED_10K, 492, clone_of_3s)),
    slow(row("10,000 roots of 12 changes, 8 deep, 3 wide", PUSHED_20K, 499, clone_of_3s)),
    slow(row("10,000 roots of 12 changes, 7 deep, 5 wide", PUSHED_10K, 540, clone_of_5s)),
    row("10,000 roots of 12 changes, 7 deep, 5 wide", PUSHED_20K, 552, clone_of_5s),
];

fn wide_directory(repository: &mut Repository) -> Request {
    up_to_date(&history(repository, 1_166, 1, 1_500, 1, 1), 1_150)
}

fn wider_directory(repository: &mut Repository) -> Request {
    up_to_date(&history(repository, 276, 1, 5_000, 1, 1), 260)
}

fn deep(repository: &mut Repository) -> Request {
    up_to_date(&history(repository, 1_866, 8, 200, 1, 1), 1_850)
}

fn many_directories(repository: &mut Repository) -> Request {
    up_to_date(&history(repository, 516, 1, 500, 500, 20), 500)
}

fn many_changes(repository: &mut Repository) -> Request {
    up_to_date(&history(repository, 36, 1, 2_000, 200, 50), 20)
}

/// Fetches of what is new by a client that has the 16 commits before.
#[rustfmt::skip]
const UP_TO_DATE: &[Row] = &[
    slow(row("1,150 commits, 2 of 1,500", PUSHED, 915, wide_directory)),
    slow(row("1,850 commits, 9 of 200", PUSHED, 946, deep)),
    row("1,850 commits, 9 of 200", FAR_APART, 982, deep),
    slow(row("20 commits, 50 of 200 dirs of 2,000", PUSHED, 703, many_changes)),
    slow(row("260 commits, 2 of 5,000", PUSHED, 936, wider_directory)),
    slow(row("500 commits, 20 of 500 dirs", PUSHED, 789, many_directories)),
];

/// Walks each of `rows`, and fails on one that does not take what it states.
fn each_takes_what_it_states(rows: &[Row]) {
    let full = std::env::var_os("REEF_WALK_PROBE_FULL").is_some();
    let mut moved = Vec::new();
    for row in rows.iter().filter(|row| full || !row.slow) {
        let mut repository = Repository::new(row.layout);
        let request = (row.build)(&mut repository);
        let (work, rounds) = walk(&repository, &request);
        let takes = (work * 1_000).div_ceil(WALK_WORK);
        println!(
            "{:44} {:?}: {takes:4} thousandths in {rounds} rounds",
            row.name, row.layout
        );
        if takes > 1_000 || takes.abs_diff(row.takes) > MAY_MOVE {
            moved.push((row.name, row.layout, row.takes, takes));
        }
    }
    assert!(moved.is_empty(), "stated and taken: {moved:#?}");
}

#[test]
fn honest_walks_take_their_share_of_the_limit() {
    each_takes_what_it_states(NO_HAVES);
}

#[test]
fn honest_walks_of_an_up_to_date_client_take_their_share_of_the_limit() {
    each_takes_what_it_states(UP_TO_DATE);
}
