//! Fetch planners and frame packing (ADR 0127 decision 8; ADR 0129
//! decision 1).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::ObjectId;
use tonic::Status;

use crate::names::special;
use crate::tokens::{Cursor, Fingerprint};

mod ahead;
mod commits;

pub use ahead::{Commit, Read, ReadAhead, list_bytes};
pub use commits::{CommitPlan, CommitPlanner};

/// Where a resume token says a stream goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    /// The plan index to start at.
    pub next: u64,
    /// The digest the plan had up to there when the token was made.
    pub plan: u64,
}

/// A validated `FetchObjects` request, with its resume cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidFetchObjects {
    /// The resolved repository id.
    pub repository: String,
    /// The requested ids.
    pub ids: Vec<ObjectId>,
    /// The requested closure.
    pub closure: v1::Closure,
    /// The requested path prefixes.
    pub prefixes: Vec<String>,
    /// The have trees.
    pub haves: Vec<ObjectId>,
    /// The parsed resume cursor, when the token was usable.
    pub resume: Option<Resume>,
    /// The request's fingerprint, for issuing resume tokens.
    pub fingerprint: Fingerprint,
}

/// A validated `FetchCommits` request, with its resume cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidFetchCommits {
    /// The resolved repository id.
    pub repository: String,
    /// The wanted commit ids.
    pub wants: Vec<ObjectId>,
    /// The have commit ids.
    pub haves: Vec<ObjectId>,
    /// The parsed resume cursor, when the token was usable.
    pub resume: Option<Resume>,
    /// The request's fingerprint, for issuing resume tokens.
    pub fingerprint: Fingerprint,
}

fn parse_ids(raw: &[Vec<u8>], what: &str) -> Result<Vec<ObjectId>, Status> {
    raw.iter()
        .map(|id| {
            ObjectId::from_bytes(id).map_err(|_| {
                crate::errors::invalid_argument(
                    "",
                    format!("{what} is {} bytes, not 32", id.len()),
                    std::collections::BTreeMap::new(),
                )
            })
        })
        .collect()
}

fn fetch_fingerprint(
    tag: &[u8],
    repo_id: &str,
    ids_a: &[ObjectId],
    middle: &[u8],
    ids_b: &[ObjectId],
) -> Fingerprint {
    let mut parts: Vec<Vec<u8>> = vec![tag.to_vec(), repo_id.as_bytes().to_vec(), middle.to_vec()];
    for id in ids_a {
        parts.push(id.as_bytes().to_vec());
    }
    for id in ids_b {
        parts.push(id.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    crate::tokens::fingerprint(&refs)
}

fn fetch_objects_fp(
    repo_id: &str,
    ids: &[ObjectId],
    request: &v1::FetchObjectsRequest,
    have_ids: &[ObjectId],
) -> Fingerprint {
    let mut middle = Vec::new();
    middle.push(u8::try_from(request.closure).unwrap_or(0));
    for prefix in &request.path_prefixes {
        middle.extend_from_slice(&(prefix.len() as u64).to_be_bytes());
        middle.extend_from_slice(prefix.as_bytes());
    }
    fetch_fingerprint(b"fetch_objects", repo_id, ids, &middle, have_ids)
}

fn parse_resume(token: &str, fingerprint: Fingerprint) -> Result<Option<Resume>, Status> {
    if token.is_empty() {
        return Ok(None);
    }
    match crate::tokens::parse(token, fingerprint) {
        Some(Cursor::Sent { next, plan }) => Ok(Some(Resume { next, plan })),
        _ => Err(crate::errors::invalid_resume_token()),
    }
}

/// The resume tokens of one stream. A token is a position in a plan that is
/// made again on resume, so it carries a digest of the plan up to that
/// position: a plan that differs there is refused, not sent from its middle.
pub struct ResumeTokens<'plan> {
    fingerprint: Fingerprint,
    plan: &'plan [ObjectId],
    digest: ring::digest::Context,
    digested: usize,
}

impl<'plan> ResumeTokens<'plan> {
    /// The tokens of a stream of `plan`, and the position the stream starts
    /// at: 0, or where `resume` says.
    pub fn open(
        fingerprint: Fingerprint,
        plan: &'plan [ObjectId],
        resume: Option<Resume>,
    ) -> Result<(Self, usize), Status> {
        let mut tokens = Self {
            fingerprint,
            plan,
            digest: ring::digest::Context::new(&ring::digest::SHA256),
            digested: 0,
        };
        let Some(resume) = resume else {
            return Ok((tokens, 0));
        };
        let start = usize::try_from(resume.next)
            .ok()
            .filter(|start| *start <= plan.len())
            .filter(|start| tokens.digest_to(*start) == resume.plan)
            .ok_or_else(crate::errors::invalid_resume_token)?;
        Ok((tokens, start))
    }

    /// The token that resumes at `position`, which is no earlier than that of
    /// the token before.
    pub fn at(&mut self, position: usize) -> String {
        let cursor = Cursor::Sent {
            next: position as u64,
            plan: self.digest_to(position),
        };
        crate::tokens::make(self.fingerprint, &cursor)
    }

    fn digest_to(&mut self, position: usize) -> u64 {
        for id in &self.plan[self.digested..position] {
            self.digest.update(id.as_bytes());
        }
        self.digested = position;
        let mut first = [0_u8; 8];
        first.copy_from_slice(&self.digest.clone().finish().as_ref()[..8]);
        u64::from_be_bytes(first)
    }
}

/// Validates a `FetchObjects` request.
///
/// `request.repository` must already be the resolved 16-hex repository id:
/// the resume token's fingerprint is taken over it.
pub fn validate_fetch_objects(
    request: &v1::FetchObjectsRequest,
) -> Result<ValidFetchObjects, Status> {
    if request.ids.len() > crate::limits::MAX_CHECK_IDS {
        return Err(crate::errors::invalid_argument(
            "",
            format!(
                "FetchObjects names {} ids; at most {}",
                request.ids.len(),
                crate::limits::MAX_CHECK_IDS
            ),
            std::collections::BTreeMap::new(),
        ));
    }
    if request.have_ids.len() > crate::limits::MAX_HAVE_IDS {
        return Err(crate::errors::invalid_argument(
            "",
            format!(
                "FetchObjects names {} haves; at most {}",
                request.have_ids.len(),
                crate::limits::MAX_HAVE_IDS
            ),
            std::collections::BTreeMap::new(),
        ));
    }
    let ids = parse_ids(&request.ids, "an object id")?;
    let haves = parse_ids(&request.have_ids, "an object id")?;
    let closure = v1::Closure::try_from(request.closure).unwrap_or(v1::Closure::Unspecified);
    let fingerprint = fetch_objects_fp(&request.repository, &ids, request, &haves);
    let resume = parse_resume(&request.resume_token, fingerprint)?;
    Ok(ValidFetchObjects {
        repository: request.repository.clone(),
        ids,
        closure,
        prefixes: request.path_prefixes.clone(),
        haves,
        resume,
        fingerprint,
    })
}

/// Validates a `FetchCommits` request.
///
/// `request.repository` must already be the resolved 16-hex repository id.
pub fn validate_fetch_commits(
    request: &v1::FetchCommitsRequest,
) -> Result<ValidFetchCommits, Status> {
    if request.want_ids.len() > crate::limits::MAX_COMMIT_IDS
        || request.have_ids.len() > crate::limits::MAX_COMMIT_IDS
    {
        return Err(crate::errors::invalid_argument(
            "",
            format!(
                "FetchCommits names at most {} wants and haves",
                crate::limits::MAX_COMMIT_IDS
            ),
            std::collections::BTreeMap::new(),
        ));
    }
    let wants = parse_ids(&request.want_ids, "a commit id")?;
    let haves = parse_ids(&request.have_ids, "a commit id")?;
    let fingerprint = fetch_fingerprint(b"fetch_commits", &request.repository, &wants, &[], &haves);
    let resume = parse_resume(&request.resume_token, fingerprint)?;
    Ok(ValidFetchCommits {
        repository: request.repository.clone(),
        wants,
        haves,
        resume,
        fingerprint,
    })
}

/// What a tree or file walk emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emit {
    /// Send this object.
    Object(ObjectId),
    /// The store lacks this object.
    Missing(ObjectId),
}

/// The most ids one round of [`TreeWalker::wants`] names, and the fewest once
/// the walk holds all it means to.
const WANTED: usize = 1_000;
const FEW: usize = 16;
/// The most objects, and decoded bytes, a walk means to hold of what it has
/// not come to yet.
const KEPT: usize = 16 * WANTED;
const KEPT_BYTES: usize = 16 << 20;
/// The most a round looks ahead of the walk: places it will come to, and the
/// entries of the trees it reads there.
const AHEAD: usize = 1 << 16;
/// The most entries of the haves' trees a round reads as it looks ahead. They
/// do not shorten how far it sees, which would cost an up-to-date client many
/// more rounds, and haves no wider than the trees they are beside stay under
/// this.
const AHEAD_BESIDE: usize = crate::limits::MAX_HAVE_IDS * AHEAD;
/// How many places looked ahead at, and how many bytes of a tree or chunk list
/// read, count as one tree entry of [`TreeWalker::work`]. A look costs little
/// beside an entry walked, and counted in full it would refuse wide histories.
/// Bytes read once are what a walk is for. The same ones read again, under
/// another prefix or beside other haves, are what one stored tree can be made to
/// cost without end.
const LOOKS: u64 = 16;
const READ_BYTES: u64 = 256;
const READ_AGAIN_BYTES: u64 = 16;
/// How many entries of the haves' trees read in looking ahead count as one.
/// An up-to-date client's haves are nearly the trees beside them, and are read
/// again in every round: at [`LOOKS`] to one, its fetches of a long history
/// would be refused.
const LOOKS_BESIDE: u64 = 256;
/// The most encoded bytes of the haves' trees a walk uses beside one tree,
/// since it never splits one tree from them: about a turn of the store's walk,
/// 1,048,576 of work, as an entry takes 35 bytes or more. One tree is at most
/// [`crate::limits::MAX_OBJECT`], so the first is always used.
const BESIDE_BYTES: u64 = 32 << 20;

impl At {
    fn bytes(&self) -> usize {
        size_of::<At>() + self.haves.as_deref().map_or(0, size_of_val)
    }
}

/// A place a round named an id for: the id there, and the haves' trees.
type Asked = (ObjectId, Option<Arc<[ObjectId]>>);

/// What a walk comes to, as far as it can tell.
struct Ahead {
    /// The ids it still has to be fed, at most [`WANTED`].
    wanted: Vec<ObjectId>,
    /// All it will need.
    comes_to: Vec<ObjectId>,
    asked: Vec<Asked>,
    /// The places and entries looked at.
    looked: usize,
    /// The entries of the haves' trees read beside them.
    beside: usize,
}

/// An object the walk has still to come to.
struct Visit {
    id: ObjectId,
    task: Task,
}

enum Task {
    /// An id the request named, with no closure.
    Exact,
    /// A file, a symlink or a chunk.
    File,
    /// A tree at a path. Boxed, so that a file's place on the stack is small:
    /// one tree can put 390,000 there.
    Tree(Box<At>),
}

/// Where a tree lies among the request's prefixes, and the haves' trees there.
struct At {
    within: Within,
    haves: Option<Arc<[ObjectId]>>,
}

#[derive(Clone, Copy)]
enum EntryInfo {
    File(ObjectId),
    Tree(ObjectId),
}

/// A decoded tree's entries. Their names share one buffer: the widest tree has
/// 390,000 of them.
struct Entries {
    names: String,
    /// Each entry's end in `names`, and what it names.
    #[expect(clippy::struct_field_names, reason = "they are the entries")]
    entries: Vec<(u32, EntryInfo)>,
    /// The bytes of the tree's encoding.
    bytes: u32,
}

impl Entries {
    fn iter(&self) -> impl DoubleEndedIterator<Item = (&str, EntryInfo)> {
        self.entries.iter().enumerate().map(|(nth, (end, info))| {
            let from = nth
                .checked_sub(1)
                .map_or(0, |before| self.entries[before].0);
            (&self.names[from as usize..*end as usize], *info)
        })
    }
}

enum Loaded {
    Absent,
    Invalid,
    Tree(Entries),
    ChunkList(Vec<ObjectId>),
    Leaf,
}

impl Loaded {
    /// About what it takes in memory.
    fn bytes(&self) -> usize {
        match self {
            Loaded::Tree(tree) => {
                tree.names.capacity() + tree.entries.capacity() * size_of::<(u32, EntryInfo)>()
            }
            Loaded::ChunkList(children) => children.len() * size_of::<ObjectId>(),
            Loaded::Absent | Loaded::Invalid | Loaded::Leaf => 0,
        }
    }
}

/// Where a path lies among a request's `path_prefixes`.
#[derive(Clone, Copy)]
enum Within {
    /// At or under one, or there are none: everything below is wanted.
    All,
    /// Above the prefixes `sorted[from..to]`, which share their first `at`
    /// bytes: the path and its `/`.
    Above { from: usize, to: usize, at: usize },
}

/// A request's prefixes, without their trailing `/`, in byte order, so that
/// those under one path lie together and an entry costs two searches of them.
struct Prefixes(Vec<Box<str>>);

impl Prefixes {
    fn new(prefixes: &[String]) -> Prefixes {
        let mut sorted: Vec<Box<str>> = prefixes
            .iter()
            .map(|prefix| prefix.trim_end_matches('/').into())
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        Prefixes(sorted)
    }

    fn root(&self) -> Within {
        if self.0.is_empty() {
            Within::All
        } else {
            Within::Above {
                from: 0,
                to: self.0.len(),
                at: 0,
            }
        }
    }

    /// Where the entry `name` of a directory at `within` lies; `None` when no
    /// prefix reaches it.
    fn entry(&self, within: Within, name: &str) -> Option<Within> {
        let Within::Above { from, to, at } = within else {
            return Some(Within::All);
        };
        let prefixes = &self.0[from..to];
        if prefixes
            .binary_search_by(|prefix| prefix.as_bytes()[at..].cmp(name.as_bytes()))
            .is_ok()
        {
            return Some(Within::All);
        }
        let before = |end: u8| {
            prefixes.partition_point(|prefix| {
                prefix.as_bytes()[at..]
                    .iter()
                    .copied()
                    .lt(name.bytes().chain([end]))
            })
        };
        // `0` follows `/`: between the two lies what starts `name/`.
        let (first, after) = (before(b'/'), before(b'/' + 1));
        (first < after).then_some(Within::Above {
            from: from + first,
            to: from + after,
            at: at + name.len() + 1,
        })
    }
}

impl Prefixes {
    /// What a walk of `tree` comes to, given to `push` with the first entry
    /// last: `theirs` are the haves' trees at its path, and `files` says
    /// whether files are wanted.
    fn below(
        &self,
        tree: &Entries,
        within: Within,
        theirs: &[&Entries],
        files: bool,
        mut push: impl FnMut(Visit),
    ) {
        // The files the haves' trees here hold, by name, and their directories.
        let mut held = HashSet::new();
        let mut theirs_below: HashMap<&str, Vec<ObjectId>> = HashMap::new();
        for entries in theirs {
            for (name, info) in entries.iter() {
                match info {
                    EntryInfo::File(id) => {
                        held.insert((name, id));
                    }
                    EntryInfo::Tree(id) => {
                        // In the haves' order, which says which are used.
                        let ids = theirs_below.entry(name).or_default();
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                }
            }
        }
        for (name, info) in tree.iter().rev() {
            let Some(within) = self.entry(within, name) else {
                continue;
            };
            match info {
                EntryInfo::Tree(id) => {
                    let haves = theirs_below.get(name).map(|ids| ids.as_slice().into());
                    let task = Task::Tree(Box::new(At { within, haves }));
                    push(Visit { id, task });
                }
                EntryInfo::File(id) => {
                    if files && matches!(within, Within::All) && !held.contains(&(name, id)) {
                        push(Visit {
                            id,
                            task: Task::File,
                        });
                    }
                }
            }
        }
    }
}

/// The first half of an id, which is what a walk remembers of it.
fn short(id: &ObjectId) -> u128 {
    let mut half = [0; 16];
    half.copy_from_slice(&id.as_bytes()[..16]);
    u128::from_le_bytes(half)
}

/// The `FetchObjects` closure walk, as a sans-IO state machine: DFS pre-order,
/// a tree before its children, entries in tree order. Each object is given
/// once. A tree met again with the same prefixes and haves below it is not
/// walked again, so that a walk takes time in proportion to what is stored,
/// not to the paths through it.
pub struct TreeWalker {
    closure: v1::Closure,
    prefixes: Prefixes,
    stack: Vec<Visit>,
    /// Objects fed and not yet come to.
    loaded: HashMap<ObjectId, Loaded>,
    loaded_bytes: usize,
    emitted: HashSet<u128>,
    missing: HashSet<u128>,
    /// What was fed as not stored, or as bytes that are no object, so that
    /// another name of it costs no read.
    absent: HashSet<u128>,
    /// The trees walked, each with what bounded its walk.
    walked: HashSet<u128>,
    /// The trees and chunk lists fed, so that another read of one is counted.
    read: HashSet<u128>,
    /// The encoded bytes of each have's tree the walk was told of, 0 for one
    /// that is no tree.
    have_sizes: HashMap<u128, u32>,
    /// What the last round asked for: each place it named an id for, with the
    /// haves' trees there.
    asked: Vec<Asked>,
    /// [`BESIDE_BYTES`], which a test lowers.
    beside_bytes: u64,
    /// The bytes of the request's prefixes, which the walk keeps.
    prefix_bytes: usize,
    /// The bytes of what the stack's trees hold beside their places.
    have_bytes: usize,
    work: u64,
    /// Once `work` is past this, [`TreeWalker::next`] gives nothing more.
    stop_past: u64,
    /// `work` when `stop_past` was set, and whether `next` has since held a
    /// tree back that would have taken it past.
    turn_from: u64,
    held_back: bool,
}

impl TreeWalker {
    /// Starts a walk for `request`.
    pub fn new(request: &ValidFetchObjects) -> TreeWalker {
        let prefixes = Prefixes::new(&request.prefixes);
        // In the request's order, which says which are used.
        let mut haves: Vec<ObjectId> = Vec::new();
        for have in &request.haves {
            if !haves.contains(have) {
                haves.push(*have);
            }
        }
        let haves: Option<Arc<[ObjectId]>> = (!haves.is_empty()).then(|| haves.into());
        let mut walker = TreeWalker {
            closure: request.closure,
            stack: Vec::new(),
            loaded: HashMap::new(),
            loaded_bytes: 0,
            emitted: HashSet::new(),
            missing: HashSet::new(),
            absent: HashSet::new(),
            walked: HashSet::new(),
            read: HashSet::new(),
            have_sizes: HashMap::new(),
            asked: Vec::new(),
            beside_bytes: BESIDE_BYTES,
            prefix_bytes: prefixes
                .0
                .iter()
                .map(|prefix| prefix.len() + size_of::<Box<str>>())
                .sum(),
            have_bytes: 0,
            work: 0,
            stop_past: u64::MAX,
            turn_from: 0,
            held_back: false,
            prefixes,
        };
        for id in request.ids.iter().rev() {
            match request.closure {
                v1::Closure::Unspecified => walker.push(*id, Task::Exact),
                v1::Closure::Trees | v1::Closure::Files => {
                    let within = walker.prefixes.root();
                    let haves = haves.clone();
                    walker.push(*id, Task::Tree(Box::new(At { within, haves })));
                }
            }
        }
        walker
    }

    /// Ids the walk must be fed next, the one it waits for first. One that is
    /// not fed is asked for again.
    ///
    /// The walk looks ahead in its own order, into the trees it already
    /// holds, so that a round names what lies below many directories and not
    /// below one. It asks for no more than it has room to keep, and what it
    /// drops for room is what it comes to last: what it fed and dropped would
    /// have to be read again.
    ///
    /// Looking ahead takes as long as the walk itself can, and what it looks
    /// at counts toward [`TreeWalker::work`].
    pub fn wants(&mut self) -> Vec<ObjectId> {
        let Ahead {
            mut wanted,
            comes_to,
            asked,
            looked,
            beside,
        } = self.look_ahead();
        self.asked = asked;
        self.work += looked as u64 / LOOKS + beside as u64 / LOOKS_BESIDE;
        if self.loaded.len() > KEPT || self.loaded_bytes > KEPT_BYTES {
            self.keep_first(&comes_to);
        }
        let room = if self.loaded_bytes > KEPT_BYTES {
            0
        } else {
            KEPT.saturating_sub(self.loaded.len())
        };
        wanted.truncate(room.max(FEW));
        wanted
    }

    /// Takes from `wanted`, which [`TreeWalker::wants`] has just named, the
    /// haves' trees left out beside every tree that would have them, so that
    /// they are neither read nor fed. `tree_bytes` says how many bytes each id's
    /// tree takes, as it is stored, and 0 for what is no tree or not stored.
    ///
    /// A walk that is not told is fed them, and makes the same plan.
    pub fn leave_out(&mut self, wanted: &mut Vec<ObjectId>, tree_bytes: impl Fn(&ObjectId) -> u32) {
        let asked = std::mem::take(&mut self.asked);
        let named: HashSet<ObjectId> = wanted.iter().copied().collect();
        for have in asked.iter().filter_map(|(_, haves)| haves.as_deref()) {
            for have in have.iter().filter(|have| named.contains(have)) {
                self.have_sizes.insert(short(have), tree_bytes(have));
            }
        }
        let mut needed = HashSet::new();
        for (id, haves) in &asked {
            needed.insert(*id);
            needed.extend(self.used(haves.as_deref().unwrap_or_default()));
        }
        wanted.retain(|id| needed.contains(id));
    }

    /// The haves' trees a walk uses beside one tree: in the order the request
    /// gave them, up to the one that would take them past [`BESIDE_BYTES`]
    /// together. It and those after it are left out there, which can only send
    /// more, since a have only takes objects out of a plan. All of them, while
    /// the size of one before that is not known.
    fn used<'haves>(&self, haves: &'haves [ObjectId]) -> &'haves [ObjectId] {
        let mut bytes = 0;
        for (nth, have) in haves.iter().enumerate() {
            bytes += u64::from(match self.loaded.get(have) {
                Some(Loaded::Tree(tree)) => tree.bytes,
                Some(_) => 0,
                None => match self.have_sizes.get(&short(have)) {
                    Some(size) => *size,
                    None => return haves,
                },
            });
            if bytes > self.beside_bytes {
                return &haves[..nth];
            }
        }
        haves
    }

    /// The ids `visit` cannot be done without.
    fn needs<'visit>(&self, visit: &'visit Visit) -> impl Iterator<Item = ObjectId> + use<'visit> {
        let haves = match &visit.task {
            Task::Tree(at) => self.used(at.haves.as_deref().unwrap_or_default()),
            Task::Exact | Task::File => &[],
        };
        std::iter::once(visit.id).chain(haves.iter().copied())
    }

    /// Drops what the walk holds, but what `comes_to` names first, as much as
    /// half its room, and all that the next place on the stack needs.
    fn keep_first(&mut self, comes_to: &[ObjectId]) {
        let next: HashSet<ObjectId> = self
            .stack
            .last()
            .map_or_else(HashSet::new, |visit| self.needs(visit).collect());
        let mut kept = HashSet::new();
        let mut bytes = 0;
        for id in comes_to {
            if !next.contains(id) && (kept.len() >= KEPT / 2 || bytes >= KEPT_BYTES / 2) {
                continue;
            }
            if let Some(loaded) = self.loaded.get(id)
                && kept.insert(*id)
            {
                bytes += loaded.bytes();
            }
        }
        self.loaded.retain(|id, _| kept.contains(id));
        self.loaded_bytes = self.loaded.values().map(Loaded::bytes).sum();
    }

    /// What the walk comes to from here, its ids in its own order.
    fn look_ahead(&self) -> Ahead {
        let mut wanted = Vec::new();
        let mut comes_to = Vec::new();
        let mut asked = Vec::new();
        let mut named = HashSet::new();
        // Trees gone into, and what lies below them that is still to look at.
        let mut entered = HashSet::new();
        let mut below: Vec<Visit> = Vec::new();
        let mut stack = self.stack.iter().rev();
        let (mut looked, mut beside) = (0, 0);
        while wanted.len() < WANTED && looked < AHEAD && beside < AHEAD_BESIDE {
            let found;
            let visit = if let Some(visit) = below.pop() {
                found = visit;
                &found
            } else if let Some(visit) = stack.next() {
                visit
            } else {
                break;
            };
            looked += 1;
            if self.passed(visit) {
                continue;
            }
            let mut held = true;
            let before = wanted.len();
            for id in self.needs(visit) {
                let loaded = self.loaded.contains_key(&id);
                held &= loaded;
                if named.insert(id) {
                    comes_to.push(id);
                    if !loaded {
                        wanted.push(id);
                    }
                }
            }
            if wanted.len() > before {
                let haves = match &visit.task {
                    Task::Tree(at) => at.haves.clone(),
                    Task::Exact | Task::File => None,
                };
                asked.push((visit.id, haves));
            }
            if !held {
                continue;
            }
            match (&visit.task, self.loaded.get(&visit.id)) {
                (Task::Tree(at), Some(Loaded::Tree(tree))) => {
                    let haves = at.haves.as_deref();
                    let theirs: Vec<&Entries> = self
                        .used(haves.unwrap_or_default())
                        .iter()
                        .filter_map(|have| match self.loaded.get(have) {
                            Some(Loaded::Tree(entries)) => Some(entries),
                            _ => None,
                        })
                        .collect();
                    let read = theirs.iter().map(|tree| tree.entries.len()).sum::<usize>();
                    // A tree too wide to go into, or beside more than the round
                    // has left to read, waits until the walk is there. The
                    // first's haves are read whatever they take.
                    let room = tree.entries.len() < AHEAD.saturating_sub(looked)
                        && (beside == 0 || beside + read <= AHEAD_BESIDE);
                    if !room && !wanted.is_empty() {
                        break;
                    }
                    if room && entered.insert(Self::walk_of(visit.id, at.within, haves)) {
                        looked += tree.entries.len();
                        beside += read;
                        let files = self.closure == v1::Closure::Files;
                        let push = |visit| below.push(visit);
                        self.prefixes.below(tree, at.within, &theirs, files, push);
                    }
                }
                (Task::File, Some(Loaded::ChunkList(children))) => {
                    below.extend(children.iter().rev().map(|child| Visit {
                        id: *child,
                        task: Task::File,
                    }));
                }
                _ => {}
            }
        }
        Ahead {
            wanted,
            comes_to,
            asked,
            looked,
            beside,
        }
    }

    /// Supplies the encoding for a wanted id; `None` when not stored. Only
    /// the decoded form the walk uses is kept.
    pub fn feed(&mut self, id: ObjectId, encoding: Option<&[u8]>) {
        if let Some(bytes) = encoding {
            let first = self.read.insert(short(&id));
            let rate = if first { READ_BYTES } else { READ_AGAIN_BYTES };
            self.work += bytes.len() as u64 / rate;
        }
        let loaded = match encoding {
            None => Loaded::Absent,
            Some(bytes) => match reef_objects::decode(bytes) {
                Err(_) => Loaded::Invalid,
                Ok(reef_objects::Object::Tree(tree)) => {
                    let mut kept = Entries {
                        names: String::with_capacity(
                            tree.entries.iter().map(|entry| entry.name.len()).sum(),
                        ),
                        entries: Vec::with_capacity(tree.entries.len()),
                        // A tree is at most 16 MiB.
                        bytes: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                    };
                    for entry in &tree.entries {
                        let info = match &entry.value {
                            reef_objects::EntryValue::File { id, .. }
                            | reef_objects::EntryValue::Symlink(id) => EntryInfo::File(*id),
                            reef_objects::EntryValue::Tree(id) => EntryInfo::Tree(*id),
                            reef_objects::EntryValue::GitSubmodule(_) => continue,
                        };
                        kept.names.push_str(entry.name);
                        // A tree is at most 16 MiB.
                        let end = u32::try_from(kept.names.len()).unwrap_or(u32::MAX);
                        kept.entries.push((end, info));
                    }
                    Loaded::Tree(kept)
                }
                Ok(reef_objects::Object::ChunkList(list)) => {
                    Loaded::ChunkList(list.children.iter().map(|(child, _)| *child).collect())
                }
                Ok(_) => Loaded::Leaf,
            },
        };
        self.keep(id, loaded);
    }

    /// Supplies that a wanted id is stored and names nothing the walk follows:
    /// a blob, a symlink or a commit, whose bytes it has no use for.
    pub fn feed_leaf(&mut self, id: ObjectId) {
        self.keep(id, Loaded::Leaf);
    }

    /// About what the walk holds in memory.
    pub fn held_bytes(&self) -> usize {
        (self.emitted.capacity() + self.walked.capacity() + self.read.capacity())
            * (size_of::<u128>() + 1)
            + self.have_sizes.capacity() * (size_of::<(u128, u32)>() + 1)
            + self.asked.capacity() * size_of::<Asked>()
            + (self.missing.capacity() + self.absent.capacity()) * (size_of::<u128>() + 1)
            + self.stack.capacity() * size_of::<Visit>()
            + self.loaded.capacity() * size_of::<(ObjectId, Loaded)>()
            + self.loaded_bytes
            + self.prefix_bytes
            + self.have_bytes
    }

    /// What the walk has cost, in tree entries looked at: the entries of the
    /// trees it went through and of the haves' trees beside them, with its
    /// looking ahead and the bytes read for it counted as so many of them.
    pub fn work(&self) -> u64 {
        self.work
    }

    /// Starts a turn, which [`TreeWalker::next`] ends before
    /// [`TreeWalker::work`] passes `work`: one call of it can go through every
    /// tree the walk holds. A tree and its haves are never split, so the turn's
    /// first is walked whatever it takes; a later one that would pass `work` is
    /// left for the next turn.
    pub fn stop_past(&mut self, work: u64) {
        self.stop_past = work;
        self.turn_from = self.work;
        self.held_back = false;
    }

    /// Whether the turn has ended [`TreeWalker::next`], which then has more to
    /// give.
    pub fn stopped(&self) -> bool {
        self.held_back || self.work > self.stop_past
    }

    /// Whether the turn has walked a tree and has no room for `visit` too.
    fn is_full_for(&self, visit: &Visit) -> bool {
        let entries = self.needs(visit).map(|id| match self.loaded.get(&id) {
            Some(Loaded::Tree(tree)) => tree.entries.len() as u64,
            _ => 0,
        });
        self.work > self.turn_from && self.work.saturating_add(entries.sum()) > self.stop_past
    }

    fn keep(&mut self, id: ObjectId, loaded: Loaded) {
        self.loaded_bytes += loaded.bytes();
        if let Some(old) = self.loaded.insert(id, loaded) {
            self.loaded_bytes -= old.bytes();
        }
    }

    fn take(&mut self, id: ObjectId) -> Option<Loaded> {
        let loaded = self.loaded.remove(&id)?;
        self.loaded_bytes -= loaded.bytes();
        Some(loaded)
    }

    fn push(&mut self, id: ObjectId, task: Task) {
        if let Task::Tree(at) = &task {
            self.have_bytes += at.bytes();
        }
        self.stack.push(Visit { id, task });
    }

    fn pop(&mut self) -> Option<Visit> {
        let visit = self.stack.pop()?;
        if let Task::Tree(at) = &visit.task {
            self.have_bytes -= at.bytes();
        }
        Some(visit)
    }

    /// What tells one walk of a tree from another that could find more.
    fn walk_of(id: ObjectId, within: Within, haves: Option<&[ObjectId]>) -> u128 {
        let (from, to, at) = match within {
            Within::All if haves.is_none() => return short(&id),
            Within::All => (0, 0, usize::MAX),
            Within::Above { from, to, at } => (from, to, at),
        };
        let mut told = id.as_bytes().to_vec();
        for number in [from, to, at] {
            told.extend_from_slice(&(number as u64).to_le_bytes());
        }
        for have in haves.unwrap_or_default() {
            told.extend_from_slice(have.as_bytes());
        }
        short(&ObjectId::of(&told))
    }

    /// Whether there is nothing to do at `visit`.
    fn passed(&self, visit: &Visit) -> bool {
        let id = visit.id;
        match &visit.task {
            Task::Exact => self.emitted.contains(&short(&id)) || self.missing.contains(&short(&id)),
            Task::File => {
                special(id)
                    || self.emitted.contains(&short(&id))
                    || self.absent.contains(&short(&id))
            }
            Task::Tree(at) => {
                let haves = at.haves.as_deref();
                special(id)
                    || self.absent.contains(&short(&id))
                    || haves.is_some_and(|haves| haves.contains(&id))
                    || self.walked.contains(&Self::walk_of(id, at.within, haves))
            }
        }
    }

    fn emit_missing(&mut self, id: ObjectId) -> Option<Emit> {
        self.missing.insert(short(&id)).then_some(Emit::Missing(id))
    }

    fn emit_object(&mut self, id: ObjectId) -> Option<Emit> {
        self.emitted.insert(short(&id)).then_some(Emit::Object(id))
    }

    /// Puts what a walked tree names on the stack, its first entry on top.
    fn descend(&mut self, tree: &Entries, within: Within, haves: Option<&[ObjectId]>) {
        // The haves' trees are kept: other paths of theirs may name them.
        let read: Vec<(ObjectId, Loaded)> = self
            .used(haves.unwrap_or_default())
            .iter()
            .filter_map(|have| Some((*have, self.take(*have)?)))
            .collect();
        let theirs: Vec<&Entries> = read
            .iter()
            .filter_map(|(_, loaded)| match loaded {
                Loaded::Tree(entries) => Some(entries),
                _ => None,
            })
            .collect();
        self.work += theirs
            .iter()
            .chain([&tree])
            .map(|tree| tree.entries.len() as u64)
            .sum::<u64>();
        self.stack.reserve(tree.entries.len());
        let files = self.closure == v1::Closure::Files;
        let (stack, have_bytes) = (&mut self.stack, &mut self.have_bytes);
        self.prefixes.below(tree, within, &theirs, files, |visit| {
            if let Task::Tree(at) = &visit.task {
                *have_bytes += at.bytes();
            }
            stack.push(visit);
        });
        for (id, loaded) in read {
            self.keep(id, loaded);
        }
    }

    /// The next emit, or `None` when blocked on [`TreeWalker::wants`], done,
    /// or [`TreeWalker::stopped`].
    #[allow(
        clippy::should_implement_trait,
        reason = "the sketch's sans-IO state-machine name; it is not an Iterator"
    )]
    pub fn next(&mut self) -> Option<Emit> {
        loop {
            if self.work > self.stop_past {
                return None;
            }
            let visit = self.stack.last()?;
            let id = visit.id;
            if self.passed(visit) {
                self.pop();
                continue;
            }
            if self.needs(visit).any(|id| !self.loaded.contains_key(&id)) {
                return None;
            }
            if self.is_full_for(visit) {
                self.held_back = true;
                return None;
            }
            let visit = self.pop()?;
            let loaded = self.take(id)?;
            if matches!(loaded, Loaded::Absent | Loaded::Invalid) {
                self.absent.insert(short(&id));
            }
            let emit = match (visit.task, loaded) {
                (Task::Exact, Loaded::Absent) | (Task::File, Loaded::Absent | Loaded::Invalid) => {
                    self.emit_missing(id)
                }
                (Task::File, Loaded::ChunkList(children)) => {
                    for child in children.into_iter().rev() {
                        self.push(child, Task::File);
                    }
                    self.emit_object(id)
                }
                (Task::Exact | Task::File, _) => self.emit_object(id),
                (Task::Tree(at), loaded) => {
                    let (within, haves) = (at.within, at.haves.as_deref());
                    self.walked.insert(Self::walk_of(id, within, haves));
                    if let Loaded::Tree(tree) = loaded {
                        self.descend(&tree, within, haves);
                        self.emit_object(id)
                    } else {
                        self.emit_missing(id)
                    }
                }
            };
            if emit.is_some() {
                return emit;
            }
        }
    }
}

/// One packed frame of a fetch stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// Whole object encodings, each at most 1 MiB.
    pub objects: Vec<Vec<u8>>,
    /// One `complete` flag per entry of `objects`.
    pub complete: Vec<bool>,
    /// Parts of one large object, and nothing else.
    pub parts: Vec<v1::ObjectPart>,
    /// The plan index to resume at after this frame.
    pub resume_next: usize,
    /// Missing ids found since the frame before.
    pub missing_ids: Vec<Vec<u8>>,
    /// Unknown have ids, on the first frame only (commits).
    pub unknown_have_ids: Vec<Vec<u8>>,
}

impl Frame {
    /// `done` for a frame at the end of a plan of `len` items.
    pub fn done_for(&self, len: usize) -> bool {
        self.resume_next == len
    }
}

/// The most missing ids one frame lists, so that it stays a message a client
/// decodes whatever the plan lacks.
const FRAME_MISSING: usize = 16_384;

/// Packs plan items into fetch frames (ADR 0127 decision 8).
pub struct ObjectFramer {
    budget: usize,
    next_index: usize,
    objects: Vec<Vec<u8>>,
    complete: Vec<bool>,
    bytes: usize,
    missing: Vec<ObjectId>,
    /// Ids whose bytes were found bad, which the next frame lists.
    bad: Vec<ObjectId>,
    /// The `resume_next` of the last frame given, once there is one.
    sent: Option<usize>,
}

impl ObjectFramer {
    /// A framer whose whole-object budget is `frame_bytes.min(MAX_BATCH_BYTES)`.
    pub fn new(frame_bytes: usize) -> ObjectFramer {
        ObjectFramer {
            budget: frame_bytes.min(crate::limits::MAX_BATCH_BYTES),
            next_index: 0,
            objects: Vec::new(),
            complete: Vec::new(),
            bytes: 0,
            missing: Vec::new(),
            bad: Vec::new(),
            sent: None,
        }
    }

    /// Sets the plan index the next pushed item has, for resume tokens.
    pub fn start_at(&mut self, start: usize) {
        self.next_index = start;
    }

    /// Records a missing id for the next frame.
    pub fn missing(&mut self, id: ObjectId) {
        self.missing.push(id);
    }

    /// Records missing ids, keeping `ids` itself where nothing is held.
    pub fn missing_all(&mut self, mut ids: Vec<ObjectId>) {
        if self.missing.is_empty() {
            self.missing = ids;
        } else {
            self.missing.append(&mut ids);
        }
    }

    /// Whether ids are still to be listed.
    pub fn owes_missing(&self) -> bool {
        !self.missing.is_empty() || !self.bad.is_empty()
    }

    /// Passes over the next plan item, whose bytes were found bad, and lists
    /// it in the next frame, ahead of the ids the plan lacks: no token that
    /// is past it may be given before it is listed. Returns the frame that
    /// has to go first, when one frame could not list them all.
    pub fn unreadable(&mut self, id: ObjectId) -> Option<Frame> {
        let full = (self.bad.len() == FRAME_MISSING).then(|| self.take_frame(self.next_index));
        self.bad.push(id);
        self.next_index += 1;
        full
    }

    fn take_missing(&mut self) -> Vec<Vec<u8>> {
        let planned = self.missing.len().min(FRAME_MISSING - self.bad.len());
        self.bad
            .drain(..)
            .chain(self.missing.drain(..planned))
            .map(|id| id.as_bytes().to_vec())
            .collect()
    }

    fn take_frame(&mut self, resume_next: usize) -> Frame {
        self.bytes = 0;
        self.sent = Some(resume_next);
        Frame {
            objects: std::mem::take(&mut self.objects),
            complete: std::mem::take(&mut self.complete),
            parts: Vec::new(),
            resume_next,
            missing_ids: self.take_missing(),
            unknown_have_ids: Vec::new(),
        }
    }

    /// The whole objects held, as a frame, so that parts can follow.
    pub fn flush(&mut self) -> Option<Frame> {
        (!self.objects.is_empty()).then(|| self.take_frame(self.next_index))
    }

    /// The frame of one part of a large object, which is the next plan item;
    /// `last` when it ends the object. [`ObjectFramer::flush`] first.
    pub fn part(&mut self, part: v1::ObjectPart, last: bool) -> Frame {
        debug_assert!(self.objects.is_empty(), "parts go alone in a frame");
        self.next_index += usize::from(last);
        let mut frame = self.take_frame(self.next_index);
        frame.parts = vec![part];
        frame
    }

    /// Pushes one plan item's encoding and complete flag; returns any frames
    /// this completed.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the sketch shares object encodings as an Arc; frames own their bytes"
    )]
    pub fn push(&mut self, id: ObjectId, encoding: Arc<[u8]>, complete: bool) -> Vec<Frame> {
        let mut out = Vec::new();
        let len = encoding.len();
        if len > crate::limits::MAX_PART {
            out.extend(self.flush());
            let mut offset = 0usize;
            while offset < len {
                let end = (offset + crate::limits::MAX_PART).min(len);
                let part = v1::ObjectPart {
                    id: id.as_bytes().to_vec(),
                    size: len as u64,
                    offset: offset as u64,
                    data: encoding[offset..end].to_vec(),
                    complete,
                };
                out.push(self.part(part, end == len));
                offset = end;
            }
            return out;
        }
        if !self.objects.is_empty() && self.bytes + len > self.budget {
            out.extend(self.flush());
        }
        self.objects.push(encoding.to_vec());
        self.complete.push(complete);
        self.bytes += len;
        self.next_index += 1;
        out
    }

    /// The frames still owed once the last item is pushed: what is held, ids
    /// missing, and, when nothing else was sent, an empty frame.
    pub fn finish(mut self) -> Vec<Frame> {
        let mut out = Vec::new();
        while !self.objects.is_empty() || self.owes_missing() || self.sent != Some(self.next_index)
        {
            out.push(self.take_frame(self.next_index));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use reef_objects::{Commit, EntryValue, Object, ObjectId, Person, Tree};

    use super::*;
    use crate::limits::MAX_HAVE_IDS;

    fn encode(object: &Object<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        object.encode(&mut bytes);
        bytes
    }

    type Rows = HashMap<ObjectId, Option<(Vec<ObjectId>, Option<u64>)>>;

    fn drive(planner: &mut CommitPlanner, rows: &Rows, stored: &HashSet<ObjectId>) {
        while let Some(ids) = planner.wants() {
            for id in ids {
                if let Some(Some((parents, generation))) = rows.get(&id) {
                    planner.feed(id, Some((parents.clone(), *generation)));
                } else if stored.contains(&id) {
                    planner.feed_other(id);
                } else {
                    planner.feed(id, None);
                }
            }
        }
    }

    type Store = HashMap<ObjectId, Vec<u8>>;

    fn keep(store: &mut Store, object: &Object<'_>) -> ObjectId {
        let bytes = encode(object);
        let id = ObjectId::of(&bytes);
        store.insert(id, bytes);
        id
    }

    fn tree_of(store: &mut Store, entries: &[(&str, EntryValue<'_>)]) -> ObjectId {
        let entries = entries
            .iter()
            .map(|(name, value)| reef_objects::Entry {
                name,
                value: value.clone(),
                git_mode: None,
            })
            .collect();
        keep(store, &Object::Tree(Tree { entries }))
    }

    fn walk(store: &Store, ids: &[ObjectId], haves: &[ObjectId], prefixes: &[&str]) -> Vec<Emit> {
        let bytes = |ids: &[ObjectId]| ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: bytes(ids),
            closure: v1::Closure::Files.into(),
            path_prefixes: prefixes.iter().map(|&prefix| prefix.to_owned()).collect(),
            have_ids: bytes(haves),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let mut walker = TreeWalker::new(&valid);
        let mut emitted = Vec::new();
        loop {
            while let Some(emit) = walker.next() {
                emitted.push(emit);
            }
            let wants = walker.wants();
            if wants.is_empty() {
                return emitted;
            }
            for id in wants {
                walker.feed(id, store.get(&id).map(Vec::as_slice));
            }
        }
    }

    /// The rounds a walk of `root` takes with everything asked for fed, and
    /// the objects fed.
    fn rounds(store: &Store, root: ObjectId) -> (usize, usize) {
        rounds_of(store, &[root], usize::MAX)
    }

    /// The rounds and loads of one walk of `roots`, fed as a server feeds
    /// one: no more than `most` bytes a round, and the first it is asked for.
    fn rounds_of(store: &Store, roots: &[ObjectId], most: usize) -> (usize, usize) {
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: roots.iter().map(|root| root.as_bytes().to_vec()).collect(),
            closure: v1::Closure::Files.into(),
            path_prefixes: Vec::new(),
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let mut walker = TreeWalker::new(&valid);
        let (mut rounds, mut loads) = (0, 0);
        loop {
            while walker.next().is_some() {}
            let wants = walker.wants();
            if wants.is_empty() {
                return (rounds, loads);
            }
            rounds += 1;
            let mut fed = 0;
            for id in wants {
                let encoding = store.get(&id);
                let size = encoding.map_or(0, Vec::len);
                if fed > 0 && fed + size > most {
                    continue;
                }
                fed += size;
                loads += 1;
                walker.feed(id, encoding.map(Vec::as_slice));
            }
        }
    }

    /// A walk reads each object once, and what lies below many directories in
    /// one round.
    #[test]
    fn three_thousand_directories_take_a_few_rounds() {
        let mut store = Store::new();
        let mut entries = Vec::new();
        for at in 0..3_000_u32 {
            let files: Vec<(&str, EntryValue<'_>)> = ["a", "b", "c"]
                .into_iter()
                .map(|name| {
                    let content = [&at.to_le_bytes()[..], name.as_bytes()].concat();
                    let id = keep(&mut store, &Object::Blob(&content));
                    (
                        name,
                        EntryValue::File {
                            id,
                            executable: false,
                            size: 5,
                        },
                    )
                })
                .collect();
            entries.push((format!("d{at:06}"), tree_of(&mut store, &files)));
        }
        let entries: Vec<(&str, EntryValue<'_>)> = entries
            .iter()
            .map(|(name, id)| (name.as_str(), EntryValue::Tree(*id)))
            .collect();
        let root = tree_of(&mut store, &entries);
        let (rounds, loads) = rounds(&store, root);
        assert_eq!(loads, 1 + 3_000 + 9_000);
        assert!(rounds <= 20, "{rounds} rounds");
    }

    /// A history read as its roots, with directories too wide to look past,
    /// reads each tree once: what lies behind one waits for the walk.
    #[test]
    fn many_roots_over_wide_directories_read_each_tree_once() {
        let mut store = Store::new();
        let absent = ObjectId::of(b"never stored");
        let file = |id| EntryValue::File {
            id,
            executable: false,
            size: 1,
        };
        let names: Vec<String> = (0..2_000).map(|at| format!("f{at:06}")).collect();
        let mut wide = |first: &str, below: EntryValue<'static>| {
            let mut entries = vec![(first, below)];
            entries.extend(names.iter().map(|name| (name.as_str(), file(absent))));
            tree_of(&mut store, &entries)
        };
        let roots: Vec<ObjectId> = (0..1_000_u32)
            .map(|at| {
                let changed = ObjectId::of(&at.to_le_bytes());
                let below = wide("a", file(changed));
                wide("a", EntryValue::Tree(below))
            })
            .collect();
        let (_, loads) = rounds_of(&store, &roots, 8 << 20);
        // Two trees a root, the file each changes, and the one none stored:
        // what was read and dropped for room would be counted again.
        assert!(loads <= 2_000 + 1_000 + 1 + 100, "{loads} loads");
    }

    /// Reading a tree again costs more than reading it the first time, and so
    /// does looking ahead.
    #[test]
    fn what_is_read_again_and_looked_ahead_at_is_work() {
        let mut store = Store::new();
        let names: Vec<String> = (0..1_000).map(|at| format!("f{at:06}")).collect();
        let absent = EntryValue::File {
            id: ObjectId::of(b"never stored"),
            executable: false,
            size: 1,
        };
        let entries: Vec<(&str, EntryValue<'_>)> = names
            .iter()
            .map(|name| (name.as_str(), absent.clone()))
            .collect();
        let tree = tree_of(&mut store, &entries);
        let bytes = store[&tree].len() as u64;
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: vec![tree.as_bytes().to_vec()],
            closure: v1::Closure::Files.into(),
            path_prefixes: Vec::new(),
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let mut walker = TreeWalker::new(&valid);
        walker.feed(tree, Some(&store[&tree]));
        assert_eq!(walker.work(), bytes / READ_BYTES);
        walker.feed(tree, Some(&store[&tree]));
        assert_eq!(walker.work(), bytes / READ_BYTES + bytes / READ_AGAIN_BYTES);
        // 1,000 places behind the one tree, looked at for the absent file.
        let before = walker.work();
        while walker.next().is_some() {}
        walker.wants();
        assert!(walker.work() >= before + 1_000 + 1_000 / LOOKS);
    }

    /// `count` trees that each name one file, and a have of `wide` names of
    /// it, so that none of them has anything below it to load.
    fn trees_beside_a_wide_have(
        store: &mut Store,
        count: usize,
        wide: usize,
    ) -> (Vec<ObjectId>, ObjectId) {
        let file = EntryValue::File {
            id: ObjectId::of(b"never stored"),
            executable: false,
            size: 1,
        };
        let names: Vec<String> = (0..wide).map(|at| format!("f{at:06}")).collect();
        let entries: Vec<(&str, EntryValue<'_>)> = names
            .iter()
            .map(|name| (name.as_str(), file.clone()))
            .collect();
        let have = tree_of(store, &entries);
        let trees = names[..count]
            .iter()
            .map(|name| tree_of(store, &[(name.as_str(), file.clone())]))
            .collect();
        (trees, have)
    }

    /// A walk for `ids` and `have`, with `fed` fed.
    fn walker_with(
        store: &Store,
        ids: &[ObjectId],
        have: ObjectId,
        fed: &[ObjectId],
    ) -> TreeWalker {
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
            closure: v1::Closure::Files.into(),
            path_prefixes: Vec::new(),
            have_ids: vec![have.as_bytes().to_vec()],
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let mut walker = TreeWalker::new(&valid);
        for id in fed {
            walker.feed(*id, store.get(id).map(Vec::as_slice));
        }
        walker
    }

    /// Looking ahead reads the haves' trees beside each tree it goes into:
    /// they are work, and one round reads only so much of them.
    #[test]
    fn a_look_ahead_counts_the_haves_trees_and_reads_only_so_many() {
        const WIDE: usize = 100_000;
        let mut store = Store::new();
        let (trees, have) = trees_beside_a_wide_have(&mut store, 40, WIDE);
        // The walk waits for the first id, and looks at the others meanwhile.
        let first = ObjectId::of(b"not yet fed");
        let ids = [&[first][..], &trees].concat();
        let fed = [&[have][..], &trees].concat();
        let mut walker = walker_with(&store, &ids, have, &fed);
        let before = walker.work();
        assert_eq!(walker.wants(), vec![first]);
        let looked = walker.work() - before;
        // Ten of the have's 100,000 entries fit a round's, and not an eleventh.
        let a_round = ((MAX_HAVE_IDS * AHEAD) as u64) / LOOKS_BESIDE + 100;
        assert!(
            looked >= (WIDE as u64) / LOOKS_BESIDE,
            "{looked}: the have is work"
        );
        assert!(looked <= a_round, "{looked} in one round");
    }

    /// One call of `next` can go through every tree it holds. It ends before
    /// the one that would pass, and the next turn takes that one whatever it
    /// costs, which is how a walk comes to pass its limit.
    #[test]
    fn next_stops_once_the_work_is_past_what_it_may_be() {
        const WIDE: usize = 10_000;
        let mut store = Store::new();
        let (trees, have) = trees_beside_a_wide_have(&mut store, 20, WIDE);
        let fed = [&[have][..], &trees].concat();
        let mut walker = walker_with(&store, &trees, have, &fed);
        let most = walker.work() + 3 * WIDE as u64;
        walker.stop_past(most);
        while walker.next().is_some() {}
        assert!(walker.stopped() && walker.work() <= most);
        walker.stop_past(most);
        while walker.next().is_some() {}
        let work = walker.work();
        assert!(work > most, "{work}: stopped short of {most}");
        assert!(work <= most + WIDE as u64 + 1, "{work}: past {most}");
    }

    /// Between two turns a walk takes no more entries than a turn, or one tree
    /// and its haves where those take more.
    #[test]
    fn a_turn_takes_no_second_tree_that_would_pass_it() {
        const WIDE: usize = 10_000;
        // Each tree has one entry, and the have beside it `WIDE`.
        let step = WIDE as u64 + 1;
        let mut store = Store::new();
        let (trees, have) = trees_beside_a_wide_have(&mut store, 20, WIDE);
        let fed = [&[have][..], &trees].concat();
        for (turn, a_turn) in [(step * 5 / 2, 2), (step * 3, 3), (step / 2, 1)] {
            let mut walker = walker_with(&store, &trees, have, &fed);
            let mut turns = Vec::new();
            loop {
                let from = walker.work();
                walker.stop_past(from + turn);
                let mut taken = 0;
                while let Some(emit) = walker.next() {
                    taken += u64::from(matches!(emit, Emit::Object(_)));
                }
                turns.push((walker.work() - from, taken));
                if !walker.stopped() {
                    break;
                }
            }
            for &(entries, taken) in &turns {
                assert!(entries <= turn || taken == 1, "{turns:?} of {turn}");
                assert!(taken <= a_turn, "{turns:?}");
            }
            let all: u64 = turns.iter().map(|&(_, taken)| taken).sum();
            assert_eq!(all, 20, "{turns:?}");
            assert_eq!(turns[0].1, a_turn, "{turns:?}");
        }
    }

    /// A file nobody stored is asked for once, however many names it has.
    #[test]
    fn an_absent_file_named_many_times_is_asked_for_once() {
        let mut store = Store::new();
        let absent = EntryValue::File {
            id: ObjectId::of(b"never stored"),
            executable: false,
            size: 1,
        };
        let names: Vec<String> = (0..20_000).map(|at| format!("f{at:06}")).collect();
        let entries: Vec<(&str, EntryValue<'_>)> = names
            .iter()
            .map(|name| (name.as_str(), absent.clone()))
            .collect();
        let root = tree_of(&mut store, &entries);
        assert_eq!(rounds(&store, root), (2, 2));
    }

    /// Nothing below a tree is known before it is read: a chain takes a round
    /// a level, and no more.
    #[test]
    fn a_deep_chain_takes_a_round_a_level() {
        let mut store = Store::new();
        let id = keep(&mut store, &Object::Blob(b"x"));
        let file = EntryValue::File {
            id,
            executable: false,
            size: 1,
        };
        let mut root = tree_of(&mut store, &[("f", file)]);
        for _ in 1..2_000 {
            root = tree_of(&mut store, &[("d", EntryValue::Tree(root))]);
        }
        assert_eq!(rounds(&store, root), (2_001, 2_001));
    }

    /// Forty trees, each naming the one below twice: 2^40 paths over 41
    /// objects. Each is walked once.
    #[test]
    fn a_subtree_named_twice_is_walked_once() {
        let mut store = Store::new();
        let blob = keep(&mut store, &Object::Blob(b"x"));
        let file = EntryValue::File {
            id: blob,
            executable: false,
            size: 1,
        };
        let mut root = tree_of(&mut store, &[("f", file)]);
        for _ in 0..40 {
            let below = EntryValue::Tree(root);
            root = tree_of(&mut store, &[("a", below.clone()), ("b", below)]);
        }
        assert_eq!(walk(&store, &[root], &[], &[]).len(), 42);
    }

    #[test]
    fn commit_plan_keeps_a_stored_non_commit_parent() {
        let person = Person {
            name: "T",
            email: "t@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        let blob = encode(&Object::Blob(b"not a commit"));
        let blob_id = ObjectId::of(&blob);
        let tree = encode(&Object::Tree(Tree {
            entries: vec![reef_objects::Entry {
                name: "f",
                value: EntryValue::File {
                    id: blob_id,
                    executable: false,
                    size: 12,
                },
                git_mode: None,
            }],
        }));
        let tree_id = ObjectId::of(&tree);
        let commit = encode(&Object::Commit(Commit {
            parents: vec![blob_id],
            predecessors: Vec::new(),
            trees: vec![tree_id],
            labels: Vec::new(),
            change_id: [1; 16],
            description: "parent is a blob",
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        }));
        let commit_id = ObjectId::of(&commit);
        let valid = validate_fetch_commits(&v1::FetchCommitsRequest {
            repository: "0000000000000001".to_owned(),
            want_ids: vec![commit_id.as_bytes().to_vec()],
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("valid fetch");
        let mut planner = CommitPlanner::new(&valid);
        let rows = HashMap::from([(commit_id, Some((vec![blob_id], None)))]);
        let stored = HashSet::from([commit_id, blob_id]);
        drive(&mut planner, &rows, &stored);
        let plan = planner.finish();
        assert_eq!(plan.missing.len(), 0);
        assert_eq!(plan.unknown_haves.len(), 0);
        assert_eq!(
            plan.order,
            vec![blob_id, commit_id],
            "a stored non-commit parent is sent before its commit"
        );

        // A stored non-commit have is unknown, as before.
        let valid = validate_fetch_commits(&v1::FetchCommitsRequest {
            repository: "0000000000000001".to_owned(),
            want_ids: vec![commit_id.as_bytes().to_vec()],
            have_ids: vec![blob_id.as_bytes().to_vec()],
            resume_token: String::new(),
        })
        .expect("valid fetch");
        let mut planner = CommitPlanner::new(&valid);
        drive(&mut planner, &rows, &stored);
        let plan = planner.finish();
        assert_eq!(plan.unknown_haves, vec![blob_id]);
        assert_eq!(plan.order, vec![blob_id, commit_id]);
    }

    #[test]
    fn a_have_costs_no_round_per_directory_and_loads_only_what_it_compares() {
        let mut store: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let mut put = |object: &Object<'_>| {
            let encoding = encode(object);
            let id = ObjectId::of(&encoding);
            store.insert(id, encoding);
            id
        };
        let names: Vec<String> = (0..16).map(|index| format!("d{index:02}")).collect();
        let mut root = |version: &str| {
            let entries = names
                .iter()
                .map(|name| {
                    let content = format!("{name} {version}");
                    let blob = put(&Object::Blob(content.as_bytes()));
                    let dir = put(&Object::Tree(Tree {
                        entries: vec![reef_objects::Entry {
                            name: "f",
                            value: EntryValue::File {
                                id: blob,
                                executable: false,
                                size: content.len() as u64,
                            },
                            git_mode: None,
                        }],
                    }));
                    reef_objects::Entry {
                        name: name.as_str(),
                        value: EntryValue::Tree(dir),
                        git_mode: None,
                    }
                })
                .collect();
            put(&Object::Tree(Tree { entries }))
        };
        let (old, new) = (root("old"), root("new"));
        // A new tree that dropped every directory.
        let file = put(&Object::Blob(b"all that is left"));
        let gone = put(&Object::Tree(Tree {
            entries: vec![reef_objects::Entry {
                name: "f",
                value: EntryValue::File {
                    id: file,
                    executable: false,
                    size: 16,
                },
                git_mode: None,
            }],
        }));
        // The rounds and the loads of a walk of `tree`.
        let walk = |tree: ObjectId, haves: Vec<ObjectId>| {
            let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
                repository: "0000000000000001".to_owned(),
                ids: vec![tree.as_bytes().to_vec()],
                closure: i32::from(v1::Closure::Files),
                path_prefixes: Vec::new(),
                have_ids: haves.iter().map(|id| id.as_bytes().to_vec()).collect(),
                resume_token: String::new(),
            })
            .expect("valid fetch");
            let mut walker = TreeWalker::new(&valid);
            let (mut rounds, mut loads) = (0, 0);
            loop {
                while walker.next().is_some() {}
                let wants = walker.wants();
                if wants.is_empty() {
                    return (rounds, loads);
                }
                rounds += 1;
                loads += wants.len();
                for id in wants {
                    walker.feed(id, store.get(&id).map(Vec::as_slice));
                }
            }
        };
        let ((without, _), (with, _)) = (walk(new, Vec::new()), walk(new, vec![old]));
        assert!(
            with <= without + 1,
            "a have of 16 changed directories took {with} rounds, {without} without it"
        );
        let ((_, without), (_, with)) = (walk(gone, Vec::new()), walk(gone, vec![old]));
        assert_eq!(
            with,
            without + 1,
            "the have's root, and none of the directories that are gone"
        );
    }

    #[test]
    fn tree_walker_takes_at_most_its_depth_in_rounds() {
        let mut store: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let names: Vec<String> = (0..64).map(|index| format!("f{index:02}")).collect();
        let mut entries = Vec::new();
        for name in &names {
            let encoding = encode(&Object::Blob(name.as_bytes()));
            let id = ObjectId::of(&encoding);
            store.insert(id, encoding);
            entries.push(reef_objects::Entry {
                name: name.as_str(),
                value: EntryValue::File {
                    id,
                    executable: false,
                    size: name.len() as u64,
                },
                git_mode: None,
            });
        }
        let root_encoding = encode(&Object::Tree(Tree { entries }));
        let root = ObjectId::of(&root_encoding);
        store.insert(root, root_encoding);
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: vec![root.as_bytes().to_vec()],
            closure: i32::from(v1::Closure::Files),
            path_prefixes: Vec::new(),
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("valid fetch");
        let mut walker = TreeWalker::new(&valid);
        let mut rounds = 0usize;
        let mut max_batch = 0usize;
        let mut emitted = 0usize;
        loop {
            while let Some(emit) = walker.next() {
                if matches!(emit, Emit::Object(_)) {
                    emitted += 1;
                }
            }
            let wants = walker.wants();
            if wants.is_empty() {
                break;
            }
            rounds += 1;
            max_batch = max_batch.max(wants.len());
            for id in wants {
                walker.feed(id, store.get(&id).map(Vec::as_slice));
            }
        }
        assert_eq!(emitted, 65, "the root tree and its 64 files");
        // The deepest path is root tree -> file object: two objects.
        assert!(
            rounds <= 2,
            "65 objects took {rounds} rounds, more than the tree's depth of 2"
        );
        assert_eq!(max_batch, 64, "all 64 siblings are asked for in one round");
    }

    fn a_file(id: ObjectId) -> EntryValue<'static> {
        EntryValue::File {
            id,
            executable: false,
            size: 1,
        }
    }

    /// The encoded bytes of the tree stored as `id`, as a row says them; 0 for
    /// what is no tree or not stored.
    fn tree_bytes(store: &Store, id: &ObjectId) -> u32 {
        match store
            .get(id)
            .map(|bytes| (bytes, reef_objects::decode(bytes)))
        {
            Some((bytes, Ok(Object::Tree(_)))) => u32::try_from(bytes.len()).unwrap(),
            _ => 0,
        }
    }

    /// The plan of a walk of `ids` beside `haves` that uses so many bytes of
    /// them beside one tree, and what it was fed. `told` of the rows' sizes,
    /// as the served store tells it, or not, as `MemoryStore` does not.
    fn plan_beside(
        store: &Store,
        ids: &[ObjectId],
        haves: &[ObjectId],
        beside_bytes: u64,
        told: bool,
    ) -> (Vec<Emit>, HashSet<ObjectId>) {
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
            closure: v1::Closure::Files.into(),
            path_prefixes: Vec::new(),
            have_ids: haves.iter().map(|id| id.as_bytes().to_vec()).collect(),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let mut walker = TreeWalker::new(&valid);
        walker.beside_bytes = beside_bytes;
        let (mut plan, mut fed) = (Vec::new(), HashSet::new());
        loop {
            while let Some(emit) = walker.next() {
                plan.push(emit);
            }
            let mut wanted = walker.wants();
            if wanted.is_empty() {
                return (plan, fed);
            }
            if told {
                walker.leave_out(&mut wanted, |id| tree_bytes(store, id));
            }
            for id in wanted {
                fed.insert(id);
                walker.feed(id, store.get(&id).map(Vec::as_slice));
            }
        }
    }

    /// Beside one tree the haves' trees are used in the order the request gave
    /// them while they fit, and a walk that is told their sizes is fed no other.
    #[test]
    fn haves_that_do_not_fit_are_left_out_in_the_request_s_order() {
        let mut store = Store::new();
        let [a, b, c] = [b"a", b"b", b"c"].map(|content| keep(&mut store, &Object::Blob(content)));
        let root = tree_of(
            &mut store,
            &[("a", a_file(a)), ("b", a_file(b)), ("c", a_file(c))],
        );
        let have_a = tree_of(&mut store, &[("a", a_file(a))]);
        let have_b = tree_of(&mut store, &[("b", a_file(b))]);
        let have_c = tree_of(&mut store, &[("c", a_file(c))]);
        let two = 2 * u64::from(tree_bytes(&store, &have_a));
        for told in [false, true] {
            for (haves, sent, left_out) in [
                ([have_a, have_b, have_c], c, have_c),
                ([have_c, have_a, have_b], b, have_b),
            ] {
                let (plan, fed) = plan_beside(&store, &[root], &haves, two, told);
                assert_eq!(plan, [Emit::Object(root), Emit::Object(sent)], "{told}");
                assert_eq!(fed.contains(&left_out), !told, "{told}");
            }
            let (all, _) = plan_beside(&store, &[root], &[have_a, have_b, have_c], u64::MAX, told);
            assert_eq!(all, [Emit::Object(root)], "{told}");
        }
    }

    /// An entry both sides of which are the same is not sent, whichever of the
    /// used haves it is the same as, and below the root the haves keep their
    /// order.
    #[test]
    fn what_a_used_have_holds_at_the_same_path_is_not_sent() {
        let mut store = Store::new();
        let [x, y, z] = [b"x", b"y", b"z"].map(|content| keep(&mut store, &Object::Blob(content)));
        let [with_x, with_y, with_z] =
            [x, y, z].map(|id| tree_of(&mut store, &[("f", a_file(id))]));
        let both = tree_of(&mut store, &[("f", a_file(x)), ("g", a_file(y))]);
        let dir = |id| EntryValue::Tree(id);
        let root = tree_of(&mut store, &[("d", dir(with_y)), ("e", dir(both))]);
        let first = tree_of(&mut store, &[("d", dir(with_x)), ("e", dir(with_z))]);
        let second = tree_of(&mut store, &[("d", dir(with_y)), ("e", dir(with_y))]);
        let (plan, _) = plan_beside(&store, &[root], &[first, second], u64::MAX, true);
        let sent = [root, both, x, y].map(Emit::Object);
        assert_eq!(plan, sent, "`d` is the second's, and `e/g` is in no have");
        // Room for one tree beside `e`: the first's child there, `with_z`,
        // which holds neither file, as the second's would have held `y`.
        let one = u64::from(tree_bytes(&store, &first));
        let (plan, fed) = plan_beside(&store, &[root], &[first, second], one, true);
        assert!(!fed.contains(&second), "the second root does not fit");
        assert_eq!(plan, [root, with_y, y, both, x].map(Emit::Object));
    }

    /// Below the root, the haves' trees are used in the order of the haves
    /// they are from.
    #[test]
    fn below_the_root_the_haves_keep_their_order() {
        let mut store = Store::new();
        let [a, b] = [b"a", b"b"].map(|content| keep(&mut store, &Object::Blob(content)));
        // Long names, so that the directories are larger than the roots.
        let [long_a, long_b] = ["a", "b"].map(|first| first.repeat(200));
        let both = tree_of(&mut store, &[(&long_a, a_file(a)), (&long_b, a_file(b))]);
        let with_a = tree_of(&mut store, &[(&long_a, a_file(a))]);
        let with_b = tree_of(&mut store, &[(&long_b, a_file(b))]);
        let [root, of_a, of_b] =
            [both, with_a, with_b].map(|dir| tree_of(&mut store, &[("d", EntryValue::Tree(dir))]));
        // Room for the two roots, or for one directory, and not for two.
        let one = u64::from(tree_bytes(&store, &with_a));
        assert!(2 * u64::from(tree_bytes(&store, &of_a)) <= one);
        for (haves, sent) in [([of_a, of_b], b), ([of_b, of_a], a)] {
            let (plan, _) = plan_beside(&store, &[root], &haves, one, true);
            assert_eq!(plan, [root, both, sent].map(Emit::Object));
        }
    }

    /// At the real bound, three haves' trees of 12 MiB beside one tree: the
    /// third is not read.
    #[test]
    fn the_haves_trees_beside_one_tree_are_bounded_in_bytes() {
        let mut store = Store::new();
        let pad = "p".repeat(996);
        let names: Vec<String> = (0..12_500).map(|at| format!("{at:05}{pad}")).collect();
        let files = [b"1", b"2", b"3"].map(|content| keep(&mut store, &Object::Blob(content)));
        let haves = files.map(|own| {
            let mut entries: Vec<(&str, EntryValue<'_>)> = names
                .iter()
                .map(|name| (name.as_str(), a_file(files[0])))
                .collect();
            entries[0].1 = a_file(own);
            tree_of(&mut store, &entries)
        });
        let root = tree_of(&mut store, &[(names[0].as_str(), a_file(files[2]))]);
        let (plan, fed) = plan_beside(&store, &[root], &haves, BESIDE_BYTES, true);
        assert!(tree_bytes(&store, &haves[0]) > 12 << 20);
        assert_eq!(plan, [root, files[2]].map(Emit::Object));
        assert_eq!(haves.map(|have| fed.contains(&have)), [true, true, false]);
    }

    /// A xorshift: the same stores every run.
    struct Dice(u64);

    impl Dice {
        /// One of `0..most`.
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % most as u64).expect("less than a usize")
        }
    }

    /// A tree of some of six names, each a file or a tree from `made`, which
    /// it joins.
    fn some_tree(
        store: &mut Store,
        dice: &mut Dice,
        blobs: &[ObjectId],
        made: &mut Vec<ObjectId>,
    ) -> ObjectId {
        let mut entries = Vec::new();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let value = match dice.below(6) {
                0 | 1 => continue,
                2 if !made.is_empty() => EntryValue::Tree(made[dice.below(made.len())]),
                _ => a_file(blobs[dice.below(blobs.len())]),
            };
            entries.push((name, value));
        }
        let tree = tree_of(store, &entries);
        made.push(tree);
        tree
    }

    /// All the ids under `roots`, they among them.
    fn closure(store: &Store, roots: &[ObjectId]) -> HashSet<ObjectId> {
        let mut all = HashSet::new();
        let mut next = roots.to_vec();
        while let Some(id) = next.pop() {
            if !all.insert(id) {
                continue;
            }
            if let Some(bytes) = store.get(&id) {
                next.extend(reef_objects::decode(bytes).unwrap().references());
            }
        }
        all
    }

    /// Whatever is left out, the plan holds at least all that the client lacks,
    /// by a plain difference of sets, and nothing outside the wanted trees; and
    /// it is the same plan for a walk told the sizes and one that is not.
    #[test]
    fn a_plan_with_haves_left_out_holds_all_the_client_lacks() {
        let mut dice = Dice(0x2545_f491_4f6c_dd1d);
        let mut left_out = 0;
        for case in 0..2_000 {
            let mut store = Store::new();
            let blobs: Vec<ObjectId> = (0..6_u8)
                .map(|at| keep(&mut store, &Object::Blob(&[at])))
                .collect();
            let mut made = Vec::new();
            for _ in 0..4 + dice.below(20) {
                some_tree(&mut store, &mut dice, &blobs, &mut made);
            }
            let some = |dice: &mut Dice| made[dice.below(made.len())];
            let wants: Vec<ObjectId> = (0..=dice.below(3)).map(|_| some(&mut dice)).collect();
            let mut haves: Vec<ObjectId> = (0..dice.below(12)).map(|_| some(&mut dice)).collect();
            // A have may be no tree, or not stored.
            if dice.below(4) == 0 {
                haves.insert(0, blobs[0]);
                haves.insert(0, ObjectId::of(b"never stored"));
            }
            let all: u32 = haves.iter().map(|have| tree_bytes(&store, have)).sum();
            let beside_bytes = dice.below(all as usize + 2) as u64;
            let (plan, fed) = plan_beside(&store, &wants, &haves, beside_bytes, true);
            let (untold, untold_fed) = plan_beside(&store, &wants, &haves, beside_bytes, false);
            assert_eq!(plan, untold, "case {case}");
            left_out += usize::from(fed.len() < untold_fed.len());
            let sent: HashSet<ObjectId> = plan
                .iter()
                .map(|emit| match emit {
                    Emit::Object(id) => *id,
                    Emit::Missing(id) => panic!("case {case}: {id:?} is stored"),
                })
                .collect();
            let (mut wanted, held) = (closure(&store, &wants), closure(&store, &haves));
            // Never stored, and never sent.
            wanted.remove(&ObjectId::EMPTY_TREE);
            let lacking: Vec<&ObjectId> = wanted.difference(&held).collect();
            assert!(
                lacking.iter().all(|id| sent.contains(id)),
                "case {case}: an object the client lacks is not sent"
            );
            assert!(sent.is_subset(&wanted), "case {case}");
        }
        assert!(left_out > 100, "{left_out} cases had a tree left unread");
    }
}
