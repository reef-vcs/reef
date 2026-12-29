//! ADR 0128 decision 15's commit check: whether a commit and the git commit body it names as
//! its origin are a pair.

use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{Commit, Signature};
use jj_lib::git_backend::extract_change_id_from_commit;

/// What jj writes to git for an empty name or email.
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

/// Whether the git commit body `origin` says what `commit` says: the same author, committer,
/// message and change id, `parents` as its parents (none for a child of the root commit)
/// and `tree` as its tree. `parents` and `tree` are git's ids for `commit`'s own parents and
/// tree. A conflicted commit is no pair, and the caller does not ask about one.
pub(crate) fn commit_matches_origin(
    origin: &[u8],
    hash: gix::hash::Kind,
    commit: &Commit,
    parents: &[gix::ObjectId],
    tree: &[u8],
) -> bool {
    let Ok(origin) = gix::objs::CommitRef::from_bytes(origin, hash) else {
        return false;
    };
    origin.tree().as_bytes() == tree
        && origin.parents().eq(parents.iter().copied())
        && origin.author().is_ok_and(|by| matches(by, &commit.author))
        && origin
            .committer()
            .is_ok_and(|by| matches(by, &commit.committer))
        // jj's own reading of both, lossy where git's bytes are not UTF-8.
        && String::from_utf8_lossy(origin.message) == commit.description
        && extract_change_id_from_commit(&origin).is_none_or(|id| id == commit.change_id)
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
        && jj.timestamp.timestamp.0.div_euclid(1000) == time.seconds
        && jj.timestamp.tz_offset == time.offset.div_euclid(60)
}
