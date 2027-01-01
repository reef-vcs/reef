//! Reading an export back before it reports success: opened afresh, every object written
//! hashed, and everything every ref reaches found.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use gix::objs::Kind;
use gix::zlib::{Decompress, stream::inflate};

use super::{ExportDirError, Result, io_at, open_git};
use crate::jj::git_export::pack::Packed;

pub(super) fn read_back(
    dir: &Path,
    pack: Option<&Path>,
    written: &[Packed],
    roots: &[gix::ObjectId],
) -> Result<()> {
    let bad = |what: String| ExportDirError::ReadBack(what);
    let mut repo = open_git(dir).map_err(|error| bad(error.to_string()))?;
    repo.object_cache_size_if_unset(64 << 20);
    for object in written {
        let id = object.id;
        let hashed = if let (Some((kind, size)), Some(pack)) = (object.streamed, pack) {
            hash_streamed(pack, object.offset, kind, size, id.kind())?
        } else {
            let found = repo
                .find_object(id)
                .map_err(|error| bad(format!("object {id}: {error}")))?;
            gix::objs::compute_hash(id.kind(), found.kind, &found.data)
                .map_err(|error| bad(format!("object {id}: {error}")))?
        };
        if hashed != id || !repo.has_object(id) {
            return Err(bad(format!("object {id} does not read back as itself")));
        }
    }
    walk(&repo, roots)
}

/// The id of the whole object at `offset` of the pack, read in pieces.
fn hash_streamed(
    pack: &Path,
    offset: u64,
    kind: Kind,
    size: u64,
    hash: gix::hash::Kind,
) -> Result<gix::ObjectId> {
    let mut file = File::open(pack).map_err(io_at(pack))?;
    file.seek(SeekFrom::Start(offset)).map_err(io_at(pack))?;
    let mut reader = BufReader::new(file);
    let mut byte = [0];
    reader.read_exact(&mut byte).map_err(io_at(pack))?;
    while byte[0] & 0x80 != 0 {
        reader.read_exact(&mut byte).map_err(io_at(pack))?;
    }
    let mut hasher = gix::hash::hasher(hash);
    hasher.update(format!("{kind} {size}\0").as_bytes());
    let mut state = Decompress::new();
    let mut buffer = vec![0; 1 << 16];
    let mut read = 0;
    while read < size {
        let n = inflate::read(&mut reader, &mut state, &mut buffer).map_err(io_at(pack))?;
        if n == 0 {
            break;
        }
        read += n as u64;
        hasher.update(&buffer[..n]);
    }
    hasher
        .try_finalize()
        .map_err(|error| ExportDirError::ReadBack(error.to_string()))
}

/// Finds everything `roots` reach, and reads every commit, tree and tag of it.
fn walk(repo: &gix::Repository, roots: &[gix::ObjectId]) -> Result<()> {
    let missing = |id: gix::ObjectId| ExportDirError::ReadBack(format!("object {id} is not there"));
    let mut pending: Vec<gix::ObjectId> = roots.to_vec();
    let mut seen: HashSet<gix::ObjectId> = HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let kind = repo.find_header(id).map_err(|_| missing(id))?.kind();
        if kind == Kind::Blob {
            continue;
        }
        let object = repo.find_object(id).map_err(|_| missing(id))?;
        let unreadable = || ExportDirError::ReadBack(format!("object {id} does not parse"));
        match kind {
            Kind::Commit => {
                let commit = gix::objs::CommitRef::from_bytes(&object.data, id.kind())
                    .map_err(|_| unreadable())?;
                pending.push(commit.tree());
                pending.extend(commit.parents());
            }
            Kind::Tag => {
                let tag = gix::objs::TagRef::from_bytes(&object.data, id.kind())
                    .map_err(|_| unreadable())?;
                pending.push(tag.target());
            }
            _ => {
                for entry in gix::objs::TreeRefIter::from_bytes(&object.data, id.kind()) {
                    let entry = entry.map_err(|_| unreadable())?;
                    let below = entry.oid.to_owned();
                    if entry.mode.is_tree() {
                        pending.push(below);
                    } else if !entry.mode.is_commit()
                        && seen.insert(below)
                        && !repo.has_object(below)
                    {
                        return Err(missing(below));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jj::git_export::{GitObjectSink as _, pack::PackSink};

    fn id(content: &[u8]) -> gix::ObjectId {
        gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, content).unwrap()
    }

    /// An object that hashes to another id than it was written as, read whole and read in
    /// pieces.
    #[test]
    fn an_object_that_is_not_what_was_written_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        gix::init_bare(&out).unwrap();
        let temporary = out.join("objects/pack/tmp");
        let mut sink = PackSink::create(&temporary, gix::hash::Kind::Sha1).unwrap();
        let small = b"small".to_vec();
        let large = vec![1; (16 << 20) + 1];
        for content in [&small, &large] {
            let size = content.len() as u64;
            sink.put(Kind::Blob, id(content), size, &mut &**content, None)
                .unwrap();
        }
        let index = out.join("objects/pack/tmp.idx");
        let (checksum, mut objects) = sink.finish(&index).unwrap().unwrap();
        let pack = out.join(format!("objects/pack/pack-{checksum}.pack"));
        std::fs::rename(&temporary, &pack).unwrap();
        std::fs::rename(&index, pack.with_extension("idx")).unwrap();
        read_back(&out, Some(&pack), &objects, &[id(&small), id(&large)]).unwrap();

        // The streamed one is read from the pack: at the other's place it is not itself.
        let at = objects.iter().position(|o| o.streamed.is_some()).unwrap();
        let offset = objects[at].offset;
        objects[at].offset = objects[1 - at].offset;
        let result = read_back(&out, Some(&pack), &objects, &[]);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "{result:?}"
        );
        objects[at].offset = offset;

        // A loose file whose name is not its content's.
        let other = id(b"other").to_string();
        let real = id(b"real").to_string();
        let repo = open_git(&out).unwrap();
        gix::objs::Write::write_buf(&repo, Kind::Blob, b"other").unwrap();
        let file = |id: &str| out.join(format!("objects/{}/{}", &id[..2], &id[2..]));
        std::fs::create_dir_all(file(&real).parent().unwrap()).unwrap();
        std::fs::rename(file(&other), file(&real)).unwrap();
        objects[1 - at].id = id(b"real");
        let result = read_back(&out, Some(&pack), &objects, &[]);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "{result:?}"
        );
    }
}
