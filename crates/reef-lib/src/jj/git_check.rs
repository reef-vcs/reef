//! ADR 0128 decision 15's commit check: whether a commit and the git commit body it names as
//! its origin are a pair.

use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{Commit, Signature};

/// What jj writes to git for an empty name or email.
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

/// Whether the git commit body `origin` says what `commit` says: the same author, committer
/// and message, `parents` as its parents (none for a child of the root commit) and `tree` as
/// its tree. `parents` and `tree` are git's ids for `commit`'s own parents and tree. A
/// conflicted commit is no pair, and the caller does not ask about one.
///
/// The change id is not read from `origin`: jj's id for a git commit is the recorded one,
/// which wins over its `change-id` header, and otherwise ADR 0130's. The converter keeps the
/// id jj reads, and the read-back compares it.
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
