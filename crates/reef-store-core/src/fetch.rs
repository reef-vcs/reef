//! Fetch planners and frame packing (ADR 0127 decision 8; ADR 0129
//! decision 1).

use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::ObjectId;
use tonic::Status;

use crate::names::special;
use crate::tokens::Fingerprint;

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
    pub resume: Option<u64>,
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
    pub resume: Option<u64>,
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
    let resume = if request.resume_token.is_empty() {
        None
    } else {
        match crate::tokens::parse(&request.resume_token, fingerprint) {
            Some(crate::tokens::Cursor::Sent(next)) => Some(next),
            _ => return Err(crate::errors::invalid_resume_token()),
        }
    };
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
    let resume = if request.resume_token.is_empty() {
        None
    } else {
        match crate::tokens::parse(&request.resume_token, fingerprint) {
            Some(crate::tokens::Cursor::Sent(next)) => Some(next),
            _ => return Err(crate::errors::invalid_resume_token()),
        }
    };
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

enum WalkTask {
    Tree(ObjectId, String),
    File(ObjectId),
    Exact(ObjectId),
}

#[derive(Clone)]
enum EntryInfo {
    File(ObjectId),
    Symlink(ObjectId),
    Tree(ObjectId),
}

#[derive(Clone)]
struct TreeInfo {
    entries: Vec<(String, EntryInfo)>,
}

#[derive(Clone)]
enum Loaded {
    Absent,
    Invalid,
    Tree(TreeInfo),
    ChunkList(Vec<ObjectId>),
    Leaf,
}

/// The `FetchObjects` closure walk, as a sans-IO state machine: DFS pre-order,
/// a tree before its children, entries in tree order. It asks for every id it
/// can name in one round, and keeps only the decoded child lists it needs.
pub struct TreeWalker {
    closure: v1::Closure,
    prefixes: Vec<String>,
    have_roots: Vec<ObjectId>,
    stack: Vec<WalkTask>,
    loaded: std::collections::HashMap<ObjectId, Loaded>,
    want_vec: Vec<ObjectId>,
    want_set: std::collections::HashSet<ObjectId>,
    emitted: std::collections::HashSet<ObjectId>,
    missing_emitted: std::collections::HashSet<ObjectId>,
}

impl TreeWalker {
    /// Starts a walk for `request`.
    pub fn new(request: &ValidFetchObjects) -> TreeWalker {
        let mut stack = Vec::new();
        let mut walker = TreeWalker {
            closure: request.closure,
            prefixes: request.prefixes.clone(),
            have_roots: request.haves.clone(),
            stack: Vec::new(),
            loaded: std::collections::HashMap::new(),
            want_vec: Vec::new(),
            want_set: std::collections::HashSet::new(),
            emitted: std::collections::HashSet::new(),
            missing_emitted: std::collections::HashSet::new(),
        };
        match request.closure {
            v1::Closure::Unspecified => {
                for id in request.ids.iter().rev() {
                    stack.push(WalkTask::Exact(*id));
                }
                for id in &request.ids {
                    walker.request(*id);
                }
            }
            v1::Closure::Trees | v1::Closure::Files => {
                for id in request.ids.iter().rev() {
                    if !special(*id) {
                        stack.push(WalkTask::Tree(*id, String::new()));
                    }
                }
                for id in &request.ids {
                    if !special(*id) {
                        walker.request(*id);
                    }
                }
            }
        }
        walker.stack = stack;
        walker
    }

    /// Ids the walk must decode next: every id it could name in this round.
    pub fn wants(&mut self) -> Vec<ObjectId> {
        std::mem::take(&mut self.want_vec)
    }

    /// Supplies the encoding for a wanted id; `None` when not stored. Only
    /// the decoded form the walk uses is kept.
    pub fn feed(&mut self, id: ObjectId, encoding: Option<&[u8]>) {
        self.want_set.remove(&id);
        let loaded = match encoding {
            None => Loaded::Absent,
            Some(bytes) => match reef_objects::decode(bytes) {
                Err(_) => Loaded::Invalid,
                Ok(reef_objects::Object::Tree(tree)) => {
                    let mut entries = Vec::with_capacity(tree.entries.len());
                    for entry in &tree.entries {
                        let value = match &entry.value {
                            reef_objects::EntryValue::File { id, .. } => EntryInfo::File(*id),
                            reef_objects::EntryValue::Symlink(id) => EntryInfo::Symlink(*id),
                            reef_objects::EntryValue::Tree(id) => EntryInfo::Tree(*id),
                            reef_objects::EntryValue::GitSubmodule(_) => continue,
                        };
                        entries.push((entry.name.to_owned(), value));
                    }
                    Loaded::Tree(TreeInfo { entries })
                }
                Ok(reef_objects::Object::ChunkList(list)) => {
                    Loaded::ChunkList(list.children.iter().map(|(child, _)| *child).collect())
                }
                Ok(_) => Loaded::Leaf,
            },
        };
        self.loaded.insert(id, loaded);
    }

    fn request(&mut self, id: ObjectId) {
        if self.loaded.contains_key(&id) {
            return;
        }
        if self.want_set.insert(id) {
            self.want_vec.push(id);
        }
    }

    fn prefetch_tasks(&mut self, tasks: &[WalkTask]) {
        for task in tasks {
            match task {
                WalkTask::Tree(id, path) => {
                    if !special(*id) && tree_included(path, &self.prefixes) {
                        self.request(*id);
                    }
                }
                WalkTask::File(id) | WalkTask::Exact(id) => {
                    if !special(*id) {
                        self.request(*id);
                    }
                }
            }
        }
    }

    fn emit_missing(&mut self, id: ObjectId) -> Option<Emit> {
        self.missing_emitted.insert(id).then_some(Emit::Missing(id))
    }

    fn emit_object(&mut self, id: ObjectId) -> Option<Emit> {
        self.emitted.insert(id).then_some(Emit::Object(id))
    }

    /// Requests the have tree prefixes a path will check, all roots at once.
    fn prefetch_have_path(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        let roots = self.have_roots.clone();
        for root in roots {
            let mut current = root;
            for component in path.split('/') {
                if !self.loaded.contains_key(&current) {
                    self.request(current);
                    break;
                }
                let next = match self.loaded.get(&current) {
                    Some(Loaded::Tree(info)) => info.entries.iter().find_map(|(name, kind)| {
                        if name == component
                            && let EntryInfo::Tree(id) = kind
                        {
                            Some(*id)
                        } else {
                            None
                        }
                    }),
                    _ => None,
                };
                match next {
                    Some(id) => current = id,
                    None => break,
                }
            }
        }
    }

    fn have_tree_at(&mut self, root: ObjectId, path: &str) -> Result<Option<ObjectId>, ()> {
        let mut current = root;
        if path.is_empty() {
            return Ok(Some(current));
        }
        for component in path.split('/') {
            if !self.loaded.contains_key(&current) {
                self.request(current);
                return Err(());
            }
            let next = match self.loaded.get(&current) {
                Some(Loaded::Tree(info)) => info.entries.iter().find_map(|(name, kind)| {
                    if name == component
                        && let EntryInfo::Tree(id) = kind
                    {
                        Some(*id)
                    } else {
                        None
                    }
                }),
                _ => None,
            };
            match next {
                Some(id) => current = id,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    /// The tree each have holds at `path`.
    fn have_trees_at(&mut self, path: &str) -> Result<Vec<ObjectId>, ()> {
        let roots = self.have_roots.clone();
        let mut trees = Vec::with_capacity(roots.len());
        for root in roots {
            trees.extend(self.have_tree_at(root, path)?);
        }
        Ok(trees)
    }

    /// The files and symlinks in `trees`, the haves' trees at `path`, by name.
    /// It asks in the same round for the subtrees the walk will compare with
    /// those of `walked`, so that a have costs no round per directory.
    fn files_in(
        &mut self,
        trees: &[ObjectId],
        path: &str,
        walked: &TreeInfo,
    ) -> Result<std::collections::HashSet<(String, ObjectId)>, ()> {
        let directories: std::collections::HashMap<&str, ObjectId> = walked
            .entries
            .iter()
            .filter_map(|(name, value)| match value {
                EntryInfo::Tree(id) => Some((name.as_str(), *id)),
                _ => None,
            })
            .collect();
        let mut files = std::collections::HashSet::new();
        for tree in trees {
            let Some(loaded) = self.loaded.get(tree).cloned() else {
                self.request(*tree);
                return Err(());
            };
            let Loaded::Tree(info) = loaded else { continue };
            for (name, value) in info.entries {
                match value {
                    EntryInfo::File(id) | EntryInfo::Symlink(id) => {
                        files.insert((name, id));
                    }
                    EntryInfo::Tree(id) => {
                        let changed = directories.get(name.as_str()).is_some_and(|new| *new != id);
                        if changed && tree_included(&join_path(path, &name), &self.prefixes) {
                            self.request(id);
                        }
                    }
                }
            }
        }
        Ok(files)
    }

    /// The next emit, or `None` when blocked on [`TreeWalker::wants`] or done.
    #[allow(
        clippy::should_implement_trait,
        reason = "the sketch's sans-IO state-machine name; it is not an Iterator"
    )]
    #[allow(
        clippy::too_many_lines,
        reason = "the DFS state machine's three task kinds read as one loop"
    )]
    pub fn next(&mut self) -> Option<Emit> {
        loop {
            let task = self.stack.pop()?;
            match task {
                WalkTask::Exact(id) => {
                    let Some(loaded) = self.loaded.get(&id) else {
                        self.request(id);
                        self.stack.push(WalkTask::Exact(id));
                        return None;
                    };
                    let absent = matches!(loaded, Loaded::Absent);
                    if absent {
                        if let Some(emit) = self.emit_missing(id) {
                            return Some(emit);
                        }
                    } else if let Some(emit) = self.emit_object(id) {
                        return Some(emit);
                    }
                }
                WalkTask::Tree(id, path) => {
                    if special(id) || !tree_included(&path, &self.prefixes) {
                        continue;
                    }
                    self.prefetch_have_path(&path);
                    let Ok(haves) = self.have_trees_at(&path) else {
                        self.stack.push(WalkTask::Tree(id, path));
                        return None;
                    };
                    if haves.contains(&id) {
                        continue;
                    }
                    let Some(loaded) = self.loaded.get(&id).cloned() else {
                        self.request(id);
                        self.stack.push(WalkTask::Tree(id, path));
                        return None;
                    };
                    let Loaded::Tree(info) = loaded else {
                        if let Some(emit) = self.emit_missing(id) {
                            return Some(emit);
                        }
                        continue;
                    };
                    let held = if self.closure == v1::Closure::Files {
                        let Ok(held) = self.files_in(&haves, &path, &info) else {
                            self.stack.push(WalkTask::Tree(id, path));
                            return None;
                        };
                        held
                    } else {
                        std::collections::HashSet::new()
                    };
                    let mut children = Vec::new();
                    for (name, value) in info.entries {
                        let child_path = join_path(&path, &name);
                        match value {
                            EntryInfo::Tree(child) => {
                                children.push(WalkTask::Tree(child, child_path));
                            }
                            EntryInfo::File(child) | EntryInfo::Symlink(child)
                                if self.closure == v1::Closure::Files
                                    && file_included(&child_path, &self.prefixes)
                                    && !held.contains(&(name.clone(), child)) =>
                            {
                                children.push(WalkTask::File(child));
                            }
                            EntryInfo::File(_) | EntryInfo::Symlink(_) => {}
                        }
                    }
                    self.prefetch_tasks(&children);
                    for child in children.into_iter().rev() {
                        self.stack.push(child);
                    }
                    if let Some(emit) = self.emit_object(id) {
                        return Some(emit);
                    }
                }
                WalkTask::File(id) => {
                    if special(id) {
                        continue;
                    }
                    let Some(loaded) = self.loaded.get(&id).cloned() else {
                        self.request(id);
                        self.stack.push(WalkTask::File(id));
                        return None;
                    };
                    match loaded {
                        Loaded::Absent | Loaded::Invalid => {
                            if let Some(emit) = self.emit_missing(id) {
                                return Some(emit);
                            }
                        }
                        Loaded::ChunkList(children) => {
                            let tasks: Vec<WalkTask> = children
                                .iter()
                                .map(|child| WalkTask::File(*child))
                                .collect();
                            self.prefetch_tasks(&tasks);
                            for task in tasks.into_iter().rev() {
                                self.stack.push(task);
                            }
                            if let Some(emit) = self.emit_object(id) {
                                return Some(emit);
                            }
                        }
                        Loaded::Leaf | Loaded::Tree(_) => {
                            if let Some(emit) = self.emit_object(id) {
                                return Some(emit);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// Whether a tree at `path` is a wanted path, an ancestor of one, or under
/// one.
fn tree_included(path: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() || path.is_empty() {
        return true;
    }
    let under =
        |a: &str, b: &str| a == b || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    prefixes.iter().any(|prefix| {
        under(path, prefix.trim_end_matches('/')) || under(prefix.trim_end_matches('/'), path)
    })
}

/// Whether a file at `path` is a wanted path or under one.
fn file_included(path: &str, prefixes: &[String]) -> bool {
    prefixes.is_empty()
        || prefixes.iter().any(|prefix| {
            let prefix = prefix.trim_end_matches('/');
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

struct CommitInfo {
    parents: Vec<ObjectId>,
    generation: Option<u64>,
}

enum KnownItem {
    Commit(CommitInfo),
    Other,
    Missing,
}

/// The `FetchCommits` plan, as a sans-IO state machine.
pub struct CommitPlanner {
    wants_input: Vec<ObjectId>,
    haves_input: Vec<ObjectId>,
    known: std::collections::HashMap<ObjectId, KnownItem>,
    to_fetch: Vec<ObjectId>,
    queued: std::collections::HashSet<ObjectId>,
    awaiting: std::collections::HashSet<ObjectId>,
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
            known: std::collections::HashMap::new(),
            to_fetch: Vec::new(),
            queued: std::collections::HashSet::new(),
            awaiting: std::collections::HashSet::new(),
        };
        for id in request.wants.iter().chain(&request.haves) {
            planner.enqueue(*id);
        }
        planner
    }

    fn enqueue(&mut self, id: ObjectId) {
        if id == ObjectId::ROOT_COMMIT || self.queued.contains(&id) || self.known.contains_key(&id)
        {
            return;
        }
        self.queued.insert(id);
        self.to_fetch.push(id);
    }

    /// The next round's ids to fetch, or `None` when the graph is known.
    pub fn wants(&mut self) -> Option<Vec<ObjectId>> {
        if !self.awaiting.is_empty() || self.to_fetch.is_empty() {
            return None;
        }
        let ids = std::mem::take(&mut self.to_fetch);
        self.awaiting = ids.iter().copied().collect();
        Some(ids)
    }

    /// Supplies one commit's parents and stored generation; `None` when the
    /// id is not a stored commit.
    pub fn feed(&mut self, id: ObjectId, commit: Option<(Vec<ObjectId>, Option<u64>)>) {
        self.awaiting.remove(&id);
        self.queued.remove(&id);
        match commit {
            Some((parents, generation)) => {
                for parent in &parents {
                    self.enqueue(*parent);
                }
                self.known.insert(
                    id,
                    KnownItem::Commit(CommitInfo {
                        parents,
                        generation,
                    }),
                );
            }
            None => {
                self.known.insert(id, KnownItem::Missing);
            }
        }
    }

    /// Supplies that `id` is stored but is not a commit (a commit whose parent
    /// id names a blob or tree, or a have of another kind, still plans as the
    /// old fetch did).
    pub fn feed_other(&mut self, id: ObjectId) {
        self.awaiting.remove(&id);
        self.queued.remove(&id);
        self.known.insert(id, KnownItem::Other);
    }

    /// Finishes the plan.
    pub fn finish(self) -> CommitPlan {
        debug_assert!(
            self.to_fetch.is_empty() && self.awaiting.is_empty(),
            "CommitPlanner finished with unanswered wants"
        );
        let known = &self.known;
        let mut missing = Vec::new();
        let mut unknown_haves = Vec::new();
        let mut excluded = std::collections::HashSet::new();
        for have in &self.haves_input {
            if is_stored_commit(known, *have) {
                commit_ancestors(known, *have, &mut excluded);
            } else {
                unknown_haves.push(*have);
            }
        }
        let mut wanted = std::collections::HashSet::new();
        let mut stack = Vec::new();
        for want in &self.wants_input {
            if is_stored_commit(known, *want) {
                stack.push(*want);
            } else {
                missing.push(*want);
            }
        }
        while let Some(id) = stack.pop() {
            if excluded.contains(&id) || !wanted.insert(id) {
                continue;
            }
            if let Some(KnownItem::Commit(info)) = known.get(&id) {
                for parent in &info.parents {
                    if *parent != ObjectId::ROOT_COMMIT && !excluded.contains(parent) {
                        stack.push(*parent);
                    }
                }
            }
        }
        let mut memo = std::collections::HashMap::new();
        for id in &wanted {
            if is_stored_commit(known, *id) {
                generation(known, *id, &mut memo);
            }
        }
        let mut ordered: Vec<(u64, ObjectId)> = wanted
            .into_iter()
            .filter(|id| is_stored(known, *id))
            .map(|id| {
                let generation = if is_stored_commit(known, id) {
                    *memo.get(&id).unwrap_or(&0)
                } else {
                    0
                };
                (generation, id)
            })
            .collect();
        ordered.sort_unstable();
        CommitPlan {
            order: ordered.into_iter().map(|(_, id)| id).collect(),
            missing,
            unknown_haves,
        }
    }
}

fn is_stored_commit(known: &std::collections::HashMap<ObjectId, KnownItem>, id: ObjectId) -> bool {
    matches!(known.get(&id), Some(KnownItem::Commit(_)))
}

fn is_stored(known: &std::collections::HashMap<ObjectId, KnownItem>, id: ObjectId) -> bool {
    matches!(
        known.get(&id),
        Some(KnownItem::Commit(_) | KnownItem::Other)
    )
}

fn commit_ancestors(
    known: &std::collections::HashMap<ObjectId, KnownItem>,
    root: ObjectId,
    out: &mut std::collections::HashSet<ObjectId>,
) {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT_COMMIT || out.contains(&id) {
            continue;
        }
        let Some(KnownItem::Commit(info)) = known.get(&id) else {
            continue;
        };
        out.insert(id);
        for parent in &info.parents {
            if *parent != ObjectId::ROOT_COMMIT {
                pending.push(*parent);
            }
        }
    }
}

fn generation(
    known: &std::collections::HashMap<ObjectId, KnownItem>,
    id: ObjectId,
    memo: &mut std::collections::HashMap<ObjectId, u64>,
) -> u64 {
    if id == ObjectId::ROOT_COMMIT {
        return 0;
    }
    if let Some(value) = memo.get(&id) {
        return *value;
    }
    let mut stack: Vec<(ObjectId, bool)> = vec![(id, false)];
    let mut visiting = std::collections::HashSet::new();
    while let Some((current, expanded)) = stack.pop() {
        if current == ObjectId::ROOT_COMMIT || memo.contains_key(&current) {
            continue;
        }
        let Some(KnownItem::Commit(info)) = known.get(&current) else {
            memo.insert(current, 0);
            continue;
        };
        if let Some(stored) = info.generation {
            memo.insert(current, stored);
            continue;
        }
        if expanded {
            visiting.remove(&current);
            let mut value = 0u64;
            for parent in &info.parents {
                if *parent == ObjectId::ROOT_COMMIT {
                    continue;
                }
                if is_stored_commit(known, *parent) {
                    value = value.max(*memo.get(parent).unwrap_or(&0));
                }
            }
            memo.insert(current, value + 1);
            continue;
        }
        if !visiting.insert(current) {
            continue;
        }
        stack.push((current, true));
        for parent in &info.parents {
            if *parent == ObjectId::ROOT_COMMIT
                || !is_stored_commit(known, *parent)
                || memo.contains_key(parent)
                || visiting.contains(parent)
            {
                continue;
            }
            stack.push((*parent, false));
        }
    }
    *memo.get(&id).unwrap_or(&0)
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
    /// Missing ids, on the first frame only.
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

/// Packs plan items into fetch frames (ADR 0127 decision 8).
pub struct ObjectFramer {
    budget: usize,
    next_index: usize,
    objects: Vec<Vec<u8>>,
    complete: Vec<bool>,
    bytes: usize,
    missing: Vec<Vec<u8>>,
    missing_taken: bool,
    emitted_any: bool,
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
            missing_taken: false,
            emitted_any: false,
        }
    }

    /// Sets the plan index the next pushed item has, for resume tokens.
    pub fn start_at(&mut self, start: usize) {
        self.next_index = start;
    }

    /// Records a missing id for the first frame.
    pub fn missing(&mut self, id: ObjectId) {
        self.missing.push(id.as_bytes().to_vec());
    }

    fn take_missing_if_first(&mut self) -> Vec<Vec<u8>> {
        if self.missing_taken {
            Vec::new()
        } else {
            self.missing_taken = true;
            std::mem::take(&mut self.missing)
        }
    }

    fn take_frame(&mut self, resume_next: usize) -> Frame {
        self.bytes = 0;
        self.emitted_any = true;
        Frame {
            objects: std::mem::take(&mut self.objects),
            complete: std::mem::take(&mut self.complete),
            parts: Vec::new(),
            resume_next,
            missing_ids: self.take_missing_if_first(),
            unknown_have_ids: Vec::new(),
        }
    }

    /// Pushes one plan item's encoding and complete flag; returns any frames
    /// this completed.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the sketch shares object encodings as an Arc; frames own their bytes"
    )]
    pub fn push(&mut self, id: ObjectId, encoding: Arc<[u8]>, complete: bool) -> Vec<Frame> {
        let index = self.next_index;
        let mut out = Vec::new();
        let len = encoding.len();
        if len > crate::limits::MAX_PART {
            if !self.objects.is_empty() {
                out.push(self.take_frame(index));
            }
            let mut offset = 0usize;
            while offset < len {
                let end = (offset + crate::limits::MAX_PART).min(len);
                let last = end == len;
                let part = v1::ObjectPart {
                    id: id.as_bytes().to_vec(),
                    size: len as u64,
                    offset: offset as u64,
                    data: encoding[offset..end].to_vec(),
                    complete,
                };
                self.emitted_any = true;
                out.push(Frame {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: vec![part],
                    resume_next: if last { index + 1 } else { index },
                    missing_ids: self.take_missing_if_first(),
                    unknown_have_ids: Vec::new(),
                });
                offset = end;
            }
            self.next_index = index + 1;
            return out;
        }
        if !self.objects.is_empty() && self.bytes + len > self.budget {
            out.push(self.take_frame(index));
        }
        self.objects.push(encoding.to_vec());
        self.complete.push(complete);
        self.bytes += len;
        self.next_index = index + 1;
        out
    }

    /// Finishes the stream, returning any remaining frames.
    pub fn finish(mut self) -> Vec<Frame> {
        if !self.objects.is_empty() {
            let resume_next = self.next_index;
            return vec![self.take_frame(resume_next)];
        }
        if !self.emitted_any {
            self.emitted_any = true;
            return vec![Frame {
                objects: Vec::new(),
                complete: Vec::new(),
                parts: Vec::new(),
                resume_next: self.next_index,
                missing_ids: self.take_missing_if_first(),
                unknown_have_ids: Vec::new(),
            }];
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use reef_objects::{Commit, EntryValue, Object, ObjectId, Person, Tree};

    use super::*;

    fn encode(object: &Object<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        object.encode(&mut bytes);
        bytes
    }

    type Rows = std::collections::HashMap<ObjectId, Option<(Vec<ObjectId>, Option<u64>)>>;

    fn drive(
        planner: &mut CommitPlanner,
        rows: &Rows,
        stored: &std::collections::HashSet<ObjectId>,
    ) {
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
        let rows = std::collections::HashMap::from([(commit_id, Some((vec![blob_id], None)))]);
        let stored = std::collections::HashSet::from([commit_id, blob_id]);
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
        let mut store: std::collections::HashMap<ObjectId, Vec<u8>> =
            std::collections::HashMap::new();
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
        let mut store: std::collections::HashMap<ObjectId, Vec<u8>> =
            std::collections::HashMap::new();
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
}
