//! The two download streams over `reef.store.v1` (ADR 0127 decision 8):
//! plans, resume tokens and frame packing for `FetchObjects` and
//! `FetchCommits`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::{EntryValue, Object, ObjectId, decode};
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream;

use crate::memory::objects::object_state;
use crate::memory::{
    MAX_CHECK_IDS, MAX_COMMIT_IDS, MAX_HAVE_IDS, MAX_PART, Repo, Shared, fingerprint,
    invalid_argument, make_token, parse_token, repository_not_found,
};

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

    fn emit_tree(&mut self, root: ObjectId, root_path: &str) {
        let mut stack: Vec<PlanTask> = vec![PlanTask::Tree(root, root_path.to_owned())];
        while let Some(task) = stack.pop() {
            match task {
                PlanTask::Tree(id, path) => {
                    if id == ObjectId::EMPTY_TREE || id == ObjectId::ROOT_COMMIT {
                        continue;
                    }
                    if self.have_skips(id, &path) || !tree_included(&path, self.prefixes) {
                        continue;
                    }
                    let Ok(children) =
                        tree_tasks(self.repo, id, &path, self.closure, self.prefixes)
                    else {
                        self.add_missing(id);
                        continue;
                    };
                    self.add_object(id);
                    for child in children.into_iter().rev() {
                        stack.push(child);
                    }
                }
                PlanTask::File(id) => {
                    if id == ObjectId::EMPTY_TREE || id == ObjectId::ROOT_COMMIT {
                        continue;
                    }
                    let Ok(children) = file_children(self.repo, id) else {
                        self.add_missing(id);
                        continue;
                    };
                    self.add_object(id);
                    for child in children.into_iter().rev() {
                        stack.push(PlanTask::File(child));
                    }
                }
            }
        }
    }
}

enum PlanTask {
    Tree(ObjectId, String),
    File(ObjectId),
}

fn tree_tasks(
    repo: &Repo,
    id: ObjectId,
    path: &str,
    closure: v1::Closure,
    prefixes: &[String],
) -> Result<Vec<PlanTask>, ()> {
    let Some(stored) = repo.objects.get(&id) else {
        return Err(());
    };
    let Ok(Object::Tree(tree)) = decode(&stored.encoding) else {
        return Err(());
    };
    let mut children = Vec::new();
    for entry in &tree.entries {
        let child_path = join_path(path, entry.name);
        match &entry.value {
            EntryValue::Tree(child) => {
                children.push(PlanTask::Tree(*child, child_path));
            }
            EntryValue::File { id: child, .. }
                if closure == v1::Closure::Files && file_included(&child_path, prefixes) =>
            {
                children.push(PlanTask::File(*child));
            }
            EntryValue::Symlink(child)
                if closure == v1::Closure::Files && file_included(&child_path, prefixes) =>
            {
                children.push(PlanTask::File(*child));
            }
            _ => {}
        }
    }
    Ok(children)
}

fn file_children(repo: &Repo, id: ObjectId) -> Result<Vec<ObjectId>, ()> {
    let Some(stored) = repo.objects.get(&id) else {
        return Err(());
    };
    match decode(&stored.encoding) {
        Ok(Object::ChunkList(list)) => Ok(list.children.iter().map(|(child, _)| *child).collect()),
        Ok(_) => Ok(Vec::new()),
        Err(_) => Err(()),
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

fn commit_parents(repo: &Repo, id: ObjectId) -> Option<Vec<ObjectId>> {
    repo.objects
        .get(&id)
        .and_then(|stored| decode(&stored.encoding).ok())
        .and_then(|object| match object {
            Object::Commit(commit) => Some(commit.parents),
            _ => None,
        })
}

/// A commit's generation: the longest path from the root commit, counting
/// stored ancestors. Iterative post-order over the commit DAG.
fn generation(repo: &Repo, id: ObjectId, memo: &mut HashMap<ObjectId, u64>) -> u64 {
    if id == ObjectId::ROOT_COMMIT {
        return 0;
    }
    if let Some(value) = memo.get(&id) {
        return *value;
    }
    let mut stack: Vec<(ObjectId, bool)> = vec![(id, false)];
    let mut visiting: HashSet<ObjectId> = HashSet::new();
    while let Some((current, expanded)) = stack.pop() {
        if current == ObjectId::ROOT_COMMIT || memo.contains_key(&current) {
            continue;
        }
        if expanded {
            visiting.remove(&current);
            let Some(parents) = commit_parents(repo, current) else {
                memo.insert(current, 0);
                continue;
            };
            let mut value = 0u64;
            for parent in parents {
                if parent == ObjectId::ROOT_COMMIT {
                    continue;
                }
                if repo.objects.contains_key(&parent) {
                    value = value.max(*memo.get(&parent).unwrap_or(&0));
                }
            }
            memo.insert(current, value + 1);
            continue;
        }
        let Some(parents) = commit_parents(repo, current) else {
            memo.insert(current, 0);
            continue;
        };
        if !visiting.insert(current) {
            continue;
        }
        stack.push((current, true));
        for parent in parents {
            if parent == ObjectId::ROOT_COMMIT
                || !repo.objects.contains_key(&parent)
                || memo.contains_key(&parent)
                || visiting.contains(&parent)
            {
                continue;
            }
            stack.push((parent, false));
        }
    }
    *memo.get(&id).unwrap_or(&0)
}

fn commit_ancestors(repo: &Repo, root: ObjectId, out: &mut HashSet<ObjectId>) {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT_COMMIT || out.contains(&id) {
            continue;
        }
        let Some(stored) = repo.objects.get(&id) else {
            continue;
        };
        let Ok(Object::Commit(commit)) = decode(&stored.encoding) else {
            continue;
        };
        out.insert(id);
        let parents = commit.parents.clone();
        for parent in parents {
            if parent != ObjectId::ROOT_COMMIT {
                pending.push(parent);
            }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reef_objects::{Commit, Object, ObjectId, Person};

    use super::*;
    use crate::memory::Repo;
    use crate::memory::StoredObject;
    use crate::memory::objects::{complete_commit_walk, mark_reachable};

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
        assert!(complete_commit_walk(&repo, tip).clean());
        let mut reachable = HashSet::new();
        mark_reachable(&repo, tip, &mut reachable);
        assert_eq!(reachable.len(), 20_000);
        let (items, missing, unknown) = fetch_commits_plan(&repo, &[tip], &[]);
        assert!(missing.is_empty() && unknown.is_empty());
        assert_eq!(items.len(), 20_000);
        assert!(items.iter().all(|item| item.complete));
    }
}
