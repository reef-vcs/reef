//! Git ids on a Reef-backend repository (ADR 0128 decisions 15 and 16): whether a commit and
//! the git commit body it names as its origin are a pair, the check of a claim on demand, and
//! what `git_map` pairs a git id with.
//!
//! Only `git_map` pairs a git id with a Reef object. `git_claims` says what to check, and the
//! migrator's record is never read here.

use std::collections::HashMap;

use futures::AsyncReadExt as _;
use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{Backend as _, BackendError, ChangeId, Commit, CommitId, FileId, Signature};
use jj_lib::git_backend::{extract_change_id_from_commit, synthetic_change_id_from_git_commit_id};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPath;
use reef_objects::git::{
    BlobHasher, GitEntry, GitHash, commit_id, hex, origin_signature, origin_tree, tree_id,
};
use reef_objects::{EntryValue, Object, ObjectId, decode};
use reef_pack::{GitMap, MapKind, Recorded};

use super::reef_backend::{ReefBackend, reef_commit_to_jj};

/// What jj writes to git for an empty name or email.
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

/// Whether the git commit body `origin` says what `commit` says: the same author and
/// committer, to the whole second jj reads from git; the same message; `parents` as its
/// parents (none for a child of the root commit); `tree` as its tree; its signature, or none;
/// and `change_id` as its change id. `parents` and `tree` are git's ids for `commit`'s own
/// parents and tree. A conflicted commit is no pair, and the caller does not ask about one.
///
/// `change_id` is what the caller knows of the git commit, never `commit`'s own: jj's
/// recorded id, or without one ADR 0130's. The predecessors are not checked, since a git
/// commit body has none.
pub(crate) fn commit_matches_origin(
    origin: &[u8],
    hash: gix::hash::Kind,
    commit: &Commit,
    change_id: &ChangeId,
    parents: &[gix::ObjectId],
    tree: &[u8],
) -> bool {
    let Ok(parsed) = gix::objs::CommitRef::from_bytes(origin, hash) else {
        return false;
    };
    let kind = if hash == gix::hash::Kind::Sha1 {
        GitHash::Sha1
    } else {
        GitHash::Sha256
    };
    let signed = origin_signature(kind, origin);
    let signature = commit.secure_sig.as_ref();
    parsed.tree().as_bytes() == tree
        && parsed.parents().eq(parents.iter().copied())
        && parsed.author().is_ok_and(|by| matches(by, &commit.author))
        && parsed
            .committer()
            .is_ok_and(|by| matches(by, &commit.committer))
        // jj's own reading of both, lossy where git's bytes are not UTF-8.
        && String::from_utf8_lossy(parsed.message) == commit.description
        && commit.change_id == *change_id
        && signature.map(|own| (own.sig.as_slice(), own.data.as_slice()))
            == signed.as_ref().map(|(sig, data)| (sig.as_slice(), data.as_slice()))
}

fn matches(git: gix::actor::SignatureRef<'_>, jj: &Signature) -> bool {
    let text = |bytes: &BStr| {
        if bytes == EMPTY_STRING_PLACEHOLDER {
            String::new()
        } else {
            bytes.to_str_lossy().into_owned()
        }
    };
    let time = git.time().unwrap_or_default();
    text(git.name) == jj.name
        && text(git.email) == jj.email
        && time.seconds.checked_mul(1000) == Some(jj.timestamp.timestamp.0)
        && jj.timestamp.tz_offset == time.offset.div_euclid(60)
}

/// The git ids, in hex, of the Reef tree `tree` (hex): those `git_map` pairs it with. When
/// there are none and the repository pairs git trees at all, git's id is computed from the
/// tree's content and recorded (ADR 0128 decision 16). None for a git-backed repository, for a
/// conflicted tree's key, and for a tree git cannot encode.
pub async fn tree_git_ids(repo: &ReadonlyRepo, tree: &str) -> Result<Vec<String>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(Vec::new());
    };
    let Some(tree) = reef_id(tree) else {
        return Ok(Vec::new());
    };
    let map = backend.cache().git_map();
    let mut ids = map.to_git(MapKind::Tree, &tree).map_err(other)?;
    if ids.is_empty()
        && let Some(hash) = map.id_len(MapKind::Tree).map_err(other)?.and_then(hash_of)
    {
        computed_tree_id(backend, tree, hash).await?;
        backend.cache().flush().map_err(other)?;
        ids = map.to_git(MapKind::Tree, &tree).map_err(other)?;
    }
    Ok(ids.iter().map(|id| hex(id)).collect())
}

/// The Reef commit (hex) that `git_map` pairs the git commit id `git` (hex) with: what a read
/// that grants on a commit id stored before a migration may compare with a current one.
pub fn checked_commit(repo: &ReadonlyRepo, git: &str) -> Result<Option<String>, BackendError> {
    checked(repo, MapKind::Commit, git)
}

/// [`checked_commit`] for a tree id.
pub fn checked_tree(repo: &ReadonlyRepo, git: &str) -> Result<Option<String>, BackendError> {
    checked(repo, MapKind::Tree, git)
}

fn checked(repo: &ReadonlyRepo, kind: MapKind, git: &str) -> Result<Option<String>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(None);
    };
    let Some(git) = git_id_bytes(git) else {
        return Ok(None);
    };
    Ok(backend
        .cache()
        .git_map()
        .to_reef(kind, &git)
        .map_err(other)?
        .map(|id| id.hex()))
}

/// The bytes of a full git id: 40 or 64 lowercase hex digits.
pub(crate) fn git_id_bytes(text: &str) -> Option<Vec<u8>> {
    [GitHash::Sha1, GitHash::Sha256]
        .into_iter()
        .find_map(|hash| hash.parse_hex(text).ok())
}

/// Whether this repository pairs, or claims to pair, any git commit: whether a caller may hold
/// commit ids from before a migration.
pub(crate) fn holds_git_commits(repo: &ReadonlyRepo) -> Result<bool, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(false);
    };
    let len = backend.cache().git_map().id_len(MapKind::Commit);
    Ok(len.map_err(other)?.is_some())
}

/// The commit the git commit `git_id` is here: `git_map`'s, else the first of its claims that
/// passes ADR 0128 decision 15's check, which is then recorded. Claims are checked in a fixed
/// order: commits `trunk()` reaches, then any bookmark's, then the rest, by id within each.
///
/// A call computes git's id of one snapshot at most, however many claims name `git_id`. The id
/// is recorded, so a later call goes on to a claim on another snapshot.
pub(crate) async fn commit_for_git_id(
    repo: &ReadonlyRepo,
    git_id: &[u8],
) -> Result<Option<CommitId>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(None);
    };
    let Some(hash) = hash_of(git_id.len()) else {
        return Ok(None);
    };
    let map = backend.cache().git_map();
    if let Some(reef) = map.to_reef(MapKind::Commit, git_id).map_err(other)? {
        return indexed(repo, &reef).await;
    }
    let claims = map.claims(MapKind::Commit, git_id).map_err(other)?;
    // An id nothing here names costs the two lookups above and no more.
    if claims.is_empty() {
        return Ok(None);
    }
    let mut budget = 1;
    for reef in in_checking_order(repo, claims).await? {
        if !claim_passes(backend, hash, git_id, reef, &mut budget).await? {
            continue;
        }
        let kept = match map
            .record_checked(MapKind::Commit, git_id, &reef)
            .map_err(other)?
        {
            Recorded::New | Recorded::Same => reef,
            Recorded::RefusedSecond { kept } => kept,
        };
        backend.cache().flush().map_err(other)?;
        return indexed(repo, &kept).await;
    }
    // What was computed of a claim that failed is kept, so the next call skips it.
    backend.cache().flush().map_err(other)?;
    Ok(None)
}

/// `reef` as a commit of this view's index, if it is one.
async fn indexed(repo: &ReadonlyRepo, reef: &ObjectId) -> Result<Option<CommitId>, BackendError> {
    let id = CommitId::from_bytes(reef.as_bytes());
    let known = repo.index().has_id(&id).await.map_err(other)?;
    Ok(known.then_some(id))
}

/// The claims that are commits of this view, in the order they are checked.
async fn in_checking_order(
    repo: &ReadonlyRepo,
    claims: Vec<ObjectId>,
) -> Result<Vec<ObjectId>, BackendError> {
    let view = repo.view();
    let trunk = super::revset::trunk(repo).map(|trunk| trunk.commit_id.to_id());
    let bookmarks: Vec<CommitId> = view
        .local_bookmarks()
        .flat_map(|(_, target)| target.adds().flatten().cloned())
        .chain(
            view.all_remote_bookmarks()
                .flat_map(|(_, remote)| remote.target.adds().flatten().cloned()),
        )
        .collect();
    let several = claims.len() > 1;
    let mut ranked = Vec::new();
    for reef in claims {
        let Some(id) = indexed(repo, &reef).await? else {
            continue;
        };
        let mut rank = 2;
        if several {
            for head in &bookmarks {
                if repo.index().is_ancestor(&id, head).await.map_err(other)? {
                    rank = 1;
                    break;
                }
            }
            if let Some(trunk) = &trunk
                && repo.index().is_ancestor(&id, trunk).await.map_err(other)?
            {
                rank = 0;
            }
        }
        ranked.push((rank, reef));
    }
    // Stable: within a rank the claims stay in id order.
    ranked.sort_by_key(|(rank, _)| *rank);
    Ok(ranked.into_iter().map(|(_, reef)| reef).collect())
}

/// Whether the claimed commit `reef` is the git commit `git_id`. Everything read from the
/// commit and its parents is compared first; git's id of the tree, which needs the tree's
/// files, last, and only while `budget` allows computing one.
async fn claim_passes(
    backend: &ReefBackend,
    hash: GitHash,
    git_id: &[u8],
    reef: ObjectId,
    budget: &mut u32,
) -> Result<bool, BackendError> {
    let Some(bytes) = object(backend, reef, "commit").await? else {
        return Ok(false);
    };
    let Ok(Object::Commit(commit)) = decode(&bytes) else {
        return Ok(false);
    };
    let origin = commit.git_origin;
    let [tree] = commit.trees.as_slice() else {
        return Ok(false);
    };
    if origin.is_empty() || commit_id(hash, origin).ok().as_deref() != Some(git_id) {
        return Ok(false);
    }
    let Ok(git_tree) = origin_tree(origin) else {
        return Ok(false);
    };
    let gix_hash = match hash {
        GitHash::Sha1 => gix::hash::Kind::Sha1,
        GitHash::Sha256 => gix::hash::Kind::Sha256,
    };
    let Ok(parsed) = gix::objs::CommitRef::from_bytes(origin, gix_hash) else {
        return Ok(false);
    };
    // ADR 0130's: a repository on Reef keeps none of jj's record of a git commit's change id.
    let change_id = extract_change_id_from_commit(&parsed)
        .unwrap_or_else(|| synthetic_change_id_from_git_commit_id(&CommitId::from_bytes(git_id)));
    let mut parents = Vec::new();
    // An origin with no parent matches a commit whose one parent is the root.
    if !(commit.parents.len() == 1 && commit.parents[0].as_bytes().iter().all(|b| *b == 0)) {
        for parent in &commit.parents {
            let Some(bytes) = object(backend, *parent, "commit").await? else {
                return Ok(false);
            };
            let Ok(Object::Commit(parent)) = decode(&bytes) else {
                return Ok(false);
            };
            if parent.git_origin.is_empty() {
                return Ok(false);
            }
            let Ok(id) = commit_id(hash, parent.git_origin) else {
                return Ok(false);
            };
            let Ok(id) = gix::ObjectId::try_from(id.as_slice()) else {
                return Ok(false);
            };
            parents.push(id);
        }
    }
    let Ok(jj) = reef_commit_to_jj(&commit, &bytes) else {
        return Ok(false);
    };
    if !commit_matches_origin(origin, gix_hash, &jj, &change_id, &parents, &git_tree) {
        return Ok(false);
    }
    let mut computed: Vec<Vec<u8>> = backend
        .cache()
        .git_map()
        .to_git(MapKind::Tree, tree)
        .map_err(other)?;
    computed.retain(|id| id.len() == hash.id_len());
    if computed.is_empty() {
        if *budget == 0 {
            return Ok(false);
        }
        *budget -= 1;
        computed.extend(computed_tree_id(backend, *tree, hash).await?);
    }
    Ok(computed.contains(&git_tree))
}

/// git's id of the Reef tree `root`, from its content. Every file, symlink and tree below it
/// that had no checked pair gets one in `git_map`; the caller flushes. `None` when git cannot
/// encode the tree, or an object of it is not here.
async fn computed_tree_id(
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
fn paired_of(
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

/// The object `id`, or `None` when it is not here: a claim may name what never was.
async fn object(
    backend: &ReefBackend,
    id: ObjectId,
    what: &'static str,
) -> Result<Option<std::sync::Arc<[u8]>>, BackendError> {
    match backend.object(id, what).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(BackendError::ObjectNotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A Reef tree or commit id written in hex.
fn reef_id(text: &str) -> Option<ObjectId> {
    let id = CommitId::try_from_hex(text)?;
    ObjectId::from_bytes(id.as_bytes()).ok()
}

fn hash_of(id_len: usize) -> Option<GitHash> {
    [GitHash::Sha1, GitHash::Sha256]
        .into_iter()
        .find(|hash| hash.id_len() == id_len)
}

fn other(error: impl std::error::Error + Send + Sync + 'static) -> BackendError {
    BackendError::Other(Box::new(error))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use jj_lib::backend::{CommitId, MillisSinceEpoch, SecureSig, Timestamp, TreeId};
    use jj_lib::merge::Merge;

    use super::*;

    const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    const PARENT: &str = "0123456789012345678901234567890123456789";

    fn id(hex: &str) -> gix::ObjectId {
        gix::ObjectId::from_hex(hex.as_bytes()).unwrap()
    }

    fn origin(headers: &str) -> Vec<u8> {
        let by = "A <a@example.com> 1700000000 +0100";
        format!("tree {TREE}\nparent {PARENT}\nauthor {by}\ncommitter {by}\n{headers}\nm\n")
            .into_bytes()
    }

    /// The commit jj reads from [`origin`] with no more headers.
    fn commit() -> Commit {
        let by = Signature {
            name: "A".to_owned(),
            email: "a@example.com".to_owned(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(1_700_000_000_000),
                tz_offset: 60,
            },
        };
        Commit {
            parents: vec![CommitId::from_bytes(id(PARENT).as_bytes())],
            predecessors: vec![],
            root_tree: Merge::resolved(TreeId::from_bytes(id(TREE).as_bytes())),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![7; 16]),
            description: "m\n".to_owned(),
            author: by.clone(),
            committer: by,
            secure_sig: None,
        }
    }

    fn pairs(origin: &[u8], commit: &Commit) -> bool {
        commit_matches_origin(
            origin,
            gix::hash::Kind::Sha1,
            commit,
            &ChangeId::new(vec![7; 16]),
            &[id(PARENT)],
            id(TREE).as_bytes(),
        )
    }

    #[test]
    fn a_near_copy_is_no_pair() {
        let plain = origin("");
        assert!(pairs(&plain, &commit()));

        let mut copy = commit();
        copy.change_id = ChangeId::new(vec![8; 16]);
        assert!(!pairs(&plain, &copy), "another change id");

        let mut copy = commit();
        copy.author.timestamp.timestamp = MillisSinceEpoch(1_700_000_000_001);
        assert!(!pairs(&plain, &copy), "other milliseconds of the author");
        let mut copy = commit();
        copy.committer.timestamp.timestamp = MillisSinceEpoch(1_700_000_000_999);
        assert!(!pairs(&plain, &copy), "other milliseconds of the committer");

        let mut copy = commit();
        copy.secure_sig = Some(SecureSig {
            data: plain.clone(),
            sig: b"another".to_vec(),
        });
        assert!(!pairs(&plain, &copy), "a signature the origin lacks");
        let signed = origin("gpgsig s\n");
        assert!(
            !pairs(&signed, &commit()),
            "no signature where the origin has one"
        );
        let mut own = commit();
        own.secure_sig = Some(SecureSig {
            data: plain.clone(),
            sig: b"s".to_vec(),
        });
        assert!(pairs(&signed, &own));
    }

    // A git commit body has no predecessors, so the check cannot tell these two apart.
    #[test]
    fn predecessors_are_not_checked() {
        let mut copy = commit();
        copy.predecessors = vec![CommitId::from_bytes(&[9; 20])];
        assert!(pairs(&origin(""), &copy));
    }
}
