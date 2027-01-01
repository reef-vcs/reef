//! The staging directory's own life: removed before a run and after a failed one, and
//! synced before a run succeeds. No run reuses one, since repository content can supply it:
//! in a colocated repository `git pull` can add `.jj/repo.migrating`, links included.

use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::{MigrateError, Result, STAGING_DIR, io_at};

/// Removes the staging directory, if there is one, and follows no link to do it. Refuses,
/// removing nothing, what is not a directory, a directory something is mounted in, and any
/// staging directory without `.jj/repo` beside it: a swap that stopped between its two
/// renames leaves that, and staging may then be the only copy.
pub(super) fn remove(workspace_root: &Path) -> Result<()> {
    let staging = workspace_root.join(STAGING_DIR);
    let leftover = |why: String, only_copy| MigrateError::Leftover {
        path: staging.clone(),
        why,
        only_copy,
        run: None,
    };
    let kept = |why: String| leftover(why, false);
    let unsupported = |path: PathBuf, reason: &str| MigrateError::Unsupported {
        path,
        reason: reason.to_owned(),
    };
    match std::fs::symlink_metadata(&staging) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => {
            return Err(unsupported(staging, "it is a link or a file: move it away"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(kept(error.to_string())),
    }
    let repo = workspace_root.join(".jj/repo");
    if !std::fs::symlink_metadata(&repo).is_ok_and(|found| found.is_dir()) {
        return Err(leftover(
            "`.jj/repo` is missing, so it may be the only copy".to_owned(),
            true,
        ));
    }
    // `remove_dir_all` empties whatever is mounted inside, so look before it removes.
    if let Some(at) = mounted(&staging).map_err(|error| kept(error.to_string()))? {
        return Err(unsupported(at, "something is mounted on it: unmount it"));
    }
    std::fs::remove_dir_all(&staging).map_err(|error| kept(error.to_string()))
}

/// The first directory at or under `dir` that something is mounted on. Fails on a directory
/// that cannot be read.
fn mounted(dir: &Path) -> io::Result<Option<PathBuf>> {
    let parent = dir.parent().unwrap_or(dir);
    let device = std::fs::metadata(parent)?.dev();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        if std::fs::symlink_metadata(&dir)?.dev() != device {
            return Ok(Some(dir));
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    // Linux can bind-mount a directory of the same device, which only the mount table shows.
    #[cfg(target_os = "linux")]
    {
        let dir = std::fs::canonicalize(dir)?;
        let table = std::fs::read("/proc/self/mountinfo")?;
        let found = table
            .split(|byte| *byte == b'\n')
            .filter_map(mount_point)
            .find(|point| point.starts_with(&dir));
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The mount point of a line of `/proc/self/mountinfo`: its fifth field, in which a space, a
/// tab, a newline and a backslash are three octal digits.
#[cfg(any(target_os = "linux", test))]
fn mount_point(line: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    let mut rest = line.split(|byte| *byte == b' ').nth(4)?;
    let mut path = Vec::with_capacity(rest.len());
    while let Some((&byte, after)) = rest.split_first() {
        let escaped = (byte == b'\\')
            .then(|| after.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        path.push(escaped.unwrap_or(byte));
        rest = if escaped.is_some() {
            &after[3..]
        } else {
            after
        };
    }
    Some(std::ffi::OsString::from_vec(path).into())
}

/// With the `testing` feature, every path a migration has synced itself, for a test to
/// compare with the files it left.
#[cfg(feature = "testing")]
pub static SYNCED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(super) fn sync(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(io_at(path))?;
    #[cfg(feature = "testing")]
    SYNCED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.to_owned());
    Ok(())
}

/// Syncs every directory and file of the staging repository that its writer did not: the
/// object store syncs its own in `store/reef`, and jj what it writes in `op_store/reef`.
pub(super) fn sync_tree(staging: &Path) -> Result<()> {
    let written = [staging.join("op_store/reef"), staging.join("store/reef")];
    let mut dirs = vec![staging.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io_at(&dir))? {
            let entry = entry.map_err(io_at(&dir))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(io_at(&path))?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && !written.iter().any(|writer| path.starts_with(writer)) {
                sync(&path)?;
            }
        }
        sync(&dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_table_line_names_its_mount_point() {
        let line = br"36 35 98:0 /mnt1 /a\040b\134c rw,noatime shared:1 - ext3 /dev/root rw";
        assert_eq!(mount_point(line), Some(PathBuf::from("/a b\\c")));
        assert_eq!(mount_point(b"short line"), None);
    }
}
