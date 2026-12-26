//! Refs over `reef.store.v1` (ADR 0127 decisions 9, 10 and 12).

use std::collections::{BTreeMap, HashSet};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use tonic::Status;

use crate::memory::objects::{commit_change_id, complete_commit_walk, ts};
use crate::memory::{
    MAX_AGENT_BYTES, MAX_DESCRIPTION_BYTES, MAX_METADATA_ENTRIES, MAX_REF_UPDATES, RefEntry,
    RefKey, Shared, conflict, fingerprint, hash_hex, invalid_argument, is_lower_hex, make_token,
    now_ms, page_size, parse_object_id, parse_token, repository_not_found, resolved_repo,
};

/// Parses a 32-hex change id.
fn parse_change_id(text: &str) -> Option<[u8; 16]> {
    if !is_lower_hex(text, 32) {
        return None;
    }
    let mut out = [0u8; 16];
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[index] = u8::try_from(hi * 16 + lo).ok()?;
    }
    Some(out)
}

pub(crate) fn invalid_page_token() -> Status {
    invalid_argument(
        reef_api::error::INVALID_PAGE_TOKEN,
        "the page token is not one this store issued for this request",
        BTreeMap::new(),
    )
}

/// `ListRefs` (ADR 0127 decision 9).
pub(crate) fn list_refs(
    shared: &Shared,
    request: v1::ListRefsRequest,
) -> Result<v1::ListRefsResponse, Status> {
    let limit = page_size(request.page_size)?;
    let data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    let repo = &data.repos[&repo_id];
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
    let offset = if request.page_token.is_empty() {
        0
    } else {
        parse_token(&request.page_token, fp, repo.refs.len()).ok_or_else(invalid_page_token)?
    };
    let filtering = !request.bookmarks.is_empty() || !request.change_ids.is_empty();
    let filtered: Vec<(&RefKey, &RefEntry)> = repo
        .refs
        .iter()
        .filter(|(key, _)| match key {
            RefKey::Bookmark(name) => {
                !filtering || request.bookmarks.iter().any(|wanted| wanted == name)
            }
            RefKey::ChangeId(id) => {
                !filtering || request.change_ids.iter().any(|wanted| wanted == id)
            }
        })
        .collect();
    let end = (offset + limit).min(filtered.len());
    let page = &filtered[offset.min(filtered.len())..end];
    let refs = page
        .iter()
        .map(|(key, entry)| v1::RefState {
            r#ref: Some(key.wire()),
            commit_id: entry.commit_id.clone(),
            visibility: i32::from(entry.visibility),
            owner_identity_id: String::new(),
            owner_token_id: String::new(),
            updated_sequence: entry.updated_sequence,
        })
        .collect();
    let next_page_token = if end < filtered.len() {
        make_token(fp, end)
    } else {
        String::new()
    };
    Ok(v1::ListRefsResponse {
        refs,
        head_sequence: repo.head_sequence,
        next_page_token,
        epoch: data.epoch,
    })
}

fn visible_agent(agent: &str) -> bool {
    agent.len() <= MAX_AGENT_BYTES && agent.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn ref_moved(moved: &[(RefKey, String)]) -> Status {
    let count = moved.len();
    let listed: Vec<String> = moved
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(|(key, target)| format!("{}={target}", key.label()))
        .collect();
    conflict(
        reef_api::error::REF_MOVED,
        "a ref is not at the commit the update expected",
        BTreeMap::from([
            ("moved".to_owned(), listed.join("\n")),
            ("moved_count".to_owned(), count.to_string()),
        ]),
    )
}

fn objects_missing(missing: &[String], invalid: &[String]) -> Status {
    let missing_count = missing.len();
    let missing_listed: Vec<&str> = missing
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(String::as_str)
        .collect();
    let invalid_listed: Vec<&str> = invalid
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(String::as_str)
        .collect();
    conflict(
        reef_api::error::OBJECTS_MISSING,
        "a ref's new commit is not COMPLETE",
        BTreeMap::from([
            ("missing".to_owned(), missing_listed.join("\n")),
            ("missing_count".to_owned(), missing_count.to_string()),
            ("invalid".to_owned(), invalid_listed.join("\n")),
        ]),
    )
}

/// `UpdateRefs` (ADR 0127 decisions 9 and 12).
pub(crate) fn update_refs(
    shared: &Shared,
    caller: &Caller,
    request: v1::UpdateRefsRequest,
) -> Result<v1::UpdateRefsResponse, Status> {
    if request.updates.is_empty() || request.updates.len() > MAX_REF_UPDATES {
        return Err(invalid_argument(
            "",
            format!(
                "UpdateRefs takes 1 to {MAX_REF_UPDATES} updates, not {}",
                request.updates.len()
            ),
            BTreeMap::new(),
        ));
    }
    if request.description.len() > MAX_DESCRIPTION_BYTES {
        return Err(invalid_argument(
            "",
            format!("description is over {MAX_DESCRIPTION_BYTES} bytes"),
            BTreeMap::new(),
        ));
    }
    if !visible_agent(&request.agent) {
        return Err(invalid_argument(
            "",
            "agent is not visible ASCII of at most 256 bytes",
            BTreeMap::new(),
        ));
    }
    let mut keys = Vec::with_capacity(request.updates.len());
    let mut seen = HashSet::new();
    for update in &request.updates {
        let Some(wire) = update.r#ref.as_ref() else {
            return Err(invalid_argument(
                "",
                "an update names no ref",
                BTreeMap::new(),
            ));
        };
        let Some(key) = RefKey::from_wire(wire) else {
            return Err(invalid_argument(
                "",
                "an update names a ref that is not a bookmark or a 32-hex change id",
                BTreeMap::new(),
            ));
        };
        if !seen.insert(key.clone()) {
            return Err(invalid_argument(
                "",
                format!("the ref {} is updated twice", key.label()),
                BTreeMap::new(),
            ));
        }
        for commit in [&update.expected_commit_id, &update.new_commit_id] {
            if !commit.is_empty() && !is_lower_hex(commit, 64) {
                return Err(invalid_argument(
                    "",
                    "a commit id is not 64 lowercase hex digits",
                    BTreeMap::new(),
                ));
            }
        }
        if v1::Visibility::try_from(update.visibility).is_err() {
            return Err(invalid_argument(
                "",
                "visibility is not one of the protocol's values",
                BTreeMap::new(),
            ));
        }
        keys.push(key);
    }
    let mut data = shared.lock();
    let epoch = data.epoch;
    let repo_id = resolved_repo(&data, &request.repository)?;
    let now = now_ms(data.clock_offset);
    let Some(mut repo) = data.repos.get(&repo_id).cloned() else {
        return Err(repository_not_found(&request.repository));
    };
    let requested_visibility = |update: &v1::RefUpdate,
                                key: &RefKey,
                                existing: Option<&RefEntry>| {
        if matches!(key, RefKey::Bookmark(_)) {
            v1::Visibility::Shared
        } else {
            match v1::Visibility::try_from(update.visibility).unwrap_or(v1::Visibility::Unspecified)
            {
                v1::Visibility::Unspecified => {
                    existing.map_or(v1::Visibility::Shared, |entry| entry.visibility)
                }
                requested => requested,
            }
        }
    };
    // Step 1: a call whose every update already holds records nothing.
    let mut holds = Vec::with_capacity(request.updates.len());
    for (update, key) in request.updates.iter().zip(&keys) {
        let existing = repo.refs.get(key);
        let holds_one = if update.new_commit_id.is_empty() {
            existing.is_none()
        } else {
            existing.is_some_and(|entry| {
                entry.commit_id == update.new_commit_id
                    && entry.visibility == requested_visibility(update, key, Some(entry))
            })
        };
        holds.push(holds_one);
    }
    if holds.iter().all(|held| *held) {
        return Ok(v1::UpdateRefsResponse {
            operation: None,
            head_sequence: repo.head_sequence,
            epoch,
        });
    }
    // Step 2: expectations.
    let mut moved = Vec::new();
    for (update, key) in request.updates.iter().zip(&keys) {
        let current = repo
            .refs
            .get(key)
            .map_or("", |entry| entry.commit_id.as_str());
        if current != update.expected_commit_id {
            moved.push((key.clone(), current.to_owned()));
        }
    }
    if !moved.is_empty() {
        return Err(ref_moved(&moved));
    }
    // Step 3: new commits must be COMPLETE.
    let mut missing: Vec<String> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    for update in &request.updates {
        if update.new_commit_id.is_empty() {
            continue;
        }
        let Some(id) = parse_object_id(&update.new_commit_id) else {
            return Err(invalid_argument(
                "",
                "a commit id is not 64 lowercase hex digits",
                BTreeMap::new(),
            ));
        };
        let walk = complete_commit_walk(&repo, id);
        if !walk.clean() {
            for id in walk.missing_hex() {
                if !missing.contains(&id) {
                    missing.push(id);
                }
            }
            for id in walk.invalid_hex() {
                if !invalid.contains(&id) {
                    invalid.push(id);
                }
            }
        }
    }
    if !missing.is_empty() || !invalid.is_empty() {
        return Err(objects_missing(&missing, &invalid));
    }
    // Step 4: a change ref's commit carries its change id.
    for (update, key) in request.updates.iter().zip(&keys) {
        let RefKey::ChangeId(change_id) = key else {
            continue;
        };
        if update.new_commit_id.is_empty() {
            continue;
        }
        let Some(id) = parse_object_id(&update.new_commit_id) else {
            continue;
        };
        let Some(carried) = commit_change_id(&repo, id) else {
            return Err(invalid_argument(
                "",
                "a change ref must name a commit",
                BTreeMap::new(),
            ));
        };
        let Some(wanted) = parse_change_id(change_id) else {
            return Err(invalid_argument(
                "",
                "a change id is not 32 lowercase hex digits",
                BTreeMap::new(),
            ));
        };
        if carried != wanted {
            return Err(conflict(
                reef_api::error::CHANGE_ID_MISMATCH,
                "a change ref's commit carries another change id",
                BTreeMap::from([
                    ("change_id".to_owned(), change_id.clone()),
                    ("commit_id".to_owned(), update.new_commit_id.clone()),
                ]),
            ));
        }
    }
    // Step 5: bookmarks only landing moves.
    for (key, held) in keys.iter().zip(&holds) {
        if let RefKey::Bookmark(name) = key
            && repo.protected_bookmarks.contains(name)
            && !held
        {
            return Err(conflict(
                reef_api::error::BOOKMARK_PROTECTED,
                format!("bookmark {name} is moved only by landing"),
                BTreeMap::from([("bookmark".to_owned(), name.clone())]),
            ));
        }
    }
    // Step 6: apply atomically and record one operation.
    let sequence = repo.head_sequence + 1;
    let mut changes = Vec::with_capacity(request.updates.len());
    for (update, key) in request.updates.iter().zip(&keys) {
        let existing = repo.refs.get(key).cloned();
        let old_commit_id = existing
            .as_ref()
            .map(|e| e.commit_id.clone())
            .unwrap_or_default();
        let after_visibility = if update.new_commit_id.is_empty() {
            existing
                .as_ref()
                .map_or(v1::Visibility::Unspecified, |entry| entry.visibility)
        } else {
            requested_visibility(update, key, existing.as_ref())
        };
        let after_visibility = if matches!(key, RefKey::Bookmark(_)) {
            v1::Visibility::Shared
        } else {
            after_visibility
        };
        if update.new_commit_id.is_empty() {
            repo.refs.remove(key);
        } else {
            repo.refs.insert(
                key.clone(),
                RefEntry {
                    commit_id: update.new_commit_id.clone(),
                    visibility: after_visibility,
                    updated_sequence: sequence,
                },
            );
        }
        changes.push(v1::RefChange {
            r#ref: Some(key.wire()),
            old_commit_id,
            new_commit_id: update.new_commit_id.clone(),
            visibility: i32::from(after_visibility),
        });
    }
    repo.head_sequence = sequence;
    let operation = v1::StoreOperation {
        id: hash_hex(format!("{repo_id}:{sequence}").as_bytes()),
        repository_id: repo_id.clone(),
        sequence,
        kind: v1::StoreOperationKind::Refs.into(),
        recorded_at: Some(ts(now)),
        description: request.description,
        identity_id: String::new(),
        token_id: caller.token_id.clone(),
        agent: request.agent,
        ref_changes: changes,
        attributes: BTreeMap::new(),
    };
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
