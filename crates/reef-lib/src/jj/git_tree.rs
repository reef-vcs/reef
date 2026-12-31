//! git's id of a Reef tree, from its content (ADR 0128 decision 16). What is computed is kept
//! in `git_map`. The migration verifier has its own hasher, which checks the converter.

use std::collections::HashMap;

use futures::AsyncReadExt as _;
use jj_lib::backend::{Backend as _, BackendError, FileId};
use jj_lib::repo_path::RepoPath;
use reef_objects::git::{BlobHasher, GitEntry, GitHash, tree_id};
use reef_objects::{EntryValue, Object, ObjectId, decode};
use reef_pack::{GitMap, MapKind};

use super::git_check::{object, other};
use super::reef_backend::ReefBackend;

/// git's id of the Reef tree `root`, from its content. Every file, symlink and tree below it
/// that had no checked pair gets one in `git_map`; the caller flushes. `None` when git cannot
/// encode the tree, or an object of it is not here.
pub(super) async fn computed_tree_id(
    backend: &ReefBackend,
    root: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let map = backend.cache().git_map();
    let mut known: HashMap<(MapKind, ObjectId), Vec<u8>> = HashMap::new();
    // Recorded only once the walk is done: a lookup commits whatever pairs are waiting.
    let mut computed: Vec<(MapKind, ObjectId)> = Vec::new();
    let mut stack = vec![root];
    while let Some(&id) = stack.last() {
        if known.contains_key(&(MapKind::Tree, id)) {
            stack.pop();
            continue;
        }
        if let Some(git) = paired_of(&map, MapKind::Tree, &id, hash)? {
            known.insert((MapKind::Tree, id), git);
            stack.pop();
            continue;
        }
        let bytes = if id == ObjectId::EMPTY_TREE {
            None
        } else {
            let Some(bytes) = object(backend, id, "tree").await? else {
                return Ok(None);
            };
            Some(bytes)
        };
        let entries = match bytes.as_deref().map(decode) {
            None => Vec::new(),
            Some(Ok(Object::Tree(tree))) => tree.entries,
            Some(_) => return Ok(None),
        };
        let below: Vec<ObjectId> = entries
            .iter()
            .filter_map(|entry| match entry.value {
                EntryValue::Tree(sub) if !known.contains_key(&(MapKind::Tree, sub)) => Some(sub),
                _ => None,
            })
            .collect();
        if !below.is_empty() {
            stack.extend(below);
            continue;
        }
        let mut children = Vec::with_capacity(entries.len());
        for entry in &entries {
            let (kind, child) = match entry.value {
                EntryValue::Tree(child) => (MapKind::Tree, child),
                EntryValue::File { id, .. } => (MapKind::File, id),
                EntryValue::Symlink(id) => (MapKind::Symlink, id),
                EntryValue::GitSubmodule(commit) => {
                    if commit.len() != hash.id_len() {
                        return Ok(None);
                    }
                    children.push(commit.to_vec());
                    continue;
                }
            };
            let git = if let Some(git) = known.get(&(kind, child)) {
                git.clone()
            } else {
                let git = if let Some(git) = paired_of(&map, kind, &child, hash)? {
                    git
                } else {
                    let Some(git) = leaf_git_id(backend, kind, child, hash).await? else {
                        return Ok(None);
                    };
                    computed.push((kind, child));
                    git
                };
                known.insert((kind, child), git.clone());
                git
            };
            children.push(git);
        }
        let git_entries: Vec<GitEntry<'_>> = entries
            .iter()
            .zip(&children)
            .map(|(entry, git)| GitEntry {
                name: entry.name.as_bytes(),
                mode: entry.mode_bytes(),
                id: git,
            })
            .collect();
        let Ok(git) = tree_id(hash, &git_entries) else {
            return Ok(None);
        };
        known.insert((MapKind::Tree, id), git);
        computed.push((MapKind::Tree, id));
        stack.pop();
    }
    for (kind, id) in computed {
        if let Some(git) = known.get(&(kind, id)) {
            map.record_checked(kind, git, &id).map_err(other)?;
        }
    }
    Ok(known.remove(&(MapKind::Tree, root)))
}

/// The checked git id of `id` under `hash`, if it has one.
pub(super) fn paired_of(
    map: &GitMap<'_>,
    kind: MapKind,
    id: &ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let ids = map.to_git(kind, id).map_err(other)?;
    Ok(ids.into_iter().find(|git| git.len() == hash.id_len()))
}

/// git's id of the file or symlink `id`.
async fn leaf_git_id(
    backend: &ReefBackend,
    kind: MapKind,
    id: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    if kind == MapKind::File {
        file_id_of(backend, id, hash).await
    } else {
        symlink_id_of(backend, id, hash).await
    }
}

/// git's blob id of the file `id`'s content, or `None` when it is not all here.
async fn file_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let file = FileId::from_bytes(id.as_bytes());
    let read = async {
        let size = backend.file_size_for(&file).await?;
        let mut reader = backend.read_file(RepoPath::root(), &file).await?;
        let mut hasher = BlobHasher::new(hash, size);
        let mut buffer = vec![0; 1 << 16];
        let mut read = 0;
        loop {
            let n = reader.read(&mut buffer).await.map_err(other)?;
            if n == 0 {
                break;
            }
            read += n as u64;
            hasher.update(&buffer[..n]);
        }
        Ok::<_, BackendError>(
            (read == size)
                .then(|| hasher.finish(&id.hex()).ok())
                .flatten(),
        )
    };
    match read.await {
        Err(BackendError::ObjectNotFound { .. }) => Ok(None),
        other => other,
    }
}

/// git's blob id of the symlink `id`'s target.
async fn symlink_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let Some(bytes) = object(backend, id, "symlink").await? else {
        return Ok(None);
    };
    let Ok(Object::Symlink(target)) = decode(&bytes) else {
        return Ok(None);
    };
    let mut hasher = BlobHasher::new(hash, target.len() as u64);
    hasher.update(target);
    Ok(hasher.finish(&id.hex()).ok())
}
