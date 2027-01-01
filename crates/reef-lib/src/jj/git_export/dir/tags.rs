//! What only the git repository a Reef repository was migrated from says of its tags: the
//! message and signature of an annotated one, and the tags of files and trees.

use gix::objs::Kind;
use jj_lib::repo::ReadonlyRepo;

use super::{Result, backend, full_name};

/// What the originals hold under a tag's name.
pub(super) enum Annotation {
    /// A plain tag, or no tag.
    None,
    /// An annotated tag of the commit exported: its tag objects, outermost first.
    Whole(Vec<(gix::ObjectId, Vec<u8>)>),
    /// An annotated tag that is not of the commit exported, or cannot be read.
    Other,
}

/// A tag of a file or a tree.
pub(super) struct Other {
    pub name: String,
    /// What the ref points to.
    pub target: gix::ObjectId,
    /// Everything `target` reaches.
    pub objects: Vec<(Kind, gix::ObjectId)>,
}

#[derive(Default)]
pub(super) struct Others {
    pub tags: Vec<Other>,
    /// The names of those that cannot be read whole.
    pub missing: Vec<String>,
}

/// The bytes of the object `id` of type `kind`, if they hash to it.
pub(super) fn read(repo: &gix::Repository, id: gix::ObjectId, kind: Kind) -> Option<Vec<u8>> {
    let found = repo.try_find_object(id).ok()??;
    let hashes = gix::objs::compute_hash(id.kind(), kind, &found.data);
    (found.kind == kind && hashes.is_ok_and(|hashed| hashed == id)).then(|| found.data.clone())
}

/// A tag object, what it names and that object's type.
fn tag(repo: &gix::Repository, id: gix::ObjectId) -> Option<(Vec<u8>, gix::ObjectId, Kind)> {
    let data = read(repo, id, Kind::Tag)?;
    let parsed = gix::objs::TagRef::from_bytes(&data, id.kind()).ok()?;
    let (target, kind) = (parsed.target(), parsed.target_kind);
    Some((data, target, kind))
}

/// What the originals hold at the ref `name`, for a tag exported at `commit`.
pub(super) fn annotation(
    originals: &gix::Repository,
    name: &str,
    commit: gix::ObjectId,
) -> Annotation {
    let Ok(Some(reference)) = originals.try_find_reference(name) else {
        return Annotation::None;
    };
    let Some(mut id) = reference.target().try_id().map(ToOwned::to_owned) else {
        return Annotation::Other;
    };
    if originals
        .find_header(id)
        .is_ok_and(|header| header.kind() == Kind::Commit)
    {
        return Annotation::None;
    }
    let mut objects = Vec::new();
    loop {
        let Some((data, target, kind)) = tag(originals, id) else {
            return Annotation::Other;
        };
        objects.push((id, data));
        match kind {
            Kind::Tag => id = target,
            Kind::Commit if target == commit => return Annotation::Whole(objects),
            _ => return Annotation::Other,
        }
    }
}

/// The tags of `originals` that lead to a file or a tree, which are not in the Reef
/// repository at all. A name `repo` has a tag of its own by is its own.
pub(super) fn other_than_commits(
    originals: &gix::Repository,
    repo: &ReadonlyRepo,
) -> Result<Others> {
    let own: Vec<&str> = repo
        .view()
        .local_tags()
        .map(|(name, _)| name.as_str())
        .collect();
    let mut others = Others::default();
    let references = originals.references().map_err(backend)?;
    for reference in references.prefixed("refs/tags/").map_err(backend)? {
        let Ok(reference) = reference else {
            continue;
        };
        let Ok(full) = std::str::from_utf8(reference.name().as_bstr()) else {
            continue;
        };
        let short = full.strip_prefix("refs/tags/").unwrap_or(full);
        let Some(target) = reference.target().try_id().map(ToOwned::to_owned) else {
            continue;
        };
        if own.contains(&short) {
            continue;
        }
        match reach(originals, target) {
            Reached::Commit => {}
            Reached::Objects(objects) => others.tags.push(Other {
                name: full_name("refs/tags/", short)?,
                target,
                objects,
            }),
            Reached::Missing => others.missing.push(short.to_owned()),
        }
    }
    Ok(others)
}

enum Reached {
    Commit,
    Objects(Vec<(Kind, gix::ObjectId)>),
    Missing,
}

/// What `target` leads to, and everything under it when that is no commit.
fn reach(originals: &gix::Repository, target: gix::ObjectId) -> Reached {
    let Ok(header) = originals.find_header(target) else {
        return Reached::Missing;
    };
    let mut pending = vec![(header.kind(), target)];
    let mut objects = Vec::new();
    while let Some((kind, id)) = pending.pop() {
        if kind == Kind::Commit {
            return Reached::Commit;
        }
        let Some(data) = read(originals, id, kind) else {
            return Reached::Missing;
        };
        objects.push((kind, id));
        match kind {
            Kind::Tag => match tag(originals, id) {
                Some((_, target, kind)) => pending.push((kind, target)),
                None => return Reached::Missing,
            },
            Kind::Tree => {
                for entry in gix::objs::TreeRefIter::from_bytes(&data, id.kind()) {
                    let Ok(entry) = entry else {
                        return Reached::Missing;
                    };
                    if entry.mode.is_tree() {
                        pending.push((Kind::Tree, entry.oid.to_owned()));
                    } else if !entry.mode.is_commit() {
                        pending.push((Kind::Blob, entry.oid.to_owned()));
                    }
                }
            }
            Kind::Blob | Kind::Commit => {}
        }
    }
    Reached::Objects(objects)
}
