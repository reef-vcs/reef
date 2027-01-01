//! Where a fetch's objects stay until they are checked, as git quarantines
//! what is pushed to it: a repository of objects beside `objects` that reads
//! `objects` as an alternate.

use std::path::{Path, PathBuf};

/// The directory, beside `objects`, a pack is taken into and checked in.
const QUARANTINE: &str = "reef-incoming";

/// A place for a fetch's objects until they are known to be whole, so that
/// one that is refused or ended leaves nothing in the repository: no later
/// fetch finds a commit whose files never came.
pub(super) struct Quarantine {
    /// The repository's pack directory.
    packs: PathBuf,
    dir: PathBuf,
    /// Held while this exists: one of Reef's own fetches at a time.
    _lock: std::fs::File,
}

impl Quarantine {
    pub(super) fn new(repo: &gix::Repository) -> std::io::Result<Quarantine> {
        let packs = repo.objects.store_ref().path().join("pack");
        std::fs::create_dir_all(&packs)?;
        // Resolved, so that a move from beside `objects` stays on its disk.
        let packs = packs.canonicalize()?;
        let lock = std::fs::File::open(&packs)?;
        lock.lock()?;
        let (objects, dir) = quarantine_of(&packs)?;
        // What a fetch that was ended left.
        remove_all(&dir)?;
        std::fs::create_dir_all(dir.join("pack"))?;
        std::fs::create_dir_all(dir.join("info"))?;
        let mut alternates = objects.into_os_string().into_encoded_bytes();
        alternates.push(b'\n');
        std::fs::write(dir.join("info/alternates"), alternates)?;
        Ok(Quarantine {
            packs,
            dir,
            _lock: lock,
        })
    }

    /// `repo`, writing new objects here and reading its own too.
    pub(super) fn repository(&self, repo: &gix::Repository) -> std::io::Result<gix::Repository> {
        let mut objects = gix::odb::at_opts(
            self.dir.clone(),
            repo.object_hash(),
            [],
            gix::odb::store::init::Options::default(),
        )?;
        objects
            .set_pack_cache(|| Box::<gix::odb::pack::cache::lru::StaticLinkedList<64>>::default());
        let mut incoming = repo.clone();
        incoming.objects = objects.into();
        Ok(incoming)
    }

    /// Moves a checked pack into the repository, the `.keep` that holds off a
    /// repack first. Returns that `.keep`, to remove once the refs name what
    /// the pack holds.
    pub(super) fn admit(
        &self,
        pack: gix::odb::pack::bundle::write::Outcome,
    ) -> std::io::Result<Option<PathBuf>> {
        use std::os::unix::fs::OpenOptionsExt as _;
        // git's mode for a pack, as the umask leaves it.
        let probe = self.dir.join("mode");
        let mode = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(probe)?
            .metadata()?
            .permissions();
        let mut keep = None;
        for from in [pack.keep_path, pack.data_path, pack.index_path]
            .into_iter()
            .flatten()
        {
            let Some(name) = from.file_name() else {
                continue;
            };
            let to = self.packs.join(name);
            // A pack is named by what it holds: one already here is the same.
            if to.exists() {
                continue;
            }
            std::fs::set_permissions(&from, mode.clone())?;
            std::fs::rename(&from, &to)?;
            if to.extension().is_some_and(|extension| extension == "keep") {
                keep = Some(to);
            }
        }
        Ok(keep)
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The `objects` directory holding `packs`, and its quarantine beside it.
fn quarantine_of(packs: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let objects = packs.parent();
    match objects.and_then(|objects| Some((objects, objects.parent()?))) {
        Some((objects, beside)) => Ok((objects.to_owned(), beside.join(QUARANTINE))),
        None => Err(std::io::Error::other("the pack directory has no parent")),
    }
}

fn remove_all(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes what a fetch that was ended left of the pack it was taking into
/// `objects`, unless another is running.
pub(crate) fn sweep(objects: &Path) {
    let Ok(packs) = objects.join("pack").canonicalize() else {
        return;
    };
    if let Ok(lock) = std::fs::File::open(&packs)
        && lock.try_lock().is_ok()
        && let Ok((_, dir)) = quarantine_of(&packs)
    {
        let _ = remove_all(&dir);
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
            let dir = tmp.path().join("reef-incoming").join(fetch);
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

        assert!(!tmp.path().join("reef-incoming").exists());
        assert!(!packs.join("pack-running.keep").exists());
        assert!(packs.join("pack-another.keep").exists());
    }
}
