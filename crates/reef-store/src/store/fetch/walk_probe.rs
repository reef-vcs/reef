//! The share of the walk limit that honest requests take, counted as a plan
//! counts it, with no database and no bucket. A change to what a walk counts
//! must leave each of them under the limit. For the table, with every shape at
//! its full size:
//!
//! ```text
//! REEF_WALK_PROBE_FULL=1 cargo test --release -p reef-store --lib walk_probe -- --nocapture
//! ```

use std::collections::{HashMap, VecDeque};

use reef_api::store::v1;
use reef_objects::{Entry, EntryValue, Kind, Object, ObjectId, Tree};
use reef_store_core::fetch::{TreeWalker, validate_fetch_objects};
use reef_store_core::objects::Facts;

use super::Round;
use crate::db::objects::Stored;
use crate::segment::SegmentId;
use crate::streams::{ROUND_COST, WALK_WORK};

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
        let round = Round::of(&mut walker, true, wanted, &rows);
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

struct Shape {
    name: &'static str,
    /// A test asks for this part of the roots and multiplies the share back,
    /// since what a walk costs grows with them. `None` where a smaller walk
    /// holds all it has read and this one does not: it runs at full size only.
    part: Option<u64>,
    build: fn(&mut Repository, usize) -> Request,
}

const SHAPES: &[Shape] = &[
    Shape {
        name: "a chain of 4,000 directories",
        part: Some(1),
        build: |repository, _| {
            let mut root = repository.file();
            let mut child = Child::File(root);
            for _ in 0..4_000 {
                root = repository.tree(&[("d".to_owned(), child)]);
                child = Child::Tree(root);
            }
            repository.seal();
            Request::files(vec![root])
        },
    },
    Shape {
        name: "10,000 roots, 2 levels of 1,500",
        part: Some(10),
        build: |repository, part| {
            Request::files(history(repository, 10_000 / part, 1, 1_500, 1, 1))
        },
    },
    Shape {
        name: "10,000 roots, 1 level of 5,000, trees",
        part: Some(10),
        build: |repository, part| Request {
            closure: v1::Closure::Trees,
            ..Request::files(history(repository, 10_000 / part, 0, 5_000, 1, 1))
        },
    },
    Shape {
        name: "10,000 roots, 30 directories down",
        part: Some(10),
        build: |repository, part| Request::files(history(repository, 10_000 / part, 30, 8, 1, 1)),
    },
    Shape {
        name: "one root, 100,000 directories of 6",
        part: Some(1),
        build: |repository, _| {
            let entries: Vec<(String, Child)> = (0..100_000)
                .map(|at| {
                    let six = files(repository, 6);
                    (format!("d{at:06}"), Child::Tree(repository.tree(&six)))
                })
                .collect();
            let root = repository.tree(&entries);
            repository.seal();
            Request::files(vec![root])
        },
    },
    Shape {
        name: "16 haves, 1,150 commits, 2 of 1,500",
        part: Some(10),
        build: |repository, part| {
            let new = 1_150 / part;
            up_to_date(&history(repository, new + 16, 1, 1_500, 1, 1), new)
        },
    },
    Shape {
        name: "16 haves, 260 commits, 2 of 5,000",
        part: None,
        build: |repository, part| {
            let new = 260 / part;
            up_to_date(&history(repository, new + 16, 1, 5_000, 1, 1), new)
        },
    },
    Shape {
        name: "16 haves, 1,850 commits, 9 of 200",
        part: Some(10),
        build: |repository, part| {
            let new = 1_850 / part;
            up_to_date(&history(repository, new + 16, 8, 200, 1, 1), new)
        },
    },
    Shape {
        name: "16 haves, 500 commits, 20 of 500 dirs",
        part: None,
        build: |repository, part| {
            let new = 500 / part;
            up_to_date(&history(repository, new + 16, 1, 500, 500, 20), new)
        },
    },
    Shape {
        name: "16 haves, 20 commits, 50 of 200 dirs of 2,000",
        part: None,
        build: |repository, _| up_to_date(&history(repository, 36, 1, 2_000, 200, 50), 20),
    },
];

/// A share of the limit, in percent.
fn share(work: u64, part: u64) -> u64 {
    (work * part * 100).div_ceil(WALK_WORK)
}

fn every_shape_stays_within_the_limit(layout: Layout) {
    let full = std::env::var_os("REEF_WALK_PROBE_FULL").is_some();
    let mut over = Vec::new();
    for shape in SHAPES {
        let Some(part) = (if full { Some(1) } else { shape.part }) else {
            continue;
        };
        let mut repository = Repository::new(layout);
        let request = (shape.build)(&mut repository, usize::try_from(part).unwrap());
        let (work, rounds) = walk(&repository, &request);
        let share = share(work, part);
        println!(
            "{:46} {layout:?}: {share:3}% in {} rounds",
            shape.name,
            rounds * part
        );
        if share > 100 {
            over.push((shape.name, share));
        }
    }
    assert!(over.is_empty(), "refused: {over:?}");
}

#[test]
fn honest_walks_of_a_pushed_repository_stay_within_the_limit() {
    every_shape_stays_within_the_limit(Layout::Pushed { file: 4 << 10 });
}

/// The most a walk can read between its trees.
#[test]
fn honest_walks_of_trees_that_lie_apart_stay_within_the_limit() {
    every_shape_stays_within_the_limit(Layout::Apart { between: 63 << 10 });
}
