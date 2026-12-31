//! Objects over `reef.store.v1` (ADR 0127 decisions 6, 7 and 8), driving
//! `reef-store-core`: verifying and storing what arrives, the three object
//! states, partial uploads per caller, and the two download streams.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::{Object, ObjectId, decode};
use reef_store_core::closure::{ClosureWalk, Node, WalkOutcome};
use reef_store_core::errors::{exhausted, repository_not_found};
use reef_store_core::limits::RETAIN_FLOOR_MS;
use reef_store_core::names::{parse_object_id, special};
use reef_store_core::objects::{
    PartStep, Partial as CorePartial, ValidPart, completes_part, inspect, part_step,
    validate_check, validate_confirm, validate_put, verify_assembled,
};
use reef_store_core::refs::CommitFacts;
use tonic::Status;

use crate::memory::access::Granted;
use crate::memory::{Partial, Repo, Shared, StoredObject};

pub(crate) use reef_store_core::objects::ts;

/// The current unix time plus `offset`, in milliseconds.
pub(crate) fn now_ms(offset: Duration) -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from((since + offset).as_millis()).unwrap_or(i64::MAX)
}

fn complete_cached(repo: &Repo, id: ObjectId) -> bool {
    repo.complete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&id)
}

/// Answers the walk's rounds from the repository's map.
fn drive_walk(repo: &Repo, roots: &[ObjectId], budget: Option<usize>) -> WalkOutcome {
    let mut walk = ClosureWalk::new(roots, budget);
    while let Some(ids) = walk.wants() {
        for id in ids {
            let node = repo.objects.get(&id).and_then(|stored| {
                let (facts, edges) = inspect(&stored.encoding).ok()?;
                let complete = complete_cached(repo, id);
                Some(Node {
                    facts,
                    complete,
                    edges: if complete { None } else { Some(edges) },
                })
            });
            walk.feed(id, node);
        }
    }
    walk.finish()
}

/// The store's state for the object `id` in `repo`.
pub(crate) fn object_state(repo: &Repo, id: &ObjectId) -> v1::ObjectState {
    if !repo.objects.contains_key(id) {
        return v1::ObjectState::Missing;
    }
    if complete_cached(repo, *id) {
        return v1::ObjectState::Complete;
    }
    let outcome = drive_walk(repo, &[*id], None);
    if outcome.clean() {
        repo.complete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(outcome.newly_complete.iter().copied());
        v1::ObjectState::Complete
    } else {
        v1::ObjectState::Present
    }
}

/// What `UpdateRefs` step 3 knows about one new commit.
pub(crate) fn complete_commit_facts(repo: &Repo, commit: ObjectId) -> CommitFacts {
    let Some(stored) = repo.objects.get(&commit) else {
        return CommitFacts {
            complete: false,
            is_commit: false,
            change_id: None,
            walk: Some(WalkOutcome {
                missing: vec![commit],
                ..WalkOutcome::default()
            }),
        };
    };
    let Ok(Object::Commit(object)) = decode(&stored.encoding) else {
        return CommitFacts {
            complete: false,
            is_commit: false,
            change_id: None,
            walk: Some(WalkOutcome {
                invalid: vec![commit],
                ..WalkOutcome::default()
            }),
        };
    };
    let change_id = Some(object.change_id);
    if complete_cached(repo, commit) {
        return CommitFacts {
            complete: true,
            is_commit: true,
            change_id,
            walk: None,
        };
    }
    let outcome = drive_walk(repo, &[commit], None);
    if outcome.clean() {
        repo.complete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(outcome.newly_complete.iter().copied());
    }
    let complete = outcome.clean();
    CommitFacts {
        complete,
        is_commit: true,
        change_id,
        walk: Some(outcome),
    }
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

/// Every object id a ref reaches.
pub(crate) fn reached_by_refs(repo: &Repo) -> HashSet<ObjectId> {
    let mut reachable = HashSet::new();
    for entry in repo.refs.values() {
        if let Some(id) = parse_object_id(&entry.commit_id) {
            mark_reachable(repo, id, &mut reachable);
        }
    }
    reachable
}

fn count_unreferenced(repo: &Repo) -> usize {
    let reachable = reached_by_refs(repo);
    repo.objects
        .keys()
        .filter(|id| !reachable.contains(id))
        .count()
}

/// `CheckObjects` (ADR 0127 decision 7).
pub(crate) fn check_objects(
    shared: &Shared,
    granted: &Granted,
    request: v1::CheckObjectsRequest,
) -> Result<v1::CheckObjectsResponse, Status> {
    let repo_id = granted.id();
    let ids = validate_check(&request)?;
    let mut data = shared.lock();
    let now = now_ms(data.clock_offset);
    let Some(repo) = data.repos.get_mut(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let states: Vec<v1::ObjectState> = ids.iter().map(|id| object_state(repo, id)).collect();
    let retain = now + RETAIN_FLOOR_MS;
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

/// `ConfirmObjects`. This store is its only replica, so it may always answer.
pub(crate) fn confirm_objects(
    shared: &Shared,
    granted: &Granted,
    request: v1::ConfirmObjectsRequest,
) -> Result<v1::ConfirmObjectsResponse, Status> {
    let ids = validate_confirm(&request)?;
    let data = shared.lock();
    let Some(repo) = data.repos.get(granted.id()) else {
        return Err(repository_not_found(granted.id()));
    };
    let anchored = reached_by_refs(repo);
    let holds = ids
        .iter()
        .map(|id| {
            i32::from(if !repo.objects.contains_key(id) {
                v1::ObjectHold::None
            } else if anchored.contains(id) {
                v1::ObjectHold::Anchored
            } else {
                v1::ObjectHold::Temporary
            })
        })
        .collect();
    Ok(v1::ConfirmObjectsResponse {
        holds,
        epoch: data.epoch,
        head_sequence: repo.head_sequence,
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

/// Applies one part to the caller's partial upload of `part.id`.
fn apply_part(
    repo: &mut Repo,
    token_id: &str,
    part: &ValidPart,
    retain: i64,
) -> Result<v1::PartResult, Status> {
    let id = part.id;
    let result = |received: u64, state: v1::ObjectState| v1::PartResult {
        id: id.as_bytes().to_vec(),
        received,
        state: i32::from(state),
    };
    if let Some(stored) = repo.objects.get(&id) {
        let size = stored.encoding.len() as u64;
        let state = object_state(repo, &id);
        return Ok(result(size, state));
    }
    let key = (token_id.to_owned(), id);
    let existing = repo.partials.get(&key).map(|partial| CorePartial {
        size: partial.size,
        received: partial.bytes.len() as u64,
    });
    let step = part_step(existing.as_ref(), part)?;
    match step {
        PartStep::Probe { received } | PartStep::Ignore { received } => {
            if let Some(partial) = repo.partials.get_mut(&key) {
                partial.retained_until_ms = partial.retained_until_ms.max(retain);
            }
            Ok(result(received, v1::ObjectState::Unspecified))
        }
        PartStep::Append { .. } => {
            let partial = repo.partials.entry(key).or_insert_with(|| Partial {
                bytes: Vec::new(),
                size: part.size,
                retained_until_ms: retain,
            });
            partial.bytes.extend_from_slice(&part.data);
            partial.retained_until_ms = partial.retained_until_ms.max(retain);
            Ok(result(
                partial.bytes.len() as u64,
                v1::ObjectState::Unspecified,
            ))
        }
        PartStep::Complete => {
            let mut assembled = repo
                .partials
                .remove(&key)
                .map_or_else(Vec::new, |partial| partial.bytes);
            assembled.extend_from_slice(&part.data);
            let verified = verify_assembled(id, &assembled)?;
            insert_object(repo, id, Arc::clone(&verified.encoding), retain);
            let state = object_state(repo, &id);
            Ok(result(part.size, state))
        }
    }
}

/// `PutObjects` (ADR 0127 decision 7).
pub(crate) fn put_objects(
    shared: &Shared,
    granted: &Granted,
    caller: &Caller,
    request: v1::PutObjectsRequest,
) -> Result<v1::PutObjectsResponse, Status> {
    let repo_id = granted.id();
    let valid = validate_put(request)?;
    let mut data = shared.lock();
    let now = now_ms(data.clock_offset);
    let retain = now + RETAIN_FLOOR_MS;
    let Some(original) = data.repos.get(repo_id).cloned() else {
        return Err(repository_not_found(repo_id));
    };
    let mut repo = original;
    if let Some(limit) = shared.unreferenced_object_quota
        && count_unreferenced(&repo) >= limit
    {
        return Err(exhausted("unanchored_objects", 1000));
    }
    for verified in &valid.wholes {
        insert_object(
            &mut repo,
            verified.id,
            Arc::clone(&verified.encoding),
            retain,
        );
    }
    let mut part_results = Vec::with_capacity(valid.parts.len());
    for part in &valid.parts {
        let key = (caller.token_id.clone(), part.id);
        let existing = repo.partials.get(&key).map(|partial| CorePartial {
            size: partial.size,
            received: partial.bytes.len() as u64,
        });
        let completes = completes_part(existing.as_ref(), part);
        match apply_part(&mut repo, &caller.token_id, part, retain) {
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
    let ids: Vec<Vec<u8>> = valid
        .wholes
        .iter()
        .map(|verified| verified.id.as_bytes().to_vec())
        .collect();
    let states: Vec<i32> = valid
        .wholes
        .iter()
        .map(|verified| i32::from(object_state(&repo, &verified.id)))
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
