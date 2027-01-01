//! Where a fetch's objects stay until they are checked, as git quarantines
//! what is pushed to it: a repository of objects of its own, one for each
//! fetch, that reads `objects` as an alternate.

use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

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
pub(super) struct Quarantine {
    /// The repository's objects directory.
    objects: PathBuf,
    dir: PathBuf,
    /// Held while this exists, so that no other fetch removes `dir`.
    _lock: File,
}

impl Quarantine {
    pub(super) fn new(repo: &gix::Repository) -> io::Result<Quarantine> {
        let objects = repo.objects.store_ref().path().canonicalize()?;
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
            _lock: lock,
        };
        std::fs::create_dir(quarantine.dir.join("pack"))?;
        std::fs::create_dir(quarantine.dir.join("info"))?;
        let mut alternates = quarantine.objects.as_os_str().as_encoded_bytes().to_vec();
        alternates.push(b'\n');
        std::fs::write(quarantine.dir.join("info/alternates"), alternates)?;
        Ok(quarantine)
    }

    /// `repo`, writing new objects here and reading its own too.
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
        Ok(incoming)
    }

    /// Writes each object of a checked pack that `repo` lacks as a loose one,
    /// as `git unpack-objects` does: every kind after those it names, so that
    /// a commit is never there without its files.
    pub(super) fn unpack(&self, repo: &gix::Repository, pack: &Pack) -> Result<(), String> {
        let Some(bundle) = pack.to_bundle() else {
            return Ok(());
        };
        let bundle = bundle.map_err(chain)?;
        let incoming = self.repository(repo).map_err(chain)?;
        let mut objects = Vec::new();
        for entry in bundle.index.iter() {
            let header = incoming.find_header(entry.oid).map_err(chain)?;
            let order = match header.kind() {
                Kind::Blob => 0,
                Kind::Tree => 1,
                Kind::Tag => 2,
                Kind::Commit => 3,
            };
            objects.push((order, entry.oid));
        }
        objects.sort_unstable();
        let mode = self.mode().map_err(chain)?;
        let loose = gix::odb::loose::Store::at(&self.dir, repo.object_hash());
        for (_, id) in objects {
            if repo.has_object(id) {
                continue;
            }
            let object = incoming.find_object(id).map_err(chain)?;
            loose.write_buf(object.kind, &object.data).map_err(chain)?;
            let name = id.to_hex().to_string();
            let (fan, rest) = name.split_at(2);
            let from = self.dir.join(fan).join(rest);
            std::fs::set_permissions(&from, mode.clone()).map_err(chain)?;
            let to = self.objects.join(fan);
            std::fs::create_dir_all(&to).map_err(chain)?;
            std::fs::rename(from, to.join(rest)).map_err(chain)?;
        }
        Ok(())
    }

    /// Moves a checked pack into the repository, the `.keep` that holds off a
    /// repack first. Returns that `.keep`, to remove once the refs name what
    /// the pack holds.
    pub(super) fn admit(&self, pack: Pack) -> io::Result<Option<PathBuf>> {
        let mode = self.mode()?;
        let packs = self.objects.join("pack");
        let mut keep = None;
        for from in [pack.keep_path, pack.data_path, pack.index_path]
            .into_iter()
            .flatten()
        {
            let Some(name) = from.file_name() else {
                continue;
            };
            let to = packs.join(name);
            std::fs::set_permissions(&from, mode.clone())?;
            if to.extension().is_some_and(|extension| extension == "keep") {
                // Linked, not moved: what stays here says which `.keep` in
                // the repository is this fetch's, should it be ended before
                // removing it.
                match std::fs::hard_link(&from, &to) {
                    Ok(()) => keep = Some(to),
                    // Another's, which is theirs to remove.
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    // A file system without hard links.
                    Err(_) => {
                        std::fs::rename(&from, &to)?;
                        keep = Some(to);
                    }
                }
            } else if !to.exists() {
                // A pack is named by what it holds: one already here is the
                // same.
                std::fs::rename(&from, &to)?;
            }
        }
        Ok(keep)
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
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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

/// Removes each directory no fetch holds, which one that was ended left, and
/// the `.keep` it had moved in, which would hold its pack for good. The
/// caller holds the [`gate`].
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
        if lock.try_lock().is_err() {
            continue;
        }
        let packs = std::fs::read_dir(dir.join("pack"));
        for left in packs.into_iter().flatten().flatten() {
            let moved = objects.join("pack").join(left.file_name());
            let keep = moved
                .extension()
                .is_some_and(|extension| extension == "keep");
            if keep && same_file(&left.path(), &moved) {
                let _ = std::fs::remove_file(moved);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn same_file(one: &Path, other: &Path) -> bool {
    let identity = |path: &Path| path.metadata().map(|meta| (meta.dev(), meta.ino())).ok();
    identity(one).is_some_and(|one| identity(other) == Some(one))
}

/// Removes what fetches that were ended left of the packs they were taking
/// into `objects`.
pub(crate) fn sweep(objects: &Path) {
    let Ok(objects) = objects.canonicalize() else {
        return;
    };
    if let Ok(_gate) = gate(&objects) {
        sweep_held(&objects);
    }
}

#[cfg(test)]
mod tests {
    use super::sweep;

    // A fetch ended between moving its pack in and moving the refs would
    // otherwise leave a `.keep` that holds that pack for good.
    #[test]
    fn a_sweep_removes_what_an_ended_fetch_held_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let packs = tmp.path().join("objects/pack");
        std::fs::create_dir_all(&packs).unwrap();
        let kept = |fetch: &str, pack: &str| {
            let dir = tmp.path().join(format!("reef-incoming-{fetch}"));
            std::fs::create_dir_all(dir.join("pack")).unwrap();
            let keep = dir.join("pack").join(pack);
            std::fs::write(&keep, "").unwrap();
            std::fs::hard_link(&keep, packs.join(pack)).unwrap();
            dir
        };
        let ended = kept("1-0", "pack-ended.keep");
        let running = kept("2-0", "pack-running.keep");
        std::fs::write(packs.join("pack-another.keep"), "").unwrap();
        let held = std::fs::File::open(&running).unwrap();
        held.lock().unwrap();

        sweep(&tmp.path().join("objects"));

        assert!(!ended.exists());
        assert!(running.exists());
        assert!(!packs.join("pack-ended.keep").exists());
        assert!(packs.join("pack-running.keep").exists());
        assert!(packs.join("pack-another.keep").exists());

        drop(held);
        sweep(&tmp.path().join("objects"));

        assert!(!running.exists());
        assert!(!packs.join("pack-running.keep").exists());
        assert!(packs.join("pack-another.keep").exists());
    }
}
