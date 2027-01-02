//! Reading an export back before it is given its name: the files and the pack's index held
//! against the bytes that were written, the repository opened afresh, every object hashed,
//! and everything every ref reaches found in the pack.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::objs::Kind;
use gix::zlib::{Decompress, stream::inflate};

use super::{ExportDirError, ExportProgress, ExportStep, Result, io_at, open_git};
use crate::jj::git_export::pack::{Packed, checksum, index_bytes};

pub(super) fn read_back(
    dir: &Path,
    files: &[(&str, String)],
    pack: gix::ObjectId,
    written: &[Packed],
    roots: &[gix::ObjectId],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<()> {
    let bad = |what: String| ExportDirError::ReadBack(what);
    // The walk's roots are the ids asked for, so what the files say of them is held here.
    for (name, contents) in files {
        let path = dir.join(name);
        if std::fs::read(&path).map_err(io_at(&path))? != contents.as_bytes() {
            return Err(bad(format!("{name} is not as written")));
        }
    }
    let path = dir.join(format!("objects/pack/pack-{pack}.pack"));
    check_pack(&path, pack, written.len())?;
    // Every byte of the index follows from the objects written, their CRCs among them.
    let index = path.with_extension("idx");
    let expected = index_bytes(pack.kind(), written, pack).map_err(io_at(&index))?;
    if std::fs::read(&index).map_err(io_at(&index))? != expected {
        return Err(bad("the pack's index is not as written".to_owned()));
    }

    let mut repo = open_git(dir).map_err(|error| bad(error.to_string()))?;
    repo.object_cache_size_if_unset(64 << 20);
    // In the order the pack lies in, so that a chain of deltas is resolved once.
    let mut order: Vec<&Packed> = written.iter().collect();
    order.sort_unstable_by_key(|object| object.offset);
    let total = order.len() as u64;
    for (done, object) in (0..).zip(order) {
        if done % 1000 == 0 {
            progress(ExportProgress {
                step: ExportStep::ReadingBack,
                done,
                total,
            });
        }
        stop(cancel)?;
        let id = object.id;
        let hashed = if let Some((kind, size)) = object.streamed {
            hash_streamed(&path, object.offset, kind, size, id.kind())?
        } else {
            let found = repo
                .find_object(id)
                .map_err(|error| bad(format!("object {id}: {error}")))?;
            gix::objs::compute_hash(id.kind(), found.kind, &found.data)
                .map_err(|error| bad(format!("object {id}: {error}")))?
        };
        if hashed != id {
            return Err(bad(format!("object {id} does not read back as itself")));
        }
    }
    let packed = written.iter().map(|object| object.id).collect();
    walk(&repo, &packed, roots, cancel)
}

fn stop(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ExportDirError::Cancelled);
    }
    Ok(())
}

/// The header's count and the checksum the file ends with, against the file and what was
/// written: git refuses a pack where either is wrong.
fn check_pack(path: &Path, named: gix::ObjectId, count: usize) -> Result<()> {
    let mut file = File::open(path).map_err(io_at(path))?;
    let mut header = [0; 12];
    file.read_exact(&mut header).map_err(io_at(path))?;
    let mut expected = *b"PACK\0\0\0\x02\0\0\0\0";
    expected[8..].copy_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_be_bytes());
    let length = file.metadata().map_err(io_at(path))?.len();
    let body = length.saturating_sub(named.as_bytes().len() as u64);
    file.seek(SeekFrom::Start(0)).map_err(io_at(path))?;
    let hashed = checksum(&mut file, body, named.kind()).map_err(io_at(path))?;
    let mut trailer = Vec::new();
    file.read_to_end(&mut trailer).map_err(io_at(path))?;
    if header != expected || hashed != named || trailer != named.as_bytes() {
        return Err(ExportDirError::ReadBack(
            "the pack is not as written".to_owned(),
        ));
    }
    Ok(())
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
    let mut byte = [0x80];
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

/// Finds everything `roots` reach in `packed`, and reads every commit, tree and tag of it.
/// The repository is asked for none it does not hold, such as the empty tree, which git
/// answers for whether or not it is there and `git fsck` wants.
fn walk(
    repo: &gix::Repository,
    packed: &HashSet<gix::ObjectId>,
    roots: &[gix::ObjectId],
    cancel: &AtomicBool,
) -> Result<()> {
    let missing = |id: gix::ObjectId| ExportDirError::ReadBack(format!("object {id} is not there"));
    let mut pending: Vec<gix::ObjectId> = roots.to_vec();
    let mut seen: HashSet<gix::ObjectId> = HashSet::new();
    while let Some(id) = pending.pop() {
        stop(cancel)?;
        if !seen.insert(id) {
            continue;
        }
        if !packed.contains(&id) {
            return Err(missing(id));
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
                    } else if !entry.mode.is_commit() && !packed.contains(&below) {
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

    /// [`super::read_back`] of a run nobody stops.
    fn read_back(
        dir: &Path,
        files: &[(&str, String)],
        pack: gix::ObjectId,
        written: &[Packed],
        roots: &[gix::ObjectId],
    ) -> Result<()> {
        super::read_back(
            dir,
            files,
            pack,
            written,
            roots,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }

    /// A repository of a small blob and one streamed, with its pack's checksum and objects.
    fn packed(out: &Path) -> (gix::ObjectId, Vec<Packed>) {
        gix::init_bare(out).unwrap();
        let temporary = out.join("objects/pack/tmp");
        let mut sink = PackSink::create(&temporary, gix::hash::Kind::Sha1).unwrap();
        for content in [b"small".to_vec(), vec![1; (16 << 20) + 1]] {
            let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, &content).unwrap();
            let size = content.len() as u64;
            sink.put(Kind::Blob, id, size, &mut &*content, None)
                .unwrap();
        }
        let index = out.join("objects/pack/tmp.idx");
        let (pack, objects) = sink.finish(&index).unwrap();
        let path = out.join(format!("objects/pack/pack-{pack}.pack"));
        std::fs::rename(&temporary, &path).unwrap();
        std::fs::rename(&index, path.with_extension("idx")).unwrap();
        (pack, objects)
    }

    #[test]
    fn a_pack_git_refuses_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        let (pack, objects) = packed(&out);
        let roots: Vec<gix::ObjectId> = objects.iter().map(|object| object.id).collect();
        read_back(&out, &[], pack, &objects, &roots).unwrap();

        let path = out.join(format!("objects/pack/pack-{pack}.pack"));
        let index = path.with_extension("idx");
        // The count in the header, the pack's checksum, a byte of an object and a CRC.
        let first_crc = 8 + 256 * 4 + 20 * objects.len();
        for (what, file, at) in [
            ("count", &path, Some(11)),
            ("checksum", &path, None),
            ("object", &path, Some(20)),
            ("crc", &index, Some(first_crc)),
        ] {
            let whole = std::fs::read(file).unwrap();
            let mut damaged = whole.clone();
            let at = at.unwrap_or(damaged.len() - 1);
            damaged[at] ^= 1;
            std::fs::write(file, damaged).unwrap();
            let result = read_back(&out, &[], pack, &objects, &roots);
            assert!(
                matches!(result, Err(ExportDirError::ReadBack(_))),
                "{what}: {result:?}"
            );
            std::fs::write(file, whole).unwrap();
        }

        // A writer that put a wrong count in the header and then summed it.
        let mut wrong = std::fs::read(&path).unwrap();
        wrong[11] ^= 1;
        wrong.truncate(wrong.len() - 20);
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(&wrong);
        let named = hasher.try_finalize().unwrap();
        wrong.extend_from_slice(named.as_bytes());
        let path = out.join(format!("objects/pack/pack-{named}.pack"));
        std::fs::write(&path, wrong).unwrap();
        let bytes = index_bytes(gix::hash::Kind::Sha1, &objects, named).unwrap();
        std::fs::write(path.with_extension("idx"), bytes).unwrap();
        let result = read_back(&out, &[], named, &objects, &roots);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "a count summed wrong: {result:?}"
        );
    }

    /// The object read at a place is not the one the index says is there.
    #[test]
    fn an_object_that_is_not_what_was_written_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        let (pack, mut objects) = packed(&out);
        let at = objects.iter().position(|o| o.streamed.is_some()).unwrap();
        objects[at].offset = objects[1 - at].offset;
        let path = out.join(format!("objects/pack/pack-{pack}.pack"));
        std::fs::write(
            path.with_extension("idx"),
            index_bytes(gix::hash::Kind::Sha1, &objects, pack).unwrap(),
        )
        .unwrap();
        let result = read_back(&out, &[], pack, &objects, &[]);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "{result:?}"
        );
    }

    /// What a ref reaches and the pack lacks, the empty tree among it.
    #[test]
    fn an_object_a_ref_reaches_that_is_not_packed_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        let (pack, objects) = packed(&out);
        let empty = gix::ObjectId::empty_tree(gix::hash::Kind::Sha1);
        let result = read_back(&out, &[], pack, &objects, &[empty]);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_file_below_a_packed_tree_that_is_not_packed_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        gix::init_bare(&out).unwrap();
        let mut tree = b"100644 gone\0".to_vec();
        tree.extend_from_slice(&[7; 20]);
        let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Tree, &tree).unwrap();
        let temporary = out.join("objects/pack/tmp");
        let mut sink = PackSink::create(&temporary, gix::hash::Kind::Sha1).unwrap();
        sink.put(Kind::Tree, id, tree.len() as u64, &mut &*tree, None)
            .unwrap();
        let index = out.join("objects/pack/tmp.idx");
        let (pack, objects) = sink.finish(&index).unwrap();
        let path = out.join(format!("objects/pack/pack-{pack}.pack"));
        std::fs::rename(&temporary, &path).unwrap();
        std::fs::rename(&index, path.with_extension("idx")).unwrap();
        let result = read_back(&out, &[], pack, &objects, &[id]);
        assert!(
            matches!(result, Err(ExportDirError::ReadBack(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_file_that_is_not_as_written_fails_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.git");
        let (pack, objects) = packed(&out);
        let files = [
            ("HEAD", "ref: refs/heads/main\n".to_owned()),
            ("config", "[core]\n\tbare = true\n".to_owned()),
            ("packed-refs", "# pack-refs with: sorted \n".to_owned()),
        ];
        for (name, contents) in &files {
            std::fs::write(out.join(name), contents).unwrap();
        }
        read_back(&out, &files, pack, &objects, &[]).unwrap();
        for (name, contents) in &files {
            for changed in ["", "ref: refs/heads/other\n"] {
                std::fs::write(out.join(name), changed).unwrap();
                let result = read_back(&out, &files, pack, &objects, &[]);
                assert!(
                    matches!(&result, Err(ExportDirError::ReadBack(what)) if what.starts_with(name)),
                    "{name} as {changed:?}: {result:?}"
                );
            }
            std::fs::write(out.join(name), contents).unwrap();
        }
    }
}
