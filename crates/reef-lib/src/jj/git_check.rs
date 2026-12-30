//! ADR 0128 decision 15's commit check: whether a commit and the git commit body it names as
//! its origin are a pair.

use gix::bstr::{BStr, ByteSlice as _};
use jj_lib::backend::{ChangeId, Commit, Signature};
use reef_objects::git::{GitHash, origin_signature};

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
