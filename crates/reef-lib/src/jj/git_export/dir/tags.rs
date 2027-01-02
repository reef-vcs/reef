//! What only the git repository a Reef repository was migrated from says of its refs: the
//! message and signature of an annotated tag, the tags of files and trees, and every ref the
//! export does not have.

use std::collections::{BTreeSet, HashSet};

use gix::bstr::ByteSlice as _;
use gix::objs::Kind;

use super::{LeftOut, Result, Why, backend, full_name};

/// The refs jj keeps commits by, which are named together.
const JJ_KEEP: &str = "refs/jj/keep/";

/// What the originals hold under a tag's name.
pub(super) enum Annotation {
    /// A ref that names a commit: the tag was a plain one.
    Plain,
    /// An annotated tag of the commit exported: its tag objects, outermost first.
    Whole(Vec<(gix::ObjectId, Vec<u8>)>),
    /// Anything else: no ref, or an annotated tag that is not of the commit exported or
    /// cannot be read. Nothing says the tag had no message.
    Unknown,
}

/// The refs of the originals that the export does not have from the repository.
#[derive(Default)]
pub(super) struct Survey {
    /// The tags of files and trees, which the export takes from here: each by name, with
    /// what its ref points to.
    pub tags: Vec<(String, gix::ObjectId)>,
    /// Everything those reach, each object once.
    pub objects: Vec<(Kind, gix::ObjectId)>,
    pub left_out: Vec<LeftOut>,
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
        return Annotation::Unknown;
    };
    let Some(mut id) = reference.target().try_id().map(ToOwned::to_owned) else {
        return Annotation::Unknown;
    };
    match originals.find_header(id).map(|header| header.kind()) {
        Ok(Kind::Commit) => return Annotation::Plain,
        Ok(Kind::Tag) => {}
        _ => return Annotation::Unknown,
    }
    let mut objects = Vec::new();
    loop {
        let Some((data, target, kind)) = tag(originals, id) else {
            return Annotation::Unknown;
        };
        objects.push((id, data));
        match kind {
            Kind::Tag => id = target,
            Kind::Commit if target == commit => return Annotation::Whole(objects),
            _ => return Annotation::Unknown,
        }
    }
}

/// Names every ref of `originals` that is not `exported` and is not `settled` already, with
/// why, and takes the tags of files and trees, which are not in the Reef repository at all.
pub(super) fn survey(
    originals: &gix::Repository,
    exported: &BTreeSet<&str>,
    settled: &BTreeSet<&str>,
) -> Result<Survey> {
    let mut survey = Survey::default();
    let mut taken = HashSet::new();
    let mut kept_by_jj = 0;
    let references = originals.references().map_err(backend)?;
    for reference in references.all().map_err(backend)? {
        let reference = match reference {
            Ok(reference) => reference,
            // It names the file; there is no ref to name.
            Err(error) => {
                survey.left_out.push(LeftOut {
                    name: error.to_string(),
                    why: Why::Unreadable,
                });
                continue;
            }
        };
        let name = reference.name().as_bstr();
        if name.starts_with(JJ_KEEP.as_bytes()) {
            kept_by_jj += 1;
            continue;
        }
        let Ok(name) = name.to_str() else {
            survey.left_out.push(LeftOut {
                name: name.to_str_lossy().into_owned(),
                why: Why::NotUtf8,
            });
            continue;
        };
        if exported.contains(name) || settled.contains(name) {
            continue;
        }
        let why = if name.starts_with("refs/heads/") {
            Why::NotAsked
        } else if !name.starts_with("refs/tags/") {
            Why::NotBranchOrTag
        } else if let Some(target) = reference.target().try_id().map(ToOwned::to_owned) {
            match reach(originals, target, &taken) {
                Reached::Commit => Why::NoTag,
                Reached::Missing => Why::Unreadable,
                Reached::Objects(objects) => {
                    taken.extend(objects.iter().map(|(_, id)| *id));
                    survey.objects.extend(objects);
                    survey.tags.push((full_name("", name)?, target));
                    continue;
                }
            }
        } else {
            Why::Symbolic
        };
        survey.left_out.push(LeftOut {
            name: name.to_owned(),
            why,
        });
    }
    if kept_by_jj > 0 {
        survey.left_out.push(LeftOut {
            name: format!("{JJ_KEEP}*"),
            why: Why::KeptByJj(kept_by_jj),
        });
    }
    Ok(survey)
}

enum Reached {
    Commit,
    Objects(Vec<(Kind, gix::ObjectId)>),
    Missing,
}

/// What `target` leads to, and everything under it that is not in `taken` when that is no
/// commit. A tree can name one subtree any number of times over, so each object is looked at
/// once.
fn reach(
    originals: &gix::Repository,
    target: gix::ObjectId,
    taken: &HashSet<gix::ObjectId>,
) -> Reached {
    let Ok(header) = originals.find_header(target) else {
        return Reached::Missing;
    };
    let mut pending = vec![(header.kind(), target)];
    let mut objects = Vec::new();
    let mut seen = HashSet::new();
    while let Some((kind, id)) = pending.pop() {
        if kind == Kind::Commit {
            return Reached::Commit;
        }
        if taken.contains(&id) || !seen.insert(id) {
            continue;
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

#[cfg(test)]
mod tests {
    use gix::objs::Write as _;

    use super::*;

    /// Four levels of ten names for the one thing each holds: 11,111 paths and 5 objects.
    #[test]
    fn what_a_tag_reaches_is_walked_once_for_each_object() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let mut below = repo.write_buf(Kind::Blob, b"leaf").unwrap();
        let mut mode = "100644";
        for _ in 0..4 {
            let mut tree = Vec::new();
            for n in 0..10 {
                tree.extend_from_slice(format!("{mode} n{n}\0").as_bytes());
                tree.extend_from_slice(below.as_bytes());
            }
            below = repo.write_buf(Kind::Tree, &tree).unwrap();
            mode = "40000";
        }
        let Reached::Objects(objects) = reach(&repo, below, &HashSet::new()) else {
            panic!("not read");
        };
        assert_eq!(objects.len(), 5);
        // A second tag of the same has nothing of its own to add.
        let taken = objects.iter().map(|(_, id)| *id).collect();
        let Reached::Objects(again) = reach(&repo, below, &taken) else {
            panic!("not read");
        };
        assert_eq!(again, []);
    }
}
