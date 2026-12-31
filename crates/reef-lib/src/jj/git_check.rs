//! Git ids on a Reef-backend repository (ADR 0128 decisions 15 and 16): whether a commit and
//! the git commit body it names as its origin are a pair, the check of a claim on demand, and
//! what `git_map` pairs a git id with.
//!
//! Only `git_map` pairs a git id with a Reef object. `git_claims` says what to check, and the
//! migrator's record only refuses: a claim of an id it converted to another object.

use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{BackendError, ChangeId, Commit, CommitId, Signature};
use jj_lib::git_backend::{extract_change_id_from_commit, synthetic_change_id_from_git_commit_id};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_objects::git::{GitHash, commit_id, hex, origin_signature, origin_tree};
use reef_objects::{Object, ObjectId, decode};
use reef_pack::{GitMap, MapKind, Recorded};

use super::git_tree::{CheckLimit, Computed, computed_tree_id};
use super::reef_backend::{ReefBackend, reef_commit_to_jj};

/// What jj writes to git for an empty name or email.
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

/// Whether the git commit body `origin` says what `commit` says: the same author and
/// committer, to the whole second jj reads from git; the same message; `parents` as its
/// parents (none for a child of the root commit); `tree` as its tree; its signature, or none;
/// and `change_id` as its change id. `parents` and `tree` are git's ids for `commit`'s own
/// parents and tree. A conflicted commit is no pair: an origin with jj's `jj:trees` header is
/// one's, and its `tree` names only what git shows for the conflict.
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
    parsed.extra_headers().find("jj:trees").is_none()
        && parsed.tree().as_bytes() == tree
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
/// there are none, git's id is computed from the tree's content and recorded (ADR 0128
/// decision 16), but only while one of `named`, the git tree ids the caller would compare it
/// with, is paired with no tree: a paired id already says which tree it names. None for a
/// git-backed repository, for a conflicted tree's key, and for a tree git cannot encode.
pub async fn tree_git_ids(
    repo: &ReadonlyRepo,
    tree: &str,
    named: &[String],
) -> Result<Vec<String>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(Vec::new());
    };
    let Some(tree) = reef_id(tree) else {
        return Ok(Vec::new());
    };
    let map = backend.cache().git_map();
    let mut ids = map.to_git(MapKind::Tree, &tree).map_err(other)?;
    if ids.is_empty()
        && any_unpaired(&map, named)?
        && let Some(hash) = map.id_len(MapKind::Tree).map_err(other)?.and_then(hash_of)
    {
        computed_tree_id(backend, tree, hash, &mut CheckLimit { ..CheckLimit::NONE }).await?;
        backend.cache().flush().map_err(other)?;
        ids = map.to_git(MapKind::Tree, &tree).map_err(other)?;
    }
    Ok(ids.iter().map(|id| hex(id)).collect())
}

fn any_unpaired(map: &GitMap<'_>, named: &[String]) -> Result<bool, BackendError> {
    for id in named.iter().filter_map(|id| git_id_bytes(id)) {
        if map.to_reef(MapKind::Tree, &id).map_err(other)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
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

/// What [`commit_for_git_id`] found.
pub(crate) enum Lookup {
    Found(CommitId),
    Missing,
    /// The call hashed all its [`CheckLimit`] allows before it could tell.
    OverLimit,
}

/// What one lookup may still do.
struct Call {
    /// Whether a claim may still have its trees computed.
    slot: bool,
    left: CheckLimit,
}

/// Whether a claim is a pair, as far as this call can tell.
#[derive(PartialEq, Eq)]
enum Verdict {
    Passes,
    Fails,
    OverLimit,
}

/// The commit the git commit `git_id` is here: `git_map`'s, else the first of its claims that
/// passes ADR 0128 decision 15's check, which is then recorded. Claims are checked in a fixed
/// order: commits `trunk()` reaches, then any bookmark's, then the rest, by id within each.
///
/// A call computes git's ids for one claim's snapshots at most, its tree and its parents'
/// trees, however many claims name `git_id`, and hashes no more than `limit`. What it computes
/// is recorded, so a later call goes on from there. A claim with a tree git cannot encode, or
/// with an object that is not here, leaves the turn to the next one.
pub(crate) async fn commit_for_git_id(
    repo: &ReadonlyRepo,
    git_id: &[u8],
    limit: CheckLimit,
) -> Result<Lookup, BackendError> {
    let found = |id: Option<CommitId>| id.map_or(Lookup::Missing, Lookup::Found);
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(Lookup::Missing);
    };
    let Some(hash) = hash_of(git_id.len()) else {
        return Ok(Lookup::Missing);
    };
    let map = backend.cache().git_map();
    if let Some(reef) = map.to_reef(MapKind::Commit, git_id).map_err(other)? {
        return Ok(found(indexed(repo, &reef).await?));
    }
    let mut claims = map.claims(MapKind::Commit, git_id).map_err(other)?;
    // An id nothing here names costs the two lookups above and no more.
    if claims.is_empty() {
        return Ok(Lookup::Missing);
    }
    let converted = backend.cache().converted_to(MapKind::Commit, git_id);
    if let Some(converted) = converted.map_err(other)? {
        claims.retain(|claim| *claim == converted);
    }
    let mut call = Call {
        slot: true,
        left: limit,
    };
    for reef in in_checking_order(repo, claims).await? {
        match claim_passes(backend, hash, git_id, reef, &mut call).await? {
            Verdict::Passes => {}
            Verdict::Fails => continue,
            Verdict::OverLimit => {
                backend.cache().flush().map_err(other)?;
                return Ok(Lookup::OverLimit);
            }
        }
        let kept = match map
            .record_checked(MapKind::Commit, git_id, &reef)
            .map_err(other)?
        {
            Recorded::New | Recorded::Same => reef,
            Recorded::RefusedSecond { kept } => kept,
        };
        backend.cache().flush().map_err(other)?;
        return Ok(found(indexed(repo, &kept).await?));
    }
    // What was computed of a claim that failed is kept, so the next call skips it.
    backend.cache().flush().map_err(other)?;
    Ok(Lookup::Missing)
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
/// commit and its parents is compared first; git's ids of its tree and its parents' trees,
/// which need those trees' files, last. The parents' are checked too because the commit's own
/// diff is made against them, and a parent's origin is as easy to copy as the commit's.
async fn claim_passes(
    backend: &ReefBackend,
    hash: GitHash,
    git_id: &[u8],
    reef: ObjectId,
    call: &mut Call,
) -> Result<Verdict, BackendError> {
    let Some(bytes) = object(backend, reef, "commit").await? else {
        return Ok(Verdict::Fails);
    };
    let Ok(Object::Commit(commit)) = decode(&bytes) else {
        return Ok(Verdict::Fails);
    };
    let origin = commit.git_origin;
    let [tree] = commit.trees.as_slice() else {
        return Ok(Verdict::Fails);
    };
    if origin.is_empty() || commit_id(hash, origin).ok().as_deref() != Some(git_id) {
        return Ok(Verdict::Fails);
    }
    let Ok(git_tree) = origin_tree(origin) else {
        return Ok(Verdict::Fails);
    };
    let gix_hash = match hash {
        GitHash::Sha1 => gix::hash::Kind::Sha1,
        GitHash::Sha256 => gix::hash::Kind::Sha256,
    };
    let Ok(parsed) = gix::objs::CommitRef::from_bytes(origin, gix_hash) else {
        return Ok(Verdict::Fails);
    };
    // ADR 0130's: a repository on Reef keeps none of jj's record of a git commit's change id.
    let change_id = extract_change_id_from_commit(&parsed)
        .unwrap_or_else(|| synthetic_change_id_from_git_commit_id(&CommitId::from_bytes(git_id)));
    // Each tree with the git id its commit's origin names.
    let mut trees = vec![(*tree, git_tree.clone())];
    let mut parents = Vec::new();
    // An origin with no parent matches a commit whose one parent is the root.
    if !(commit.parents.len() == 1 && commit.parents[0].as_bytes().iter().all(|b| *b == 0)) {
        for parent in &commit.parents {
            let Some(bytes) = object(backend, *parent, "commit").await? else {
                return Ok(Verdict::Fails);
            };
            let Ok(Object::Commit(parent)) = decode(&bytes) else {
                return Ok(Verdict::Fails);
            };
            if parent.git_origin.is_empty() {
                return Ok(Verdict::Fails);
            }
            let Ok(id) = commit_id(hash, parent.git_origin) else {
                return Ok(Verdict::Fails);
            };
            let Ok(id) = gix::ObjectId::try_from(id.as_slice()) else {
                return Ok(Verdict::Fails);
            };
            parents.push(id);
            let [tree] = parent.trees.as_slice() else {
                return Ok(Verdict::Fails);
            };
            let Ok(git_tree) = origin_tree(parent.git_origin) else {
                return Ok(Verdict::Fails);
            };
            trees.push((*tree, git_tree));
        }
    }
    let Ok(jj) = reef_commit_to_jj(&commit, &bytes) else {
        return Ok(Verdict::Fails);
    };
    if !commit_matches_origin(origin, gix_hash, &jj, &change_id, &parents, &git_tree) {
        return Ok(Verdict::Fails);
    }
    // What is known costs nothing, and refuses before anything is hashed.
    let map = backend.cache().git_map();
    let mut unknown = Vec::new();
    for (tree, named) in trees {
        let mut known = map.to_git(MapKind::Tree, &tree).map_err(other)?;
        known.retain(|id| id.len() == hash.id_len());
        if known.is_empty() {
            if map.is_unencodable(&tree, hash.id_len()).map_err(other)? {
                return Ok(Verdict::Fails);
            }
            unknown.push((tree, named));
        } else if !known.contains(&named) {
            return Ok(Verdict::Fails);
        }
    }
    if unknown.is_empty() {
        return Ok(Verdict::Passes);
    }
    if !call.slot {
        return Ok(Verdict::Fails);
    }
    for (tree, named) in unknown {
        match computed_tree_id(backend, tree, hash, &mut call.left).await? {
            Computed::Id(id) => {
                call.slot = false;
                if id != named {
                    return Ok(Verdict::Fails);
                }
            }
            Computed::Unencodable | Computed::Unread => return Ok(Verdict::Fails),
            Computed::OverLimit => return Ok(Verdict::OverLimit),
        }
    }
    Ok(Verdict::Passes)
}

/// The object `id`, or `None` when it is not here: a claim may name what never was.
pub(super) async fn object(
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

pub(super) fn other(error: impl std::error::Error + Send + Sync + 'static) -> BackendError {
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
        copy.description = "n\n".to_owned();
        assert!(!pairs(&plain, &copy), "another message");
        assert!(
            !commit_matches_origin(
                &plain,
                gix::hash::Kind::Sha1,
                &commit(),
                &ChangeId::new(vec![7; 16]),
                &[id(TREE)],
                id(TREE).as_bytes(),
            ),
            "another parent"
        );
        let conflicted = origin(&format!("jj:trees {TREE} {TREE} {TREE}\n"));
        assert!(
            !pairs(&conflicted, &commit()),
            "a conflicted commit's origin"
        );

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
