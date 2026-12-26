//! Objects over `reef.store.v1` (ADR 0127 decisions 6, 7 and 8): verifying
//! and storing what arrives, the three object states, partial uploads per
//! caller, and the two download streams.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::{EntryValue, ID_LEN, Kind, Object, ObjectId, decode};
use tonic::Status;

use crate::memory::{
    MAX_BATCH_BYTES, MAX_BATCH_ENTRIES, MAX_CHECK_IDS, MAX_OBJECT, MAX_PART, Partial, Repo, Shared,
    StoredObject, invalid_argument, repository_not_found,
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

fn complete_cached(repo: &Repo, id: ObjectId) -> bool {
    repo.complete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&id)
}

/// Schedules `id` for its own contents to be checked unless it is special or
/// its whole closure was already checked complete.
fn schedule(id: ObjectId, walk: &mut Walk, pending: &mut Vec<ObjectId>) {
    if !special(id) && walk.visited.insert(id) {
        pending.push(id);
    }
}

/// Walks the closure of `root` iteratively: every edge is decoded and its
/// kind and size checked, and a child whose closure is cached complete is not
/// descended into again. A clean walk caches every visited object complete.
fn walk_closure(repo: &Repo, root: ObjectId, walk: &mut Walk) {
    if special(root) {
        return;
    }
    let mut pending: Vec<ObjectId> = Vec::new();
    schedule(root, walk, &mut pending);
    while let Some(id) = pending.pop() {
        let Some(object) = lookup(repo, id, walk) else {
            continue;
        };
        match &object {
            Object::Blob(_) | Object::Symlink(_) => {}
            Object::Tree(tree) => {
                for entry in &tree.entries {
                    match &entry.value {
                        EntryValue::File { id, size, .. } => {
                            let child = *id;
                            let Some(child_object) = lookup(repo, child, walk) else {
                                continue;
                            };
                            let kind = kind_of(&child_object);
                            if !matches!(kind, Kind::Blob | Kind::ChunkList)
                                || content_size(&child_object) != Some(*size)
                            {
                                walk.add_invalid(child);
                                continue;
                            }
                            if !complete_cached(repo, child) {
                                schedule(child, walk, &mut pending);
                            }
                        }
                        EntryValue::Symlink(child) => {
                            expect_kind(repo, *child, Kind::Symlink, walk, &mut pending);
                        }
                        EntryValue::Tree(child) => {
                            if *child != ObjectId::EMPTY_TREE {
                                expect_kind(repo, *child, Kind::Tree, walk, &mut pending);
                            }
                        }
                        EntryValue::GitSubmodule(_) => {}
                    }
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
                    if !complete_cached(repo, *child) {
                        schedule(*child, walk, &mut pending);
                    }
                }
            }
            Object::Commit(commit) => {
                for parent in &commit.parents {
                    if *parent != ObjectId::ROOT_COMMIT {
                        expect_kind(repo, *parent, Kind::Commit, walk, &mut pending);
                    }
                }
                for tree in &commit.trees {
                    if *tree != ObjectId::EMPTY_TREE {
                        expect_kind(repo, *tree, Kind::Tree, walk, &mut pending);
                    }
                }
            }
        }
    }
    if walk.clean() {
        repo.complete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(walk.visited.iter().copied());
    }
}

fn expect_kind(
    repo: &Repo,
    id: ObjectId,
    expected: Kind,
    walk: &mut Walk,
    pending: &mut Vec<ObjectId>,
) {
    let Some(object) = lookup(repo, id, walk) else {
        return;
    };
    if kind_of(&object) != expected {
        walk.add_invalid(id);
        return;
    }
    if !complete_cached(repo, id) {
        schedule(id, walk, pending);
    }
}

/// The store's state for the object `id` in `repo`.
pub(crate) fn object_state(repo: &Repo, id: &ObjectId) -> v1::ObjectState {
    if !repo.objects.contains_key(id) {
        return v1::ObjectState::Missing;
    }
    if complete_cached(repo, *id) {
        return v1::ObjectState::Complete;
    }
    let mut walk = Walk::default();
    walk_closure(repo, *id, &mut walk);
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
        Ok(Object::Commit(_)) => {
            if !complete_cached(repo, commit) {
                walk_closure(repo, commit, &mut walk);
            }
        }
        _ => walk.add_invalid(commit),
    }
    walk
}

/// Marks every object reachable from `id` in `repo` through stored objects.
pub(crate) fn mark_reachable(repo: &Repo, id: ObjectId, out: &mut HashSet<ObjectId>) {
    let mut pending = vec![id];
    while let Some(id) = pending.pop() {
        if special(id) || !out.insert(id) {
            continue;
        }
        let Some(stored) = repo.objects.get(&id) else {
            continue;
        };
        let Ok(object) = decode(&stored.encoding) else {
            continue;
        };
        pending.extend(object.references());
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

/// A commit's change id, for `CHANGE_ID_MISMATCH`.
pub(crate) fn commit_change_id(repo: &Repo, id: ObjectId) -> Option<[u8; 16]> {
    let stored = repo.objects.get(&id)?;
    let Ok(Object::Commit(commit)) = decode(&stored.encoding) else {
        return None;
    };
    Some(commit.change_id)
}
