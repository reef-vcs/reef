//! What a ref of git's holds, told apart from a ref git cannot read. jj takes a ref whose
//! object is missing or damaged as gone, and an import of it would delete the branch.

use gix::objs::Kind;
use gix::objs::{CommitRef, TagRef};
use gix::refs::Target;

/// Whether `git` keeps its refs as reftable, which gix does not read.
pub(super) fn reftable(git: &gix::Repository) -> bool {
    git.config_snapshot()
        .string("extensions.refStorage")
        .is_some_and(|refs| refs.eq_ignore_ascii_case(b"reftable"))
}

/// What a ref, or `HEAD`, holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tip {
    Commit(gix::ObjectId),
    /// A tree or a blob.
    Other,
    /// A symbolic ref to a ref that is not there.
    Absent,
    /// An object git cannot read: not there, or there and damaged.
    Unreadable {
        id: gix::ObjectId,
        missing: bool,
    },
}

/// What the ref at `target` holds in `git`, symbolic refs and tags followed.
pub(super) fn tip(git: &gix::Repository, target: &Target) -> Tip {
    let mut target = target.clone();
    for _ in 0..8 {
        match target {
            Target::Object(id) => return object_tip(git, id),
            Target::Symbolic(name) => match git.try_find_reference(name.as_ref()) {
                Ok(Some(next)) => target = next.inner.target,
                _ => break,
            },
        }
    }
    Tip::Absent
}

fn object_tip(git: &gix::Repository, mut id: gix::ObjectId) -> Tip {
    let hash = git.object_hash();
    for _ in 0..16 {
        let unreadable = |missing| Tip::Unreadable { id, missing };
        let object = match git.try_find_object(id) {
            Ok(Some(object)) => object,
            Ok(None) => return unreadable(true),
            Err(_) => return unreadable(false),
        };
        match object.kind {
            Kind::Commit if CommitRef::from_bytes(&object.data, hash).is_ok() => {
                return Tip::Commit(id);
            }
            Kind::Commit => return unreadable(false),
            Kind::Tag => match TagRef::from_bytes(&object.data, hash) {
                Ok(tag) => id = tag.target(),
                Err(_) => return unreadable(false),
            },
            Kind::Tree | Kind::Blob => break,
        }
    }
    Tip::Other
}
