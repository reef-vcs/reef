//! Where a fetch's objects stay until they are checked, as git quarantines
//! what is pushed to it: a repository of objects of its own, one for each
//! fetch, that reads `objects` as an alternate.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use gix::ObjectId;
use gix::object::Kind;
use gix::objs::Write as _;
use gix::odb::pack::bundle::write::Outcome as Pack;

use super::chain;

/// What the name of each fetch's directory begins with. They are beside
/// `objects`, no deeper: gitoxide reads a relative path in any alternates
/// file against the directory it was opened on, so only there does a
/// repository that borrows objects still find them.
const QUARANTINE: &str = "reef-incoming";

/// A place for a fetch's objects until they are known to be whole, so that
/// one that is refused or ended leaves nothing in the repository: no later
/// fetch finds a commit whose files never came.
///
/// Who asked for the fetch [holds](Quarantine::hold) it until the refs name
/// what arrived, and the process that fetches only [opens](Quarantine::open)
/// it. So what that process leaves, however it ends, is removed here.
pub(crate) struct Quarantine {
    /// The repository's objects directory.
    objects: PathBuf,
    dir: PathBuf,
    /// Held so that no other fetch removes `dir`; `None` in the process
    /// that fetches, which removes nothing.
    lock: Option<File>,
}

impl Quarantine {
    /// A new directory beside `objects`, removed with what it holds off the
    /// repack of when this is dropped.
    pub(crate) fn hold(objects: &Path) -> io::Result<Quarantine> {
        let objects = objects.canonicalize()?;
        std::fs::create_dir_all(objects.join("pack"))?;
        let beside = beside(&objects)?;
        let (dir, lock) = {
            // No other fetch looks for abandoned directories while this one
            // is made and not yet locked.
            let _gate = gate(&objects)?;
            sweep_held(&objects);
            let dir = new_dir(beside)?;
            let lock = File::open(&dir)?;
            lock.lock()?;
            (dir, lock)
        };
        let quarantine = Quarantine {
            objects,
            dir,
            lock: Some(lock),
        };
        std::fs::create_dir(quarantine.dir.join("pack"))?;
        std::fs::create_dir(quarantine.dir.join("info"))?;
        let mut alternates = quarantine.objects.as_os_str().as_encoded_bytes().to_vec();
        alternates.push(b'\n');
        std::fs::write(quarantine.dir.join("info/alternates"), alternates)?;
        Ok(quarantine)
    }

    /// The directory `dir` another process holds for `repo`.
    pub(super) fn open(dir: &Path, repo: &gix::Repository) -> io::Result<Quarantine> {
        Ok(Quarantine {
            objects: repo.objects.store_ref().path().canonicalize()?,
            dir: dir.to_owned(),
            lock: None,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    /// `repo`, writing new objects here and reading its own too, with the
    /// packs there now [listed](list_packs).
    pub(super) fn repository(&self, repo: &gix::Repository) -> io::Result<gix::Repository> {
        let mut objects = gix::odb::at_opts(
            self.dir.clone(),
            repo.object_hash(),
            [],
            gix::odb::store::init::Options {
                slots: super::SLOTS,
                ..gix::odb::store::init::Options::default()
            },
        )?;
        objects
            .set_pack_cache(|| Box::<gix::odb::pack::cache::lru::StaticLinkedList<64>>::default());
        let mut incoming = repo.clone();
        incoming.objects = objects.into();
        list_packs(&incoming);
        Ok(incoming)
    }

    /// Where this fetch's pack is written.
    pub(super) fn packs_taken(&self) -> PathBuf {
        self.dir.join("pack")
    }

    /// Writes each object of a checked pack that `repo` cannot read as a
    /// loose one, as `git unpack-objects` does, each after those it names:
    /// blobs, trees, then commits parents first and tags after what they tag.
    /// So a fetch that is ended leaves no commit without its files and its
    /// history. With `sync`, as `core.fsync` asks of loose objects.
    pub(super) fn unpack(
        &self,
        repo: &gix::Repository,
        pack: &Pack,
        sync: bool,
    ) -> Result<(), String> {
        let Some(bundle) = pack.to_bundle() else {
            return Ok(());
        };
        let bundle = bundle.map_err(chain)?;
        let incoming = self.repository(repo).map_err(chain)?;
        let mut blobs = Vec::new();
        let mut trees = Vec::new();
        // Each commit and tag, and what it names.
        let mut naming = BTreeMap::new();
        for entry in bundle.index.iter() {
            let header = incoming.find_header(entry.oid).map_err(chain)?;
            match header.kind() {
                Kind::Blob => blobs.push(entry.oid),
                Kind::Tree => trees.push(entry.oid),
                Kind::Commit => {
                    let commit = incoming.find_commit(entry.oid).map_err(chain)?;
                    let parents = commit.parent_ids().map(gix::Id::detach).collect();
                    naming.insert(entry.oid, parents);
                }
                Kind::Tag => {
                    let tag = incoming.find_tag(entry.oid).map_err(chain)?;
                    let target = tag.target_id().map_err(chain)?.detach();
                    naming.insert(entry.oid, vec![target]);
                }
            }
        }
        let mode = self.mode().map_err(chain)?;
        let loose = gix::odb::loose::Store::at(&self.dir, repo.object_hash());
        let named_first = named_first(&naming);
        // gitoxide answers for the empty tree whether or not it is here, and
        // `git fsck` wants its file.
        let empty_tree = ObjectId::empty_tree(repo.object_hash());
        for id in blobs.into_iter().chain(trees).chain(named_first) {
            // A file cut short is there and cannot be read: written again.
            if id != empty_tree && matches!(repo.try_find_header(id), Ok(Some(_))) {
                continue;
            }
            let object = incoming.find_object(id).map_err(chain)?;
            loose.write_buf(object.kind, &object.data).map_err(chain)?;
            let name = id.to_hex().to_string();
            let (fan, rest) = name.split_at(2);
            let from = self.dir.join(fan).join(rest);
            std::fs::set_permissions(&from, mode.clone()).map_err(chain)?;
            if sync {
                File::open(&from)
                    .and_then(|file| file.sync_all())
                    .map_err(chain)?;
            }
            let to = self.objects.join(fan);
            std::fs::create_dir_all(&to).map_err(chain)?;
            self.move_into(&from, &to.join(rest)).map_err(chain)?;
            if sync {
                sync_directory(&to).map_err(chain)?;
            }
            super::step("unpacked");
        }
        Ok(())
    }

    /// Moves a checked pack into the repository, the `.keep` that holds off a
    /// repack first, which stays until whoever holds this has moved the refs.
    /// The pack and its index are on the disk before they have their names,
    /// as git writes them by default, so that a ref never outlives the pack
    /// it names.
    pub(super) fn admit(&self, pack: Pack) -> io::Result<()> {
        let (Some(data), Some(index)) = (pack.data_path, pack.index_path) else {
            return Ok(());
        };
        let mode = self.mode()?;
        let packs = self.objects.join("pack");
        let named = |from: &Path| {
            from.file_name()
                .map(|name| packs.join(name))
                .ok_or_else(|| io::Error::other("the pack has no name"))
        };
        for from in [&data, &index] {
            std::fs::set_permissions(from, mode.clone())?;
            File::open(from)?.sync_all()?;
        }
        // It says which fetch made it, so that what one that was ended left
        // is told from another's.
        let keep = named(&data)?.with_extension("keep");
        match File::options()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&keep)
        {
            Ok(mut file) => file.write_all(self.mark().as_bytes())?,
            // Another's, which is theirs to remove.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        super::step("kept");
        // Written over one already here: a pack is named by what it holds,
        // so that one is the same, or was cut short.
        for from in [data, index] {
            self.move_into(&from, &named(&from)?)?;
        }
        sync_directory(&packs)
    }

    /// This fetch's name, which its `.keep` and temporary files carry.
    fn mark(&self) -> &str {
        self.dir
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
    }

    /// Renames `from` to `to`. Where `to` is on another disk, as a linked
    /// `objects/pack` may be, it is copied there first, under a name that
    /// git's prune knows for a temporary one, and [`release`] for this fetch's.
    fn move_into(&self, from: &Path, to: &Path) -> io::Result<()> {
        match std::fs::rename(from, to) {
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                let mut name = OsStr::new(&format!("tmp_{}_", self.mark())).to_owned();
                name.push(to.file_name().unwrap_or_default());
                let staged = to.with_file_name(name);
                std::fs::copy(from, &staged)?;
                File::open(&staged)?.sync_all()?;
                std::fs::rename(staged, to)
            }
            moved => moved,
        }
    }

    /// git's mode for an object or a pack, as the umask leaves it.
    fn mode(&self) -> io::Result<Permissions> {
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o444)
            .open(self.dir.join("mode"))?;
        Ok(probe.metadata()?.permissions())
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        if self.lock.is_some() {
            release(&self.objects, &self.dir);
        }
    }
}

/// Has `repo` list the packs it can read. gitoxide tries loose files before
/// the packs it has not listed yet, so a file a power cut emptied would fail a
/// read that a pack answers; asking for an object there is none of lists them.
pub(super) fn list_packs(repo: &gix::Repository) {
    let _ = repo.has_object(ObjectId::null(repo.object_hash()));
}

/// Where the fetches' directories are, so that a move from one into `objects`
/// stays on its disk.
fn beside(objects: &Path) -> io::Result<&Path> {
    objects
        .parent()
        .ok_or_else(|| io::Error::other("the objects directory has no parent"))
}

/// The lock held briefly to make a fetch's directory or to remove abandoned
/// ones.
fn gate(objects: &Path) -> io::Result<File> {
    let gate = File::open(objects)?;
    gate.lock()?;
    Ok(gate)
}

/// A fetch's directory in `beside` that was not there.
fn new_dir(beside: &Path) -> io::Result<PathBuf> {
    let mut number = 0_u32;
    loop {
        let dir = beside.join(format!("{QUARANTINE}-{}-{number}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error),
        }
    }
}

/// Removes each directory no fetch holds, which one whose holder was ended
/// left. The caller holds the [`gate`].
fn sweep_held(objects: &Path) {
    let Ok(beside) = beside(objects) else {
        return;
    };
    for entry in std::fs::read_dir(beside).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(QUARANTINE.as_bytes()) {
            continue;
        }
        let dir = entry.path();
        let Ok(lock) = File::open(&dir) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            release(objects, &dir);
        }
    }
}

/// Removes the fetch's directory `dir`, and before it the `.keep` it made,
/// which would hold its pack for good, and any copy it had not named yet.
fn release(objects: &Path, dir: &Path) {
    let name = dir.file_name().unwrap_or_default().as_bytes();
    let staged = [b"tmp_", name, b"_"].concat();
    let packs = std::fs::read_dir(objects.join("pack"));
    for left in packs.into_iter().flatten().flatten() {
        let path = left.path();
        let keep = path
            .extension()
            .is_some_and(|extension| extension == "keep")
            && std::fs::read(&path).is_ok_and(|mark| mark == name);
        if keep || left.file_name().as_bytes().starts_with(&staged) {
            let _ = std::fs::remove_file(path);
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Makes the names in `directory` last a power cut.
fn sync_directory(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}

/// The keys of `naming`, each after those of them it names. A list, not
/// recursion: a server chooses how long a history is.
fn named_first(naming: &BTreeMap<ObjectId, Vec<ObjectId>>) -> Vec<ObjectId> {
    let mut order = Vec::with_capacity(naming.len());
    let mut placed = HashSet::new();
    for &start in naming.keys() {
        let mut left = vec![(start, false)];
        while let Some((id, named_are_placed)) = left.pop() {
            if placed.contains(&id) {
                continue;
            }
            if named_are_placed {
                placed.insert(id);
                order.push(id);
                continue;
            }
            left.push((id, true));
            let named = naming.get(&id).into_iter().flatten();
            left.extend(
                named
                    .filter(|named| naming.contains_key(*named))
                    .map(|&named| (named, false)),
            );
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::Quarantine;

    // A fetch ended between moving its pack in and moving the refs would
    // otherwise leave a `.keep` that holds that pack for good.
    #[test]
    fn a_sweep_removes_what_an_ended_fetch_left_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let packs = tmp.path().join("objects/pack");
        std::fs::create_dir_all(&packs).unwrap();
        let fetch = |number: &str| {
            let name = format!("reef-incoming-{number}");
            let dir = tmp.path().join(&name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(packs.join(format!("pack-{number}.keep")), &name).unwrap();
            let copy = packs.join(format!("tmp_{name}_pack-{number}.pack"));
            std::fs::write(copy, "").unwrap();
            dir
        };
        let ended = fetch("1-0");
        let running = fetch("2-0");
        std::fs::write(packs.join("pack-another.keep"), "fetch-pack 7").unwrap();
        let held = std::fs::File::open(&running).unwrap();
        held.lock().unwrap();
        let left = || {
            let mut names: Vec<String> = std::fs::read_dir(&packs)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        drop(Quarantine::hold(&tmp.path().join("objects")).unwrap());

        assert!(!ended.exists());
        assert!(running.exists());
        assert_eq!(
            left(),
            [
                "pack-2-0.keep",
                "pack-another.keep",
                "tmp_reef-incoming-2-0_pack-2-0.pack",
            ]
        );

        drop(held);
        drop(Quarantine::hold(&tmp.path().join("objects")).unwrap());

        assert!(!running.exists());
        assert_eq!(left(), ["pack-another.keep"]);
    }

    #[test]
    fn a_commit_comes_after_its_parents() {
        let id = |n: u8| gix::ObjectId::from([n; 20]);
        // 1 merges 2 and 3, which both rest on 4; 5 is not among them.
        let naming = [
            (id(1), vec![id(2), id(3)]),
            (id(2), vec![id(4)]),
            (id(3), vec![id(4), id(5)]),
            (id(4), vec![]),
        ]
        .into_iter()
        .collect();
        let order = super::named_first(&naming);
        let at = |n| order.iter().position(|&o| o == id(n)).unwrap();
        assert_eq!(order.len(), 4);
        assert!(at(4) < at(2) && at(4) < at(3) && at(2) < at(1) && at(3) < at(1));
    }
}
