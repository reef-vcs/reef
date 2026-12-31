//! Refs over `reef.store.v1` (ADR 0127 decisions 9, 10 and 12), driving
//! `reef-store-core`'s `RefPlan`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_store_core::errors::{invalid_argument, invalid_page_token, repository_not_found};
use reef_store_core::limits::RETAIN_FLOOR_MS;
use reef_store_core::log::op_chain;
use reef_store_core::names::{RefKey, RepoId, hex_of, parse_object_id};
use reef_store_core::refs::{Planned, Recorded, RefPlan, RefRow, RefWrite, validate_update_refs};
use reef_store_core::tokens::{Cursor, fingerprint, make, page_size, parse};
use tonic::Status;

use crate::memory::access::Granted;
use crate::memory::objects::{complete_commit_facts, mark_reachable, now_ms};
use crate::memory::{RefEntry, Shared};

/// `ListRefs` (ADR 0127 decision 9), paged by keyset cursor.
pub(crate) fn list_refs(
    shared: &Shared,
    granted: &Granted,
    request: v1::ListRefsRequest,
) -> Result<v1::ListRefsResponse, Status> {
    let limit = page_size(request.page_size)?;
    let data = shared.lock();
    let repo_id = granted.id();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(&request.repository));
    };
    let mut parts: Vec<Vec<u8>> = vec![b"list_refs".to_vec(), repo_id.as_bytes().to_vec()];
    for name in &request.bookmarks {
        parts.push(name.as_bytes().to_vec());
    }
    parts.push(vec![0xff]);
    for id in &request.change_ids {
        parts.push(id.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    let fp = fingerprint(&refs);
    let cursor = if request.page_token.is_empty() {
        None
    } else {
        match parse(&request.page_token, fp) {
            Some(Cursor::AfterRef(key)) => Some(key),
            _ => return Err(invalid_page_token()),
        }
    };
    let filtering = !request.bookmarks.is_empty() || !request.change_ids.is_empty();
    let filtered = repo.refs.iter().filter(|(key, _)| match key {
        RefKey::Bookmark(name) => {
            !filtering || request.bookmarks.iter().any(|wanted| wanted == name)
        }
        RefKey::ChangeId(id) => !filtering || request.change_ids.iter().any(|wanted| wanted == id),
    });
    let mut page: Vec<(&RefKey, &RefEntry)> = Vec::with_capacity(limit);
    let mut more = false;
    for (key, entry) in filtered {
        if cursor.as_ref().is_some_and(|after| key <= after) {
            continue;
        }
        if page.len() == limit {
            more = true;
            break;
        }
        page.push((key, entry));
    }
    let refs = page
        .iter()
        .map(|(key, entry)| v1::RefState {
            r#ref: Some(key.wire()),
            commit_id: entry.commit_id.clone(),
            visibility: i32::from(entry.visibility),
            owner_identity_id: entry.owner_identity_id.clone(),
            owner_token_id: entry.owner_token_id.clone(),
            updated_sequence: entry.updated_sequence,
        })
        .collect();
    let next_page_token = match (more, page.last()) {
        (true, Some((key, _))) => make(fp, &Cursor::AfterRef((*key).clone())),
        _ => String::new(),
    };
    Ok(v1::ListRefsResponse {
        refs,
        head_sequence: repo.head_sequence,
        next_page_token,
        epoch: data.epoch,
    })
}

/// `UpdateRefs` (ADR 0127 decisions 9 and 12).
pub(crate) fn update_refs(
    shared: &Shared,
    granted: &Granted,
    caller: &Caller,
    request: v1::UpdateRefsRequest,
) -> Result<v1::UpdateRefsResponse, Status> {
    let valid = validate_update_refs(request)?;
    let mut data = shared.lock();
    let epoch = data.epoch;
    let repo_id = granted.id().to_owned();
    let now = now_ms(data.clock_offset);
    let Some(mut repo) = data.repos.get(&repo_id).cloned() else {
        return Err(repository_not_found(&valid.repository));
    };
    let current: BTreeMap<RefKey, RefRow> = repo
        .refs
        .iter()
        .map(|(key, entry)| {
            let commit = parse_object_id(&entry.commit_id).ok_or_else(|| {
                invalid_argument("", "a stored ref names no commit id", BTreeMap::new())
            })?;
            Ok((
                key.clone(),
                RefRow {
                    commit,
                    visibility: entry.visibility,
                    owner_token_id: entry.owner_token_id.clone(),
                    owner_identity_id: entry.owner_identity_id.clone(),
                    updated_sequence: entry.updated_sequence,
                },
            ))
        })
        .collect::<Result<_, Status>>()?;
    let plan = match RefPlan::new(valid, current)? {
        Planned::AlreadyApplied => {
            return Ok(v1::UpdateRefsResponse {
                operation: None,
                head_sequence: repo.head_sequence,
                epoch,
            });
        }
        Planned::Plan(plan) => plan,
    };
    let mut facts = BTreeMap::new();
    for id in plan.new_commits() {
        facts.insert(id, complete_commit_facts(&repo, id));
    }
    let plan = plan.check_objects(&facts)?;
    let protected: BTreeSet<String> = repo.protected_bookmarks.iter().cloned().collect();
    let sequence = repo.head_sequence + 1;
    let repo_key: RepoId = repo.id.parse().map_err(|()| {
        invalid_argument("", "a stored repository id is not 16 hex", BTreeMap::new())
    })?;
    let recorded = Recorded {
        repo: repo_key,
        epoch,
        sequence,
        now_ms: now,
    };
    let applied = plan.apply(&protected, caller, recorded)?;
    let mut operation = applied.operation;
    let chain = op_chain(&repo.chain, &operation);
    operation.id = hex_of(&chain);
    repo.chain = chain;
    // What a ref stops naming stays for the retention window, as ANCHORED
    // promised.
    let mut left = HashSet::new();
    for write in &applied.writes {
        let (RefWrite::Upsert(key, _) | RefWrite::Delete(key)) = write;
        if let Some(id) = repo
            .refs
            .get(key)
            .and_then(|old| parse_object_id(&old.commit_id))
        {
            mark_reachable(&repo, id, &mut left);
        }
    }
    for id in left {
        if let Some(object) = repo.objects.get_mut(&id) {
            object.retained_until_ms = object.retained_until_ms.max(now + RETAIN_FLOOR_MS);
        }
    }
    for write in applied.writes {
        match write {
            RefWrite::Upsert(key, row) => {
                repo.refs.insert(
                    key,
                    RefEntry {
                        commit_id: row.commit.hex(),
                        visibility: row.visibility,
                        owner_token_id: row.owner_token_id,
                        owner_identity_id: row.owner_identity_id,
                        updated_sequence: row.updated_sequence,
                    },
                );
            }
            RefWrite::Delete(key) => {
                repo.refs.remove(&key);
            }
        }
    }
    repo.head_sequence = sequence;
    repo.operations.push(operation.clone());
    data.repos.insert(repo_id, repo);
    drop(data);
    shared.bump();
    Ok(v1::UpdateRefsResponse {
        operation: Some(operation),
        head_sequence: sequence,
        epoch,
    })
}
