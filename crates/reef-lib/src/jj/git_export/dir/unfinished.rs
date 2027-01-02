//! The directory an export is written in until it is whole: beside the target, so on the
//! same disk, and named for what it is. It holds a note and the repository being written,
//! which is renamed to the target as the last step.
//!
//! A run removes its own when it ends, and nothing else. One that was killed stays, and
//! nothing here tells it from one that another run, perhaps on another machine, is writing.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use super::sync_directory;

/// What the directory's name begins with, and the note's whole name.
const NAME: &str = "reef-export-unfinished";
const NOTE: &str = "An export by Reef that is not finished. Another export may still be \
                    writing it: delete this directory when none is.\n";
const REPOSITORY: &str = "repository";

pub(super) struct Unfinished {
    dir: PathBuf,
    /// What else of the name was beside it.
    others: Vec<PathBuf>,
}

impl Unfinished {
    /// A new one in `parent`, which goes, with what it holds, when dropped.
    pub(super) fn beside(parent: &Path) -> io::Result<Self> {
        let mut others = Vec::new();
        for entry in std::fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(NAME.as_bytes()) {
                others.push(entry.path());
            }
        }
        others.sort();
        let made = Self {
            dir: new_directory(parent)?,
            others,
        };
        let mut note = File::create_new(made.dir.join(NAME))?;
        note.write_all(NOTE.as_bytes())?;
        note.sync_all()?;
        std::fs::create_dir(made.repository())?;
        Ok(made)
    }

    /// Where the repository is written.
    pub(super) fn repository(&self) -> PathBuf {
        self.dir.join(REPOSITORY)
    }

    /// Makes `target`, which must not be there, and renames the repository over the empty
    /// directory it made, so that nothing of anybody else's is ever replaced. The error for
    /// a `target` that something is at says so ([`is_occupied`]). Returns what else of the
    /// name was beside it.
    pub(super) fn publish(mut self, target: &Path, parent: &Path) -> io::Result<Vec<PathBuf>> {
        std::fs::create_dir(target)?;
        super::hit(super::Point::Claimed);
        if let Err(error) = std::fs::rename(self.repository(), target) {
            // Only if it is still empty.
            let _ = std::fs::remove_dir(target);
            return Err(error);
        }
        super::hit(super::Point::Published);
        sync_directory(parent)?;
        Ok(std::mem::take(&mut self.others))
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // Of a link put at its name, only the link goes. What cannot be removed now, a
        // later export names.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether publishing failed because something is at the target.
pub(super) fn is_occupied(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
    )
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
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn written(parent: &Path) -> Unfinished {
        let made = Unfinished::beside(parent).unwrap();
        std::fs::write(made.repository().join("HEAD"), "ours\n").unwrap();
        made
    }

    /// Somebody, or another export, made the target while this one was being written.
    #[test]
    fn a_target_made_while_the_export_runs_is_left_as_it_is() {
        for held in [None, Some("theirs\n")] {
            let parent = tempfile::tempdir().unwrap();
            let target = parent.path().join("out.git");
            let made = written(parent.path());
            std::fs::create_dir(&target).unwrap();
            if let Some(contents) = held {
                std::fs::write(target.join("HEAD"), contents).unwrap();
            }
            let private = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&target, private).unwrap();
            let dir = made.dir.clone();

            let error = made.publish(&target, parent.path()).unwrap_err();
            assert!(is_occupied(&error), "{held:?}: {error}");
            let kept = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(kept & 0o777, 0o700, "{held:?}");
            let found = std::fs::read_to_string(target.join("HEAD")).ok();
            assert_eq!(found.as_deref(), held);
            assert!(!dir.exists());
        }
    }

    #[test]
    fn a_rename_that_fails_leaves_no_target() {
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("out.git");
        let made = written(parent.path());
        std::fs::remove_dir_all(made.repository()).unwrap();
        made.publish(&target, parent.path()).unwrap_err();
        assert!(!target.exists());
    }

    #[test]
    fn a_run_removes_its_own_and_names_the_others() {
        let parent = tempfile::tempdir().unwrap();
        let first = written(parent.path());
        let second = written(parent.path());
        assert_eq!(second.others.as_slice(), std::slice::from_ref(&first.dir));
        let own = second.dir.clone();
        drop(second);
        assert!(!own.exists());
        assert!(first.repository().join("HEAD").exists());
    }
}
