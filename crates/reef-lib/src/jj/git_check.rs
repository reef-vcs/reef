//! Git ids on a Reef-backend repository (ADR 0128 decisions 15 and 16): whether a commit and
//! the git commit body it names as its origin are a pair, which the migrator asks, and what
//! `git_map` pairs a git id with.
//!
//! Only `git_map` pairs a git id with a Reef object. No claim in `git_claims` is followed.

use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{BackendError, ChangeId, Commit, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_objects::git::{GitHash, hex, origin_signature};
use reef_objects::{ObjectId, Person};
use reef_pack::{GitMap, MapKind};

use super::git_tree::computed_tree_id;
use super::reef_backend::{ReefBackend, person_from_jj};

/// What jj writes to git for an empty name or email.
pub(super) const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

/// The part of a git commit that does not say what Reef's commit says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginField {
    /// It does not parse.
    Headers,
    /// Its tree.
    Tree,
    /// Its parents.
    Parents,
    /// Its author.
    Author,
    /// Its committer.
    Committer,
    /// Its message.
    Message,
    /// Its signature.
    Signature,
    /// Its conflict: a `jj:trees` header, for a commit that is not conflicted.
    Conflict,
}

impl std::fmt::Display for OriginField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OriginField::Headers => "headers",
            OriginField::Tree => "tree",
            OriginField::Parents => "parents",
            OriginField::Author => "author",
            OriginField::Committer => "committer",
            OriginField::Message => "message",
            OriginField::Signature => "signature",
            OriginField::Conflict => "conflict",
        })
    }
}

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
    origin_difference(
        &parsed,
        &person_from_jj(&commit.author),
        &person_from_jj(&commit.committer),
        &commit.description,
        parents,
        tree,
    )
    .is_none()
        && commit.change_id == *change_id
        && signature.map(|own| (own.sig.as_slice(), own.data.as_slice()))
            == signed
                .as_ref()
                .map(|(sig, data)| (sig.as_slice(), data.as_slice()))
}

/// The first of tree, parents, author, committer and message in which the git commit
/// `origin` says otherwise than the fields given: the part of [`commit_matches_origin`] that
/// the export shares with it (ADR 0131).
pub(super) fn origin_difference(
    origin: &gix::objs::CommitRef<'_>,
    author: &Person<'_>,
    committer: &Person<'_>,
    description: &str,
    parents: &[gix::ObjectId],
    tree: &[u8],
) -> Option<OriginField> {
    if origin.tree().as_bytes() != tree {
        Some(OriginField::Tree)
    } else if !origin.parents().eq(parents.iter().copied()) {
        Some(OriginField::Parents)
    } else if !origin.author().is_ok_and(|by| matches(by, author)) {
        Some(OriginField::Author)
    } else if !origin.committer().is_ok_and(|by| matches(by, committer)) {
        Some(OriginField::Committer)
    // jj's own reading of both, lossy where git's bytes are not UTF-8.
    } else if String::from_utf8_lossy(origin.message) != description {
        Some(OriginField::Message)
    } else {
        None
    }
}

fn matches(git: gix::actor::SignatureRef<'_>, own: &Person<'_>) -> bool {
    let text = |bytes: &BStr| {
        if bytes == EMPTY_STRING_PLACEHOLDER {
            String::new()
        } else {
            bytes.to_str_lossy().into_owned()
        }
    };
    let time = git.time().unwrap_or_default();
    text(git.name) == own.name
        && text(git.email) == own.email
        && time.seconds.checked_mul(1000) == Some(own.millis)
        && own.tz_minutes == time.offset.div_euclid(60)
}

pub(super) fn gix_hash(hash: GitHash) -> gix::hash::Kind {
    match hash {
        GitHash::Sha1 => gix::hash::Kind::Sha1,
        GitHash::Sha256 => gix::hash::Kind::Sha256,
    }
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
        // Not read back from `git_map`, which keeps the first tree paired with a git id: two
        // Reef trees can have one, as when one gives a file another size.
        ids.extend(computed_tree_id(backend, tree, hash).await?);
        backend.cache().flush().map_err(other)?;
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

/// How long this repository's git commit ids are, where it pairs any or holds claims of any:
/// where a caller may hold ids from before a migration.
pub(crate) fn git_commit_id_len(repo: &ReadonlyRepo) -> Result<Option<usize>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(None);
    };
    let len = backend.cache().git_map().id_len(MapKind::Commit);
    len.map_err(other)
}

/// The commit of this view that `git_map` pairs the git commit id `git_id` with. A claim is
/// never followed: any writer can make one.
pub(crate) async fn paired_commit(
    repo: &ReadonlyRepo,
    git_id: &[u8],
) -> Result<Option<CommitId>, BackendError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(None);
    };
    let map = backend.cache().git_map();
    let Some(reef) = map.to_reef(MapKind::Commit, git_id).map_err(other)? else {
        return Ok(None);
    };
    let id = CommitId::from_bytes(reef.as_bytes());
    let known = repo.index().has_id(&id).await.map_err(other)?;
    Ok(known.then_some(id))
}

/// A Reef tree or commit id written in hex.
pub(super) fn reef_id(text: &str) -> Option<ObjectId> {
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

    use jj_lib::backend::{CommitId, MillisSinceEpoch, SecureSig, Signature, Timestamp, TreeId};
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
