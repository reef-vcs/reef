//! The directory an export is written in until it is whole: beside the target, so on the
//! same disk, and named for what it is. It holds a marker and the repository being written,
//! and the run holds a lock on it. Its repository is renamed to the target as the last step.
//!
//! A run that is killed leaves it. The next export beside it removes it, but only when it is
//! provably one of these and no run holds it: the name, the marker, nothing else in it, and a
//! lock that is free.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use nix::libc;

use super::sync_directory;

/// What the directory's name begins with, and the marker's whole name.
const NAME: &str = "reef-export-unfinished";
const MARKER: &str = "An export by Reef that did not finish. The next export beside this \
                      directory removes it.\n";
const REPOSITORY: &str = "repository";

pub(super) struct Unfinished {
    dir: PathBuf,
    /// Held so that no other run removes `dir`.
    _lock: File,
    /// The directories of this name beside it that were not removed.
    pub left: Vec<PathBuf>,
}

impl Unfinished {
    /// A new one in `parent`, after those that ended runs left there are removed. It goes,
    /// with what it holds, when dropped.
    pub(super) fn beside(parent: &Path) -> io::Result<Self> {
        let left = sweep(parent)?;
        let dir = new_directory(parent)?;
        // A sweep that takes the lock first finds no marker and leaves it.
        let lock = open_directory(&dir)?;
        lock.lock()?;
        let made = Self {
            dir,
            _lock: lock,
            left,
        };
        let mut marker = File::create_new(made.dir.join(NAME))?;
        marker.write_all(MARKER.as_bytes())?;
        marker.sync_all()?;
        std::fs::create_dir(made.repository())?;
        Ok(made)
    }

    /// Where the repository is written.
    pub(super) fn repository(&self) -> PathBuf {
        self.dir.join(REPOSITORY)
    }

    /// Renames the repository to `target`, which is not there or is an empty directory, and
    /// makes the rename last a power cut. A `target` that holds something by now is left as
    /// it is, and the error says so ([`is_occupied`]). Returns what was left beside it.
    pub(super) fn publish(mut self, target: &Path, parent: &Path) -> io::Result<Vec<PathBuf>> {
        std::fs::rename(self.repository(), target)?;
        super::hit(super::Point::Published);
        sync_directory(parent)?;
        Ok(std::mem::take(&mut self.left))
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // What cannot be removed now, the next export beside it removes or names.
        let _ = remove(&self.dir);
    }
}

/// Whether a rename failed because something is at its target.
pub(super) fn is_occupied(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
    )
}

/// The marker goes last but for the directory, so that a removal that is stopped leaves what
/// is still known to be one of these.
fn remove(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir.join(REPOSITORY)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::remove_file(dir.join(NAME))?;
    std::fs::remove_dir(dir)
}

/// Removes each directory in `parent` that an ended run left, and returns the others of the
/// name.
fn sweep(parent: &Path) -> io::Result<Vec<PathBuf>> {
    let mut left = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(NAME.as_bytes())
        {
            continue;
        }
        let dir = entry.path();
        match abandoned(&dir) {
            // Held until it is gone.
            Ok(Some(_lock)) => {
                if remove(&dir).is_err() {
                    left.push(dir);
                }
            }
            Ok(None) | Err(_) => left.push(dir),
        }
    }
    left.sort();
    Ok(left)
}

/// The lock on `dir`, when it is provably one an ended run left.
fn abandoned(dir: &Path) -> io::Result<Option<File>> {
    let lock = open_directory(dir)?;
    if lock.try_lock().is_err() {
        return Ok(None);
    }
    let mut marker = String::new();
    let mut found = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(NAME))?;
    if !found.metadata()?.is_file() {
        return Ok(None);
    }
    io::Read::read_to_string(&mut found, &mut marker)?;
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != NAME && name != REPOSITORY {
            return Ok(None);
        }
    }
    Ok((marker == MARKER).then_some(lock))
}

/// Opens the directory `dir` itself, and no link to one.
fn open_directory(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
}

/// A directory of the name in `parent` that was not there.
fn new_directory(parent: &Path) -> io::Result<PathBuf> {
    let mut number = 0_u32;
    loop {
        let dir = parent.join(format!("{NAME}-{}-{number}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_holds_what_it_writes() {
        let parent = tempfile::tempdir().unwrap();
        let first = Unfinished::beside(parent.path()).unwrap();
        let second = Unfinished::beside(parent.path()).unwrap();
        assert_eq!(second.left.as_slice(), std::slice::from_ref(&first.dir));
        assert!(first.repository().is_dir());
    }

    /// Another export's rename came first, or somebody put something there.
    #[test]
    fn a_target_that_holds_something_by_now_is_left_as_it_is() {
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("out.git");
        let made = Unfinished::beside(parent.path()).unwrap();
        std::fs::write(made.repository().join("HEAD"), "ours\n").unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("HEAD"), "theirs\n").unwrap();
        let dir = made.dir.clone();
        let error = made.publish(&target, parent.path()).unwrap_err();
        assert!(is_occupied(&error), "{error}");
        assert_eq!(std::fs::read(target.join("HEAD")).unwrap(), b"theirs\n");
        assert!(!dir.exists());
    }
}
