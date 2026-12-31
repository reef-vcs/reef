//! git's id of a Reef tree, from its content (ADR 0128 decision 16). What is computed is kept
//! in `git_map`, and a tree git cannot encode is remembered as one. The migration verifier has
//! its own hasher, which checks the converter.

use std::collections::HashMap;

use futures::AsyncReadExt as _;
use jj_lib::backend::{Backend as _, BackendError, FileId};
use jj_lib::repo_path::RepoPath;
use reef_objects::git::{BlobHasher, GitEntry, GitHash, tree_id};
use reef_objects::{EntryValue, Object, ObjectId, decode};
use reef_pack::{GitMap, MapKind};

use super::git_check::{object, other};
use super::reef_backend::ReefBackend;

/// What one call may hash (ADR 0128 decision 15): files and symlinks, and their content. A
/// file or tree that already has a pair costs a lookup and counts for nothing, so a later call
/// goes on where this one stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckLimit {
    /// Files and symlinks.
    pub files: u64,
    /// Bytes of their content. The file that crosses this is still hashed, so a call always
    /// gets further.
    pub bytes: u64,
}

impl CheckLimit {
    /// For a caller that computes one tree of its own repository.
    pub(super) const NONE: CheckLimit = CheckLimit {
        files: u64::MAX,
        bytes: u64::MAX,
    };
}

impl Default for CheckLimit {
    fn default() -> Self {
        Self {
            files: 100_000,
            bytes: 1 << 30,
        }
    }
}

/// git's id of an object, or why there is none.
pub(super) enum Computed {
    Id(Vec<u8>),
    /// git has no encoding for it. Its content decides that, so it is remembered for a tree.
    Unencodable,
    /// Part of it is not here, or is not what its size says.
    Unread,
    /// The call hashed all it may.
    OverLimit,
}

/// git's id of the Reef tree `root`, from its content, hashing no more than `left` allows.
/// Every file, symlink and tree below it that had no checked pair and was computed gets one in
/// `git_map`; the caller flushes.
pub(super) async fn computed_tree_id(
    backend: &ReefBackend,
    root: ObjectId,
    hash: GitHash,
    left: &mut CheckLimit,
) -> Result<Computed, BackendError> {
    let map = backend.cache().git_map();
    let mut walk = Walk {
        backend,
        hash,
        left,
        known: HashMap::new(),
        computed: Vec::new(),
        unencodable: None,
    };
    let found = walk.tree(root).await?;
    // Recorded only once the walk is done: a lookup commits whatever pairs are waiting.
    for (kind, id) in walk.computed {
        if let Some(git) = walk.known.get(&(kind, id)) {
            map.record_checked(kind, git, &id).map_err(other)?;
        }
    }
    for tree in walk.unencodable.into_iter().flat_map(|at| [at, root]) {
        map.remember_unencodable(&tree, hash.id_len())
            .map_err(other)?;
    }
    Ok(found)
}

struct Walk<'a> {
    backend: &'a ReefBackend,
    hash: GitHash,
    left: &'a mut CheckLimit,
    known: HashMap<(MapKind, ObjectId), Vec<u8>>,
    computed: Vec<(MapKind, ObjectId)>,
    /// The tree the walk found git cannot encode.
    unencodable: Option<ObjectId>,
}

impl Walk<'_> {
    async fn tree(&mut self, root: ObjectId) -> Result<Computed, BackendError> {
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
            if map.is_unencodable(&id, hash.id_len()).map_err(other)? {
                return Ok(self.no_encoding(id));
            }
            let bytes = if id == ObjectId::EMPTY_TREE {
                None
            } else {
                let Some(bytes) = object(self.backend, id, "tree").await? else {
                    return Ok(Computed::Unread);
                };
                Some(bytes)
            };
            let entries = match bytes.as_deref().map(decode) {
                None => Vec::new(),
                Some(Ok(Object::Tree(tree))) => tree.entries,
                Some(_) => return Ok(self.no_encoding(id)),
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
                            return Ok(self.no_encoding(id));
                        }
                        children.push(commit.to_vec());
                        continue;
                    }
                };
                let git = match self.leaf(kind, child).await? {
                    Computed::Id(git) => git,
                    Computed::Unencodable => return Ok(self.no_encoding(id)),
                    stopped => return Ok(stopped),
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
                return Ok(self.no_encoding(id));
            };
            self.known.insert((MapKind::Tree, id), git);
            self.computed.push((MapKind::Tree, id));
            stack.pop();
        }
        Ok(self
            .known
            .get(&(MapKind::Tree, root))
            .cloned()
            .map_or(Computed::Unread, Computed::Id))
    }

    fn no_encoding(&mut self, tree: ObjectId) -> Computed {
        self.unencodable = Some(tree);
        Computed::Unencodable
    }

    /// git's id of the file or symlink `id`.
    async fn leaf(&mut self, kind: MapKind, id: ObjectId) -> Result<Computed, BackendError> {
        if let Some(git) = self.known.get(&(kind, id)) {
            return Ok(Computed::Id(git.clone()));
        }
        if let Some(git) = paired_of(&self.backend.cache().git_map(), kind, &id, self.hash)? {
            self.known.insert((kind, id), git.clone());
            return Ok(Computed::Id(git));
        }
        if self.left.files == 0 || self.left.bytes == 0 {
            return Ok(Computed::OverLimit);
        }
        let found = if kind == MapKind::File {
            file_id_of(self.backend, id, self.hash).await?
        } else {
            symlink_id_of(self.backend, id, self.hash).await?
        };
        let (git, size) = found;
        self.left.files -= 1;
        self.left.bytes = self.left.bytes.saturating_sub(size);
        if let Computed::Id(git) = &git {
            self.known.insert((kind, id), git.clone());
            self.computed.push((kind, id));
        }
        Ok(git)
    }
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

/// git's blob id of the file `id`'s content, and how much of it there is to read.
async fn file_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<(Computed, u64), BackendError> {
    let Some(bytes) = object(backend, id, "file").await? else {
        return Ok((Computed::Unread, 0));
    };
    if !matches!(decode(&bytes), Ok(Object::Blob(_) | Object::ChunkList(_))) {
        return Ok((Computed::Unencodable, 0));
    }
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
        let git = if read == size {
            hasher
                .finish(&id.hex())
                .map_or(Computed::Unencodable, Computed::Id)
        } else {
            Computed::Unread
        };
        Ok::<_, BackendError>((git, read))
    };
    // A chunk that is missing or is no chunk. Only a claim can bring such a file, and it must
    // not stand in the way of the next one.
    match read.await {
        Err(error @ (BackendError::ObjectNotFound { .. } | BackendError::ReadObject { .. })) => {
            tracing::warn!(file = %id.hex(), %error, "cannot read a file to check an old id");
            Ok((Computed::Unread, 0))
        }
        other => other,
    }
}

/// git's blob id of the symlink `id`'s target, and its length.
async fn symlink_id_of(
    backend: &ReefBackend,
    id: ObjectId,
    hash: GitHash,
) -> Result<(Computed, u64), BackendError> {
    let Some(bytes) = object(backend, id, "symlink").await? else {
        return Ok((Computed::Unread, 0));
    };
    let Ok(Object::Symlink(target)) = decode(&bytes) else {
        return Ok((Computed::Unencodable, 0));
    };
    let len = target.len() as u64;
    let mut hasher = BlobHasher::new(hash, len);
    hasher.update(target);
    let git = hasher
        .finish(&id.hex())
        .map_or(Computed::Unencodable, Computed::Id);
    Ok((git, len))
}
