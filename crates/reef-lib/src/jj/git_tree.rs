//! git's id of a Reef tree, from its content (ADR 0128 decision 16). What is computed is kept
//! in `git_map`. The migration verifier has its own hasher, which checks the converter.

use std::collections::HashMap;

use futures::AsyncReadExt as _;
use jj_lib::backend::{Backend as _, BackendError, FileId};
use jj_lib::repo_path::RepoPath;
use reef_objects::git::{BlobHasher, GitEntry, GitHash, tree_id};
use reef_objects::{EntryValue, Object, ObjectId, decode};
use reef_pack::{GitMap, MapKind};

use super::git_check::other;
use super::reef_backend::ReefBackend;

/// git's id of the Reef tree `root`, from its content; `None` when git has no encoding for
/// it. Every file, symlink and tree below it that had no checked pair and was computed gets
/// one in `git_map`; the caller flushes.
pub(super) async fn computed_tree_id(
    backend: &ReefBackend,
    root: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let map = backend.cache().git_map();
    let mut walk = Walk {
        backend,
        hash,
        known: HashMap::new(),
        computed: Vec::new(),
    };
    let found = walk.tree(root).await?;
    // Recorded only once the walk is done: a lookup commits whatever pairs are waiting.
    for (kind, id) in walk.computed {
        if let Some(git) = walk.known.get(&(kind, id)) {
            map.record_checked(kind, git, &id).map_err(other)?;
        }
    }
    Ok(found)
}

struct Walk<'a> {
    backend: &'a ReefBackend,
    hash: GitHash,
    known: HashMap<(MapKind, ObjectId), Vec<u8>>,
    computed: Vec<(MapKind, ObjectId)>,
}

impl Walk<'_> {
    async fn tree(&mut self, root: ObjectId) -> Result<Option<Vec<u8>>, BackendError> {
        let map = self.backend.cache().git_map();
        let hash = self.hash;
        let mut stack = vec![root];
        while let Some(&id) = stack.last() {
            if self.known.contains_key(&(MapKind::Tree, id)) {
                stack.pop();
                continue;
            }
            if let Some(git) = paired_of(&map, MapKind::Tree, &id, hash)? {
                self.known.insert((MapKind::Tree, id), git);
                stack.pop();
                continue;
            }
            let bytes = if id == ObjectId::EMPTY_TREE {
                None
            } else {
                Some(self.backend.object(id, "tree").await?)
            };
            let entries = match bytes.as_deref().map(decode) {
                None => Vec::new(),
                Some(Ok(Object::Tree(tree))) => tree.entries,
                Some(_) => return Ok(None),
            };
            let below: Vec<ObjectId> = entries
                .iter()
                .filter_map(|entry| match entry.value {
                    EntryValue::Tree(sub) if !self.known.contains_key(&(MapKind::Tree, sub)) => {
                        Some(sub)
                    }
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
                let Some(git) = self.leaf(kind, child).await? else {
                    return Ok(None);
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
            self.known.insert((MapKind::Tree, id), git);
            self.computed.push((MapKind::Tree, id));
            stack.pop();
        }
        Ok(self.known.get(&(MapKind::Tree, root)).cloned())
    }

    /// git's id of the file or symlink `id`.
    async fn leaf(&mut self, kind: MapKind, id: ObjectId) -> Result<Option<Vec<u8>>, BackendError> {
        if let Some(git) = self.known.get(&(kind, id)) {
            return Ok(Some(git.clone()));
        }
        if let Some(git) = paired_of(&self.backend.cache().git_map(), kind, &id, self.hash)? {
            self.known.insert((kind, id), git.clone());
            return Ok(Some(git));
        }
        let git = if kind == MapKind::File {
            file_id_of(self.backend, id, self.hash).await?
        } else {
            symlink_id_of(self.backend, id, self.hash).await?
        };
        if let Some(git) = &git {
            self.known.insert((kind, id), git.clone());
            self.computed.push((kind, id));
        }
        Ok(git)
    }
}

/// The checked git id of `id` under `hash`, if it has one.
fn paired_of(
    map: &GitMap<'_>,
    kind: MapKind,
    id: &ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let ids = map.to_git(kind, id).map_err(other)?;
    Ok(ids.into_iter().find(|git| git.len() == hash.id_len()))
}

/// git's blob id of the file `id`'s content; `None` when the content is not of its size.
pub(super) async fn file_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let file = FileId::from_bytes(id.as_bytes());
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
    if read != size {
        return Ok(None);
    }
    Ok(hasher.finish(&id.hex()).ok())
}

/// git's blob id of the symlink `id`'s target.
pub(super) async fn symlink_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<Option<Vec<u8>>, BackendError> {
    let bytes = backend.object(id, "symlink").await?;
    let Ok(Object::Symlink(target)) = decode(&bytes) else {
        return Ok(None);
    };
    let mut hasher = BlobHasher::new(hash, target.len() as u64);
    hasher.update(target);
    Ok(hasher.finish(&id.hex()).ok())
}
