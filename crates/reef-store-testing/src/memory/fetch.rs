//! The two download streams over `reef.store.v1` (ADR 0127 decision 8),
//! driving `reef-store-core`'s `TreeWalker`, `CommitPlanner` and
//! `ObjectFramer`.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::{Object, ObjectId, decode};
use reef_store_core::errors::{exhausted, repository_not_found};
use reef_store_core::fetch::{
    CommitPlanner, Emit, Frame, ObjectFramer, ResumeTokens, TreeWalker, validate_fetch_commits,
    validate_fetch_objects,
};
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::{self, Stream};

use crate::memory::Shared;
use crate::memory::access::Granted;
use crate::memory::objects::object_state;

/// The fetch streams each token has open.
pub(crate) type Fetches = Arc<Mutex<HashMap<String, usize>>>;

/// One of a token's places for a fetch stream, given back when dropped.
pub(crate) struct Place(Option<(Fetches, String)>);

impl Drop for Place {
    fn drop(&mut self) {
        let Some((fetches, token)) = &self.0 else {
            return;
        };
        let mut open = fetches.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = open.get_mut(token) {
            *count -= 1;
        }
    }
}

/// A place for one more stream of `caller`, where the store bounds them.
pub(crate) fn open(shared: &Shared, caller: &Caller) -> Result<Place, Status> {
    let Some(most) = shared.fetch_streams_per_token else {
        return Ok(Place(None));
    };
    let mut open = shared
        .fetches
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let count = open.entry(caller.token_id.clone()).or_insert(0);
    if *count >= most {
        return Err(exhausted("fetch_streams_per_token", 1000));
    }
    *count += 1;
    Ok(Place(Some((
        shared.fetches.clone(),
        caller.token_id.clone(),
    ))))
}

/// `stream`, holding `place` for as long as its body lives.
pub(crate) fn held<T: 'static>(stream: BoxStream<T>, place: Place) -> BoxStream<T> {
    struct Held<T> {
        stream: BoxStream<T>,
        _place: Place,
    }

    impl<T> Stream for Held<T> {
        type Item = Result<T, Status>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.stream.as_mut().poll_next(cx)
        }
    }

    Box::pin(Held {
        stream,
        _place: place,
    })
}

struct PlanItem {
    id: ObjectId,
    encoding: Arc<[u8]>,
    complete: bool,
}

/// Whether the walk reads these bytes to make its plan. Wrong bytes of any
/// other object are found only as it is sent.
fn planned_from(encoding: &[u8]) -> bool {
    matches!(decode(encoding), Ok(Object::Tree(_) | Object::ChunkList(_)))
}

/// The frames of `items` from `start`. The object of an item in `corrupt` is
/// listed missing and not sent.
fn pack(
    mut packer: ObjectFramer,
    items: &[PlanItem],
    start: usize,
    corrupt: &HashSet<ObjectId>,
) -> Vec<Frame> {
    packer.start_at(start);
    let mut built = Vec::new();
    for item in items.iter().skip(start) {
        if corrupt.contains(&item.id) {
            built.extend(packer.unreadable(item.id));
        } else {
            built.extend(packer.push(item.id, Arc::clone(&item.encoding), item.complete));
        }
    }
    built.extend(packer.finish());
    built
}

/// `FetchObjects` (ADR 0127 decision 8).
pub(crate) fn fetch_objects(
    shared: &Shared,
    granted: &Granted,
    mut request: v1::FetchObjectsRequest,
) -> Result<BoxStream<v1::FetchObjectsResponse>, Status> {
    let repo_id = granted.id();
    repo_id.clone_into(&mut request.repository);
    let valid = validate_fetch_objects(&request)?;
    let data = shared.lock();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let mut walker = TreeWalker::new(&valid);
    let mut items: Vec<PlanItem> = Vec::new();
    let mut missing: Vec<ObjectId> = Vec::new();
    loop {
        while let Some(emit) = walker.next() {
            match emit {
                Emit::Object(id) => {
                    let Some(stored) = repo.objects.get(&id) else {
                        return Err(Status::internal("a walked object is not stored"));
                    };
                    items.push(PlanItem {
                        id,
                        encoding: Arc::clone(&stored.encoding),
                        complete: object_state(repo, &id) == v1::ObjectState::Complete,
                    });
                }
                Emit::Missing(id) => missing.push(id),
            }
        }
        let wants = walker.wants();
        if wants.is_empty() {
            break;
        }
        for id in wants {
            let encoding = repo
                .objects
                .get(&id)
                .filter(|stored| !repo.corrupt.contains(&id) || !planned_from(&stored.encoding))
                .map(|stored| Arc::clone(&stored.encoding));
            walker.feed(id, encoding.as_deref());
        }
    }
    let ids: Vec<ObjectId> = items.iter().map(|item| item.id).collect();
    let (mut tokens, start) = ResumeTokens::open(valid.fingerprint, &ids, valid.resume)?;
    let mut packer = ObjectFramer::new(shared.frame_budget());
    for id in &missing {
        packer.missing(*id);
    }
    let mut responses: Vec<v1::FetchObjectsResponse> = pack(packer, &items, start, &repo.corrupt)
        .into_iter()
        .map(|frame| v1::FetchObjectsResponse {
            objects: frame.objects,
            missing_ids: frame.missing_ids,
            resume_token: tokens.at(frame.resume_next),
            done: false,
            complete: frame.complete,
            parts: frame.parts,
        })
        .collect();
    if let Some(last) = responses.last_mut() {
        last.done = true;
    }
    if let Some(cut) = shared.cut_after()
        && cut < responses.len()
    {
        responses.truncate(cut);
    }
    Ok(Box::pin(tokio_stream::iter(responses.into_iter().map(Ok))))
}

/// `FetchCommits` (ADR 0127 decision 8).
pub(crate) fn fetch_commits(
    shared: &Shared,
    granted: &Granted,
    mut request: v1::FetchCommitsRequest,
) -> Result<BoxStream<v1::FetchCommitsResponse>, Status> {
    let repo_id = granted.id();
    repo_id.clone_into(&mut request.repository);
    let valid = validate_fetch_commits(&request)?;
    let data = shared.lock();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(repo_id));
    };
    let mut planner = CommitPlanner::new(&valid);
    while let Some(ids) = planner.wants() {
        for id in ids {
            match repo.objects.get(&id) {
                None => planner.feed(id, None),
                Some(stored) => match decode(&stored.encoding) {
                    Ok(Object::Commit(commit)) => {
                        planner.feed(id, Some((commit.parents.clone(), None)));
                    }
                    _ => planner.feed_other(id),
                },
            }
        }
    }
    let plan = planner.finish();
    let mut items: Vec<PlanItem> = Vec::new();
    for id in &plan.order {
        if let Some(stored) = repo.objects.get(id) {
            items.push(PlanItem {
                id: *id,
                encoding: Arc::clone(&stored.encoding),
                complete: object_state(repo, id) == v1::ObjectState::Complete,
            });
        }
    }
    let ids: Vec<ObjectId> = items.iter().map(|item| item.id).collect();
    let (mut tokens, start) = ResumeTokens::open(valid.fingerprint, &ids, valid.resume)?;
    let mut packer = ObjectFramer::new(shared.frame_budget());
    for id in &plan.missing {
        packer.missing(*id);
    }
    let built = pack(packer, &items, start, &repo.corrupt);
    let unknown: Vec<Vec<u8>> = plan
        .unknown_haves
        .iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    let mut responses: Vec<v1::FetchCommitsResponse> = built
        .into_iter()
        .enumerate()
        .map(|(index, frame)| v1::FetchCommitsResponse {
            commits: frame.objects,
            missing_ids: frame.missing_ids,
            unknown_have_ids: if index == 0 {
                unknown.clone()
            } else {
                Vec::new()
            },
            resume_token: tokens.at(frame.resume_next),
            done: false,
            complete: frame.complete,
            parts: frame.parts,
        })
        .collect();
    if let Some(last) = responses.last_mut() {
        last.done = true;
    }
    if let Some(cut) = shared.cut_after()
        && cut < responses.len()
    {
        responses.truncate(cut);
    }
    Ok(Box::pin(tokio_stream::iter(responses.into_iter().map(Ok))))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use reef_api::store::v1;
    use reef_objects::{Commit, Object, ObjectId, Person};

    use super::*;
    use crate::memory::Repo;
    use crate::memory::StoredObject;
    use crate::memory::objects::{complete_commit_facts, mark_reachable, object_state};

    #[test]
    fn twenty_thousand_commit_chain_does_not_overflow() {
        let mut repo = Repo::default();
        let mut parent = ObjectId::ROOT_COMMIT;
        let person = Person {
            name: "Reef Conformance",
            email: "conformance@example.test",
            millis: 1_700_000_000_000,
            tz_minutes: 0,
        };
        for index in 0..20_000u32 {
            let mut change = [0u8; 16];
            change[..4].copy_from_slice(&index.to_le_bytes());
            let object = Object::Commit(Commit {
                parents: vec![parent],
                predecessors: Vec::new(),
                trees: vec![ObjectId::EMPTY_TREE],
                labels: Vec::new(),
                change_id: change,
                description: "a conformance commit",
                author: person.clone(),
                committer: person.clone(),
                git_origin: &[],
                signature: &[],
            });
            let mut encoding = Vec::new();
            object.encode(&mut encoding);
            let id = ObjectId::of(&encoding);
            repo.objects.insert(
                id,
                StoredObject {
                    encoding: Arc::from(encoding),
                    retained_until_ms: i64::MAX,
                },
            );
            parent = id;
        }
        let tip = parent;
        assert_eq!(object_state(&repo, &tip), v1::ObjectState::Complete);
        assert!(complete_commit_facts(&repo, tip).complete);
        let mut reachable = HashSet::new();
        mark_reachable(&repo, tip, &mut reachable);
        assert_eq!(reachable.len(), 20_000);
        let valid = validate_fetch_commits(&v1::FetchCommitsRequest {
            repository: "r".to_owned(),
            want_ids: vec![tip.as_bytes().to_vec()],
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("valid request");
        let mut planner = CommitPlanner::new(&valid);
        while let Some(ids) = planner.wants() {
            for id in ids {
                match repo.objects.get(&id) {
                    None => planner.feed(id, None),
                    Some(stored) => match decode(&stored.encoding) {
                        Ok(Object::Commit(commit)) => {
                            planner.feed(id, Some((commit.parents.clone(), None)));
                        }
                        _ => planner.feed_other(id),
                    },
                }
            }
        }
        let plan = planner.finish();
        assert!(plan.missing.is_empty() && plan.unknown_haves.is_empty());
        assert_eq!(plan.order.len(), 20_000);
    }
}
