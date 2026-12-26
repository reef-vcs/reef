//! Objects over `reef.store.v1` (ADR 0127 decisions 6, 7 and 8): verifying
//! and storing what arrives, the three object states, partial uploads per
//! caller, and the two download streams.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::{EntryValue, ID_LEN, Kind, Object, ObjectId, decode};
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream;

use crate::memory::{
    MAX_BATCH_BYTES, MAX_BATCH_ENTRIES, MAX_CHECK_IDS, MAX_COMMIT_IDS, MAX_HAVE_IDS, MAX_OBJECT,
    MAX_PART, Partial, Repo, Shared, StoredObject, fingerprint, invalid_argument, make_token,
    parse_token, repository_not_found,
};

/// The current unix time plus `offset`, in milliseconds.
pub(crate) fn now_ms(offset: Duration) -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from((since + offset).as_millis()).unwrap_or(i64::MAX)
}

/// `ms` as a protobuf timestamp.
pub(crate) fn ts(ms: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: i32::try_from(ms.rem_euclid(1000) * 1_000_000).unwrap_or(0),
    }
}

/// Why a set of objects is not a complete closure.
#[derive(Default)]
pub(crate) struct Walk {
    missing: Vec<ObjectId>,
    missing_set: HashSet<ObjectId>,
    invalid: Vec<ObjectId>,
    invalid_set: HashSet<ObjectId>,
    visited: HashSet<ObjectId>,
}

impl Walk {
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

    pub(crate) fn clean(&self) -> bool {
        self.missing.is_empty() && self.invalid.is_empty()
    }

    pub(crate) fn missing_hex(&self) -> Vec<String> {
        self.missing.iter().map(ObjectId::hex).collect()
    }

    pub(crate) fn invalid_hex(&self) -> Vec<String> {
        self.invalid.iter().map(ObjectId::hex).collect()
    }
}

/// Whether `id` is the root commit or the empty tree: never stored or sent,
/// so walks skip it (ADR 0128 decision 5).
fn special(id: ObjectId) -> bool {
    id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE
}

fn kind_of(object: &Object<'_>) -> Kind {
    match object {
        Object::Blob(_) => Kind::Blob,
        Object::ChunkList(_) => Kind::ChunkList,
        Object::Symlink(_) => Kind::Symlink,
        Object::Tree(_) => Kind::Tree,
        Object::Commit(_) => Kind::Commit,
    }
}

/// A blob's byte length or a chunk list's `total_size`.
fn content_size(object: &Object<'_>) -> Option<u64> {
    match object {
        Object::Blob(bytes) => Some(bytes.len() as u64),
        Object::ChunkList(list) => Some(list.total_size),
        _ => None,
    }
}

/// Looks `id` up and decodes it, recording what is absent or corrupt.
fn lookup<'a>(repo: &'a Repo, id: ObjectId, walk: &mut Walk) -> Option<Object<'a>> {
    let stored = repo.objects.get(&id);
    let Some(stored) = stored else {
        walk.add_missing(id);
        return None;
    };
    if let Ok(object) = decode(&stored.encoding) {
        Some(object)
    } else {
        walk.add_invalid(id);
        None
    }
}

fn walk_object(repo: &Repo, id: ObjectId, walk: &mut Walk, depth: u32) {
    if special(id) {
        return;
    }
    if depth > 256 {
        walk.add_invalid(id);
        return;
    }
    if !walk.visited.insert(id) {
        return;
    }
    let Some(object) = lookup(repo, id, walk) else {
        return;
    };
    match &object {
        Object::Blob(_) | Object::Symlink(_) => {}
        Object::Tree(tree) => {
            for entry in &tree.entries {
                walk_entry(repo, &entry.value, walk, depth);
            }
        }
        Object::ChunkList(list) => {
            let count = list.children.len();
            for (index, (child, child_size)) in list.children.iter().enumerate() {
                let is_last = index + 1 == count;
                let Some(child_object) = lookup(repo, *child, walk) else {
                    continue;
                };
                let kind = kind_of(&child_object);
                let kind_ok = if list.level == 0 {
                    kind == Kind::Blob
                } else if is_last {
                    match &child_object {
                        Object::Blob(_) => true,
                        Object::ChunkList(inner) => inner.level < list.level,
                        _ => false,
                    }
                } else {
                    matches!(&child_object, Object::ChunkList(inner) if inner.level + 1 == list.level)
                };
                if !kind_ok || content_size(&child_object) != Some(*child_size) {
                    walk.add_invalid(*child);
                    continue;
                }
                walk_object(repo, *child, walk, depth + 1);
            }
        }
        Object::Commit(commit) => {
            let parents = commit.parents.clone();
            let trees = commit.trees.clone();
            for parent in parents {
                if parent == ObjectId::ROOT_COMMIT {
                    continue;
                }
                expect_kind(repo, parent, Kind::Commit, walk, depth);
            }
            for tree in trees {
                if tree == ObjectId::EMPTY_TREE {
                    continue;
                }
                expect_kind(repo, tree, Kind::Tree, walk, depth);
            }
        }
    }
}

fn walk_entry(repo: &Repo, value: &EntryValue<'_>, walk: &mut Walk, depth: u32) {
    match value {
        EntryValue::File { id, size, .. } => {
            let Some(child) = lookup(repo, *id, walk) else {
                return;
            };
            let kind = kind_of(&child);
            if !matches!(kind, Kind::Blob | Kind::ChunkList) || content_size(&child) != Some(*size)
            {
                walk.add_invalid(*id);
                return;
            }
            walk_object(repo, *id, walk, depth + 1);
        }
        EntryValue::Symlink(id) => expect_kind(repo, *id, Kind::Symlink, walk, depth),
        EntryValue::Tree(id) => {
            if *id == ObjectId::EMPTY_TREE {
                return;
            }
            expect_kind(repo, *id, Kind::Tree, walk, depth);
        }
        EntryValue::GitSubmodule(_) => {}
    }
}

fn expect_kind(repo: &Repo, id: ObjectId, expected: Kind, walk: &mut Walk, depth: u32) {
    let Some(object) = lookup(repo, id, walk) else {
        return;
    };
    if kind_of(&object) != expected {
        walk.add_invalid(id);
        return;
    }
    walk_object(repo, id, walk, depth + 1);
}

/// The store's state for the object `id` in `repo`.
pub(crate) fn object_state(repo: &Repo, id: &ObjectId) -> v1::ObjectState {
    if !repo.objects.contains_key(id) {
        return v1::ObjectState::Missing;
    }
    let mut walk = Walk::default();
    walk_object(repo, *id, &mut walk, 0);
    if walk.clean() {
        v1::ObjectState::Complete
    } else {
        v1::ObjectState::Present
    }
}

/// Checks `commit` is a stored commit whose whole closure is complete.
pub(crate) fn complete_commit_walk(repo: &Repo, commit: ObjectId) -> Walk {
    let mut walk = Walk::default();
    let Some(stored) = repo.objects.get(&commit) else {
        walk.add_missing(commit);
        return walk;
    };
    match decode(&stored.encoding) {
        Ok(Object::Commit(_)) => walk_object(repo, commit, &mut walk, 0),
        _ => walk.add_invalid(commit),
    }
    walk
}

/// Marks every object reachable from `id` in `repo` through stored objects.
pub(crate) fn mark_reachable(repo: &Repo, id: ObjectId, out: &mut HashSet<ObjectId>) {
    if special(id) || !out.insert(id) {
        return;
    }
    let Some(stored) = repo.objects.get(&id) else {
        return;
    };
    let Ok(object) = decode(&stored.encoding) else {
        return;
    };
    let references: Vec<ObjectId> = object.references().collect();
    drop(object);
    for child in references {
        mark_reachable(repo, child, out);
    }
}

fn object_invalid_whole(index: usize, why: &str) -> Status {
    invalid_argument(
        reef_api::error::OBJECT_INVALID,
        format!("object {index} is not a valid object: {why}"),
        BTreeMap::from([
            ("index".to_owned(), index.to_string()),
            ("why".to_owned(), why.to_owned()),
        ]),
    )
}

fn object_invalid_id(id: &ObjectId, why: &str) -> Status {
    invalid_argument(
        reef_api::error::OBJECT_INVALID,
        format!("object {} is not valid: {why}", id.hex()),
        BTreeMap::from([
            ("id".to_owned(), id.hex()),
            ("why".to_owned(), why.to_owned()),
        ]),
    )
}

fn object_too_large(message: impl Into<String>, metadata: BTreeMap<String, String>) -> Status {
    invalid_argument(reef_api::error::OBJECT_TOO_LARGE, message, metadata)
}

fn batch_too_large(message: impl Into<String>) -> Status {
    invalid_argument(reef_api::error::BATCH_TOO_LARGE, message, BTreeMap::new())
}

/// `CheckObjects` (ADR 0127 decision 7).
pub(crate) fn check_objects(
    shared: &Shared,
    repo_id: &str,
    request: v1::CheckObjectsRequest,
) -> Result<v1::CheckObjectsResponse, Status> {
    if request.ids.len() > MAX_CHECK_IDS {
        return Err(invalid_argument(
            "",
            format!(
                "CheckObjects names {} ids; at most {MAX_CHECK_IDS}",
                request.ids.len()
            ),
            BTreeMap::new(),
        ));
    }
    for id in &request.ids {
        if id.len() != ID_LEN {
            return Err(invalid_argument(
                "",
                format!("an object id is {} bytes, not {ID_LEN}", id.len()),
                BTreeMap::new(),
            ));
        }
    }
    let mut data = shared.lock();
    let now = now_ms(data.clock_offset);
    let Some(repo) = data.repos.get_mut(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let ids: Vec<ObjectId> = request
        .ids
        .iter()
        .map(|id| ObjectId::from_bytes(id))
        .collect::<Result<_, _>>()
        .map_err(|_| invalid_argument("", "an object id is not 32 bytes", BTreeMap::new()))?;
    let states: Vec<v1::ObjectState> = ids.iter().map(|id| object_state(repo, id)).collect();
    let retain = now + crate::memory::RETAIN_MS;
    for (id, state) in ids.iter().zip(&states) {
        if *state != v1::ObjectState::Missing
            && let Some(object) = repo.objects.get_mut(id)
        {
            object.retained_until_ms = object.retained_until_ms.max(retain);
        }
    }
    Ok(v1::CheckObjectsResponse {
        states: states.into_iter().map(i32::from).collect(),
        retained_until: Some(ts(retain)),
    })
}

fn insert_object(repo: &mut Repo, id: ObjectId, encoding: Arc<[u8]>, retained_until_ms: i64) {
    if let Some(existing) = repo.objects.get_mut(&id) {
        existing.retained_until_ms = existing.retained_until_ms.max(retained_until_ms);
    } else {
        repo.objects.insert(
            id,
            StoredObject {
                encoding,
                retained_until_ms,
            },
        );
    }
}

/// Applies one part to the caller's partial upload of `id`.
fn apply_part(
    repo: &mut Repo,
    token_id: &str,
    id: ObjectId,
    part: &v1::ObjectPart,
    retain: i64,
) -> Result<v1::PartResult, Status> {
    if let Some(stored) = repo.objects.get(&id) {
        let size = stored.encoding.len() as u64;
        let state = object_state(repo, &id);
        return Ok(v1::PartResult {
            id: part.id.clone(),
            received: size,
            state: i32::from(state),
        });
    }
    let key = (token_id.to_owned(), id);
    if let Some(existing) = repo.partials.get(&key)
        && existing.size != part.size
    {
        return Err(object_invalid_id(
            &id,
            "the part's size differs from the partial upload's",
        ));
    }
    let held = repo.partials.get(&key).map_or(0usize, |p| p.bytes.len());
    // An empty part at offset 0 is a probe.
    if part.data.is_empty() && part.offset == 0 {
        if let Some(existing) = repo.partials.get_mut(&key) {
            existing.retained_until_ms = existing.retained_until_ms.max(retain);
        }
        return Ok(v1::PartResult {
            id: part.id.clone(),
            received: held as u64,
            state: 0,
        });
    }
    let offset = usize::try_from(part.offset).unwrap_or(usize::MAX);
    if offset != held {
        if let Some(existing) = repo.partials.get_mut(&key) {
            existing.retained_until_ms = existing.retained_until_ms.max(retain);
        }
        return Ok(v1::PartResult {
            id: part.id.clone(),
            received: held as u64,
            state: 0,
        });
    }
    let complete = held + part.data.len() == usize::try_from(part.size).unwrap_or(usize::MAX);
    if !complete {
        let partial = repo.partials.entry(key).or_insert_with(|| Partial {
            bytes: Vec::new(),
            size: part.size,
            retained_until_ms: retain,
        });
        partial.bytes.extend_from_slice(&part.data);
        partial.retained_until_ms = partial.retained_until_ms.max(retain);
        return Ok(v1::PartResult {
            id: part.id.clone(),
            received: partial.bytes.len() as u64,
            state: 0,
        });
    }
    let mut assembled = repo
        .partials
        .remove(&key)
        .map_or_else(Vec::new, |partial| partial.bytes);
    assembled.extend_from_slice(&part.data);
    if ObjectId::of(&assembled) != id {
        return Err(object_invalid_id(
            &id,
            "the assembled bytes hash to another id",
        ));
    }
    if let Err(error) = decode(&assembled) {
        return Err(object_invalid_id(&id, &error.to_string()));
    }
    insert_object(repo, id, Arc::from(assembled), retain);
    let state = object_state(repo, &id);
    Ok(v1::PartResult {
        id: part.id.clone(),
        received: part.size,
        state: i32::from(state),
    })
}

/// `PutObjects` (ADR 0127 decision 7).
pub(crate) fn put_objects(
    shared: &Shared,
    repo_id: &str,
    caller: &Caller,
    request: v1::PutObjectsRequest,
) -> Result<v1::PutObjectsResponse, Status> {
    let entries = request.objects.len() + request.parts.len();
    if entries > MAX_BATCH_ENTRIES {
        return Err(batch_too_large(format!(
            "PutObjects names {entries} entries; at most {MAX_BATCH_ENTRIES}"
        )));
    }
    let bytes: usize = request
        .objects
        .iter()
        .map(Vec::len)
        .chain(request.parts.iter().map(|part| part.data.len()))
        .fold(0usize, usize::saturating_add);
    if bytes > MAX_BATCH_BYTES {
        return Err(batch_too_large(format!(
            "PutObjects carries {bytes} bytes; at most {MAX_BATCH_BYTES}"
        )));
    }
    for (index, object) in request.objects.iter().enumerate() {
        if object.len() > MAX_PART {
            return Err(object_too_large(
                format!("object {index} is over {MAX_PART} bytes"),
                BTreeMap::from([("index".to_owned(), index.to_string())]),
            ));
        }
    }
    for part in &request.parts {
        if part.id.len() != ID_LEN {
            return Err(invalid_argument(
                "",
                format!("a part's id is {} bytes, not {ID_LEN}", part.id.len()),
                BTreeMap::new(),
            ));
        }
        if part.size > MAX_OBJECT as u64 {
            return Err(object_too_large(
                format!("an object of {} bytes is over {MAX_OBJECT}", part.size),
                BTreeMap::new(),
            ));
        }
        if part.data.len() > MAX_PART {
            return Err(object_too_large(
                format!("a part of {} bytes is over {MAX_PART}", part.data.len()),
                BTreeMap::new(),
            ));
        }
        if part.size <= MAX_PART as u64 {
            return Err(invalid_argument(
                "",
                "a part is for an object over 1 MiB",
                BTreeMap::new(),
            ));
        }
        if part.offset % MAX_PART as u64 != 0 {
            return Err(invalid_argument(
                "",
                "a part's offset is not a multiple of 1 MiB",
                BTreeMap::new(),
            ));
        }
        if !(part.data.is_empty() && part.offset == 0) {
            if part.offset >= part.size {
                return Err(invalid_argument(
                    "",
                    "a part's offset is at or past the object's size",
                    BTreeMap::new(),
                ));
            }
            let expected =
                usize::try_from((part.size - part.offset).min(MAX_PART as u64)).unwrap_or(MAX_PART);
            if part.data.len() != expected {
                return Err(invalid_argument(
                    "",
                    "a part's data does not match its offset and the object's size",
                    BTreeMap::new(),
                ));
            }
        }
    }
    // Validate every whole object before anything is stored.
    let mut wholes: Vec<(ObjectId, Arc<[u8]>)> = Vec::with_capacity(request.objects.len());
    for (index, object) in request.objects.iter().enumerate() {
        let id = ObjectId::of(object);
        if let Err(error) = decode(object) {
            return Err(object_invalid_whole(index, &error.to_string()));
        }
        wholes.push((id, Arc::from(object.as_slice())));
    }
    let mut data = shared.lock();
    let now = now_ms(data.clock_offset);
    let retain = now + crate::memory::RETAIN_MS;
    let Some(original) = data.repos.get(repo_id).cloned() else {
        return Err(repository_not_found(repo_id));
    };
    let mut repo = original.clone();
    for (id, encoding) in &wholes {
        insert_object(&mut repo, *id, Arc::clone(encoding), retain);
    }
    let mut part_results = Vec::with_capacity(request.parts.len());
    for part in &request.parts {
        let id = ObjectId::from_bytes(&part.id)
            .map_err(|_| invalid_argument("", "an object id is not 32 bytes", BTreeMap::new()))?;
        let key = (caller.token_id.clone(), id);
        let staged = repo.partials.get(&key);
        let held = staged.map_or(0usize, |partial| partial.bytes.len());
        let offset = usize::try_from(part.offset).unwrap_or(usize::MAX);
        let size = usize::try_from(part.size).unwrap_or(usize::MAX);
        let completes = staged.is_some_and(|partial| partial.size == part.size)
            && offset == held
            && held + part.data.len() == size;
        match apply_part(&mut repo, &caller.token_id, id, part, retain) {
            Ok(result) => part_results.push(result),
            Err(status) => {
                // A completing part whose bytes do not verify keeps nothing
                // of the object, its earlier parts included.
                if completes && let Some(actual) = data.repos.get_mut(repo_id) {
                    actual.partials.remove(&key);
                }
                return Err(status);
            }
        }
    }
    let ids: Vec<Vec<u8>> = wholes
        .iter()
        .map(|(id, _)| id.as_bytes().to_vec())
        .collect();
    let states: Vec<i32> = wholes
        .iter()
        .map(|(id, _)| i32::from(object_state(&repo, id)))
        .collect();
    data.repos.insert(repo_id.to_owned(), repo);
    drop(data);
    shared.bump();
    Ok(v1::PutObjectsResponse {
        ids,
        states,
        parts: part_results,
        retained_until: Some(ts(retain)),
    })
}

/// One object of a download plan.
struct PlanItem {
    id: ObjectId,
    encoding: Arc<[u8]>,
    complete: bool,
}

struct FetchContext<'a> {
    repo: &'a Repo,
    closure: v1::Closure,
    prefixes: &'a [String],
    have_roots: &'a [ObjectId],
    emitted: HashSet<ObjectId>,
    missing: Vec<ObjectId>,
    missing_set: HashSet<ObjectId>,
    items: Vec<PlanItem>,
}

impl FetchContext<'_> {
    fn add_missing(&mut self, id: ObjectId) {
        if self.missing_set.insert(id) {
            self.missing.push(id);
        }
    }

    fn add_object(&mut self, id: ObjectId) {
        if !self.emitted.insert(id) {
            return;
        }
        if let Some(stored) = self.repo.objects.get(&id) {
            self.items.push(PlanItem {
                id,
                encoding: Arc::clone(&stored.encoding),
                complete: object_state(self.repo, &id) == v1::ObjectState::Complete,
            });
        }
    }

    fn have_tree_at(&self, have_root: ObjectId, path: &str) -> Option<ObjectId> {
        let mut current = have_root;
        if path.is_empty() {
            return Some(current);
        }
        for component in path.split('/') {
            let stored = self.repo.objects.get(&current)?;
            let Ok(Object::Tree(tree)) = decode(&stored.encoding) else {
                return None;
            };
            let mut next = None;
            for entry in &tree.entries {
                if entry.name == component {
                    if let EntryValue::Tree(id) = entry.value {
                        next = Some(id);
                    }
                    break;
                }
            }
            current = next?;
        }
        Some(current)
    }

    fn have_skips(&self, id: ObjectId, path: &str) -> bool {
        self.have_roots
            .iter()
            .any(|root| self.have_tree_at(*root, path) == Some(id))
    }

    fn emit_tree(&mut self, id: ObjectId, path: &str) {
        if id == ObjectId::EMPTY_TREE || id == ObjectId::ROOT_COMMIT {
            return;
        }
        if self.have_skips(id, path) || !tree_included(path, self.prefixes) {
            return;
        }
        let Some(stored) = self.repo.objects.get(&id) else {
            self.add_missing(id);
            return;
        };
        let Ok(object) = decode(&stored.encoding) else {
            self.add_missing(id);
            return;
        };
        let Object::Tree(tree) = &object else {
            self.add_missing(id);
            return;
        };
        self.add_object(id);
        let mut children = Vec::new();
        for entry in &tree.entries {
            let child_path = join_path(path, entry.name);
            match &entry.value {
                EntryValue::Tree(child) => children.push((Child::Tree(*child), child_path)),
                EntryValue::File { id: child, .. } if self.closure == v1::Closure::Files => {
                    children.push((Child::File(*child), child_path));
                }
                EntryValue::Symlink(child) if self.closure == v1::Closure::Files => {
                    children.push((Child::File(*child), child_path));
                }
                _ => {}
            }
        }
        drop(object);
        for (child, child_path) in children {
            match child {
                Child::Tree(id) => self.emit_tree(id, &child_path),
                Child::File(id) => {
                    if file_included(&child_path, self.prefixes) {
                        self.emit_file(id);
                    }
                }
            }
        }
    }

    fn emit_file(&mut self, id: ObjectId) {
        if id == ObjectId::EMPTY_TREE || id == ObjectId::ROOT_COMMIT {
            return;
        }
        let Some(stored) = self.repo.objects.get(&id) else {
            self.add_missing(id);
            return;
        };
        let children: Vec<ObjectId> = match decode(&stored.encoding) {
            Ok(Object::ChunkList(list)) => list.children.iter().map(|(id, _)| *id).collect(),
            Ok(_) => Vec::new(),
            Err(_) => {
                self.add_missing(id);
                return;
            }
        };
        self.add_object(id);
        for child in children {
            self.emit_file(child);
        }
    }
}

enum Child {
    Tree(ObjectId),
    File(ObjectId),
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

fn fetch_objects_plan(
    repo: &Repo,
    request: &v1::FetchObjectsRequest,
    ids: &[ObjectId],
    have_ids: &[ObjectId],
) -> (Vec<PlanItem>, Vec<ObjectId>) {
    let closure = v1::Closure::try_from(request.closure).unwrap_or(v1::Closure::Unspecified);
    let mut ctx = FetchContext {
        repo,
        closure,
        prefixes: &request.path_prefixes,
        have_roots: have_ids,
        emitted: HashSet::new(),
        missing: Vec::new(),
        missing_set: HashSet::new(),
        items: Vec::new(),
    };
    match closure {
        v1::Closure::Unspecified => {
            for id in ids {
                if repo.objects.contains_key(id) {
                    ctx.add_object(*id);
                } else {
                    ctx.add_missing(*id);
                }
            }
        }
        v1::Closure::Trees | v1::Closure::Files => {
            for id in ids {
                ctx.emit_tree(*id, "");
            }
        }
    }
    (ctx.items, ctx.missing)
}

fn invalid_resume_token() -> Status {
    invalid_argument(
        reef_api::error::INVALID_RESUME_TOKEN,
        "the resume token is not one this store issued for this request",
        BTreeMap::new(),
    )
}

fn fetch_fingerprint(
    tag: &[u8],
    repo_id: &str,
    ids_a: &[ObjectId],
    middle: &[u8],
    ids_b: &[ObjectId],
) -> u64 {
    let mut parts: Vec<Vec<u8>> = vec![tag.to_vec(), repo_id.as_bytes().to_vec(), middle.to_vec()];
    for id in ids_a {
        parts.push(id.as_bytes().to_vec());
    }
    for id in ids_b {
        parts.push(id.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    fingerprint(&refs)
}

fn fetch_objects_fp(
    repo_id: &str,
    ids: &[ObjectId],
    request: &v1::FetchObjectsRequest,
    have_ids: &[ObjectId],
) -> u64 {
    let mut middle = Vec::new();
    middle.push(u8::try_from(request.closure).unwrap_or(0));
    for prefix in &request.path_prefixes {
        middle.extend_from_slice(&(prefix.len() as u64).to_be_bytes());
        middle.extend_from_slice(prefix.as_bytes());
    }
    fetch_fingerprint(b"fetch_objects", repo_id, ids, &middle, have_ids)
}

struct Draft {
    objects: Vec<Vec<u8>>,
    complete: Vec<bool>,
    parts: Vec<v1::ObjectPart>,
    resume_next: usize,
}

/// `FetchObjects` (ADR 0127 decision 8).
pub(crate) fn fetch_objects(
    shared: &Shared,
    repo_id: &str,
    request: v1::FetchObjectsRequest,
) -> Result<BoxStream<v1::FetchObjectsResponse>, Status> {
    if request.ids.len() > MAX_CHECK_IDS {
        return Err(invalid_argument(
            "",
            format!(
                "FetchObjects names {} ids; at most {MAX_CHECK_IDS}",
                request.ids.len()
            ),
            BTreeMap::new(),
        ));
    }
    if request.have_ids.len() > MAX_HAVE_IDS {
        return Err(invalid_argument(
            "",
            format!(
                "FetchObjects names {} haves; at most {MAX_HAVE_IDS}",
                request.have_ids.len()
            ),
            BTreeMap::new(),
        ));
    }
    let parse = |raw: &[Vec<u8>]| -> Result<Vec<ObjectId>, Status> {
        raw.iter()
            .map(|id| {
                ObjectId::from_bytes(id).map_err(|_| {
                    invalid_argument(
                        "",
                        format!("an object id is {} bytes, not 32", id.len()),
                        BTreeMap::new(),
                    )
                })
            })
            .collect()
    };
    let ids = parse(&request.ids)?;
    let have_ids = parse(&request.have_ids)?;
    let data = shared.lock();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let (plan, missing) = fetch_objects_plan(repo, &request, &ids, &have_ids);
    let fp = fetch_objects_fp(repo_id, &ids, &request, &have_ids);
    let start = if request.resume_token.is_empty() {
        0
    } else {
        parse_token(&request.resume_token, fp, plan.len()).ok_or_else(invalid_resume_token)?
    };
    let budget = shared.frame_budget();
    let mut drafts: Vec<Draft> = Vec::new();
    let mut current = Draft {
        objects: Vec::new(),
        complete: Vec::new(),
        parts: Vec::new(),
        resume_next: start,
    };
    let mut current_bytes = 0usize;
    for (index, item) in plan.iter().enumerate().skip(start) {
        let len = item.encoding.len();
        if len > MAX_PART {
            if !current.objects.is_empty() {
                current.resume_next = index;
                drafts.push(current);
                current = Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: Vec::new(),
                    resume_next: index,
                };
                current_bytes = 0;
            }
            let mut offset = 0usize;
            while offset < len {
                let end = (offset + MAX_PART).min(len);
                let last = end == len;
                let part = v1::ObjectPart {
                    id: item.id.as_bytes().to_vec(),
                    size: len as u64,
                    offset: offset as u64,
                    data: item.encoding[offset..end].to_vec(),
                    complete: item.complete,
                };
                drafts.push(Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: vec![part],
                    resume_next: if last { index + 1 } else { index },
                });
                offset = end;
            }
            current.resume_next = index + 1;
        } else {
            if !current.objects.is_empty() && current_bytes + len > budget {
                current.resume_next = index;
                drafts.push(current);
                current = Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: Vec::new(),
                    resume_next: index,
                };
                current_bytes = 0;
            }
            current.objects.push(item.encoding.to_vec());
            current.complete.push(item.complete);
            current_bytes += len;
            current.resume_next = index + 1;
        }
    }
    if !current.objects.is_empty() {
        drafts.push(current);
    }
    if drafts.is_empty() {
        drafts.push(Draft {
            objects: Vec::new(),
            complete: Vec::new(),
            parts: Vec::new(),
            resume_next: plan.len(),
        });
    }
    let total = drafts.len();
    let missing_wire: Vec<Vec<u8>> = missing.iter().map(|id| id.as_bytes().to_vec()).collect();
    let mut frames: Vec<v1::FetchObjectsResponse> = drafts
        .into_iter()
        .enumerate()
        .map(|(index, draft)| v1::FetchObjectsResponse {
            objects: draft.objects,
            missing_ids: if index == 0 {
                missing_wire.clone()
            } else {
                Vec::new()
            },
            resume_token: make_token(fp, draft.resume_next),
            done: index + 1 == total,
            complete: draft.complete,
            parts: draft.parts,
        })
        .collect();
    if let Some(cut) = shared.cut_after()
        && cut < frames.len()
    {
        frames.truncate(cut);
    }
    Ok(Box::pin(tokio_stream::iter(frames.into_iter().map(Ok))))
}

/// A commit's generation: the longest path from the root commit, counting
/// stored ancestors.
fn generation(repo: &Repo, id: ObjectId, memo: &mut HashMap<ObjectId, u64>) -> u64 {
    if id == ObjectId::ROOT_COMMIT {
        return 0;
    }
    if let Some(value) = memo.get(&id) {
        return *value;
    }
    let best = repo
        .objects
        .get(&id)
        .and_then(|stored| decode(&stored.encoding).ok())
        .and_then(|object| match object {
            Object::Commit(commit) => Some(commit.parents),
            _ => None,
        });
    let Some(parents) = best else {
        return 0;
    };
    let mut value = 0u64;
    for parent in parents {
        if parent == ObjectId::ROOT_COMMIT {
            continue;
        }
        if repo.objects.contains_key(&parent) {
            value = value.max(generation(repo, parent, memo));
        }
    }
    let value = value + 1;
    memo.insert(id, value);
    value
}

fn commit_ancestors(repo: &Repo, root: ObjectId, out: &mut HashSet<ObjectId>) {
    if root == ObjectId::ROOT_COMMIT || out.contains(&root) {
        return;
    }
    let Some(stored) = repo.objects.get(&root) else {
        return;
    };
    let Ok(Object::Commit(commit)) = decode(&stored.encoding) else {
        return;
    };
    out.insert(root);
    let parents = commit.parents.clone();
    for parent in parents {
        if parent != ObjectId::ROOT_COMMIT {
            commit_ancestors(repo, parent, out);
        }
    }
}

fn fetch_commits_plan(
    repo: &Repo,
    wants: &[ObjectId],
    haves: &[ObjectId],
) -> (Vec<PlanItem>, Vec<ObjectId>, Vec<ObjectId>) {
    let mut missing = Vec::new();
    let mut unknown_haves = Vec::new();
    let mut excluded = HashSet::new();
    for have in haves {
        let is_commit = repo
            .objects
            .get(have)
            .and_then(|stored| decode(&stored.encoding).ok())
            .is_some_and(|object| matches!(object, Object::Commit(_)));
        if is_commit {
            commit_ancestors(repo, *have, &mut excluded);
        } else {
            unknown_haves.push(*have);
        }
    }
    let mut wanted = HashSet::new();
    let mut stack = Vec::new();
    for want in wants {
        let is_commit = repo
            .objects
            .get(want)
            .and_then(|stored| decode(&stored.encoding).ok())
            .is_some_and(|object| matches!(object, Object::Commit(_)));
        if is_commit {
            stack.push(*want);
        } else {
            missing.push(*want);
        }
    }
    while let Some(id) = stack.pop() {
        if excluded.contains(&id) || !wanted.insert(id) {
            continue;
        }
        let Some(stored) = repo.objects.get(&id) else {
            continue;
        };
        let Ok(Object::Commit(commit)) = decode(&stored.encoding) else {
            continue;
        };
        let parents = commit.parents.clone();
        for parent in parents {
            if parent != ObjectId::ROOT_COMMIT && !excluded.contains(&parent) {
                stack.push(parent);
            }
        }
    }
    let mut memo = HashMap::new();
    let mut ordered: Vec<(u64, ObjectId)> = wanted
        .into_iter()
        .map(|id| (generation(repo, id, &mut memo), id))
        .collect();
    ordered.sort_unstable();
    let items = ordered
        .into_iter()
        .filter_map(|(_, id)| {
            let stored = repo.objects.get(&id)?;
            Some(PlanItem {
                id,
                encoding: Arc::clone(&stored.encoding),
                complete: object_state(repo, &id) == v1::ObjectState::Complete,
            })
        })
        .collect();
    (items, missing, unknown_haves)
}

/// `FetchCommits` (ADR 0127 decision 8).
pub(crate) fn fetch_commits(
    shared: &Shared,
    repo_id: &str,
    request: v1::FetchCommitsRequest,
) -> Result<BoxStream<v1::FetchCommitsResponse>, Status> {
    if request.want_ids.len() > MAX_COMMIT_IDS || request.have_ids.len() > MAX_COMMIT_IDS {
        return Err(invalid_argument(
            "",
            format!("FetchCommits names at most {MAX_COMMIT_IDS} wants and haves"),
            BTreeMap::new(),
        ));
    }
    let parse = |raw: &[Vec<u8>]| -> Result<Vec<ObjectId>, Status> {
        raw.iter()
            .map(|id| {
                ObjectId::from_bytes(id).map_err(|_| {
                    invalid_argument(
                        "",
                        format!("a commit id is {} bytes, not 32", id.len()),
                        BTreeMap::new(),
                    )
                })
            })
            .collect()
    };
    let wants = parse(&request.want_ids)?;
    let haves = parse(&request.have_ids)?;
    let data = shared.lock();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let (plan, missing, unknown_haves) = fetch_commits_plan(repo, &wants, &haves);
    let fp = fetch_fingerprint(b"fetch_commits", repo_id, &wants, &[], &haves);
    let start = if request.resume_token.is_empty() {
        0
    } else {
        parse_token(&request.resume_token, fp, plan.len()).ok_or_else(invalid_resume_token)?
    };
    let budget = shared.frame_budget();
    let mut drafts: Vec<Draft> = Vec::new();
    let mut current = Draft {
        objects: Vec::new(),
        complete: Vec::new(),
        parts: Vec::new(),
        resume_next: start,
    };
    let mut current_bytes = 0usize;
    for (index, item) in plan.iter().enumerate().skip(start) {
        let len = item.encoding.len();
        if len > MAX_PART {
            if !current.objects.is_empty() {
                current.resume_next = index;
                drafts.push(current);
                current = Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: Vec::new(),
                    resume_next: index,
                };
                current_bytes = 0;
            }
            let mut offset = 0usize;
            while offset < len {
                let end = (offset + MAX_PART).min(len);
                let last = end == len;
                drafts.push(Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: vec![v1::ObjectPart {
                        id: item.id.as_bytes().to_vec(),
                        size: len as u64,
                        offset: offset as u64,
                        data: item.encoding[offset..end].to_vec(),
                        complete: item.complete,
                    }],
                    resume_next: if last { index + 1 } else { index },
                });
                offset = end;
            }
            current.resume_next = index + 1;
        } else {
            if !current.objects.is_empty() && current_bytes + len > budget {
                current.resume_next = index;
                drafts.push(current);
                current = Draft {
                    objects: Vec::new(),
                    complete: Vec::new(),
                    parts: Vec::new(),
                    resume_next: index,
                };
                current_bytes = 0;
            }
            current.objects.push(item.encoding.to_vec());
            current.complete.push(item.complete);
            current_bytes += len;
            current.resume_next = index + 1;
        }
    }
    if !current.objects.is_empty() {
        drafts.push(current);
    }
    if drafts.is_empty() {
        drafts.push(Draft {
            objects: Vec::new(),
            complete: Vec::new(),
            parts: Vec::new(),
            resume_next: plan.len(),
        });
    }
    let total = drafts.len();
    let missing_wire: Vec<Vec<u8>> = missing.iter().map(|id| id.as_bytes().to_vec()).collect();
    let unknown_wire: Vec<Vec<u8>> = unknown_haves
        .iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    let mut frames: Vec<v1::FetchCommitsResponse> = drafts
        .into_iter()
        .enumerate()
        .map(|(index, draft)| v1::FetchCommitsResponse {
            commits: draft.objects,
            missing_ids: if index == 0 {
                missing_wire.clone()
            } else {
                Vec::new()
            },
            unknown_have_ids: if index == 0 {
                unknown_wire.clone()
            } else {
                Vec::new()
            },
            resume_token: make_token(fp, draft.resume_next),
            done: index + 1 == total,
            complete: draft.complete,
            parts: draft.parts,
        })
        .collect();
    if let Some(cut) = shared.cut_after()
        && cut < frames.len()
    {
        frames.truncate(cut);
    }
    Ok(Box::pin(tokio_stream::iter(frames.into_iter().map(Ok))))
}

/// A commit's change id, for `CHANGE_ID_MISMATCH`.
pub(crate) fn commit_change_id(repo: &Repo, id: ObjectId) -> Option<[u8; 16]> {
    let stored = repo.objects.get(&id)?;
    let Ok(Object::Commit(commit)) = decode(&stored.encoding) else {
        return None;
    };
    Some(commit.change_id)
}
