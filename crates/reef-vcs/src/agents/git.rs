//! What `reef init` asks git about the repository it writes in: which of
//! its files git tracks, and where git's own ignore list (`info/exclude`)
//! is (#192).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::FileError;

/// A git working tree whose top is the repository's root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Git {
    /// The working tree's top, canonical.
    top: PathBuf,
    /// `info/exclude`, absolute: the ignore list that is this clone's
    /// alone, never committed.
    exclude: PathBuf,
}

impl Git {
    /// The git working tree at `root` (canonical), or why there is none,
    /// in words: `git` is not installed, git's own error (`root` is in no
    /// working tree, or git refuses it), or the tree's top is another
    /// directory.
    pub(crate) fn open(root: &Path) -> Result<Result<Git, String>, FileError> {
        let output = git(root)
            .args(["rev-parse", "--show-toplevel", "--git-path", "info/exclude"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Err("git is not installed".to_owned()));
            }
            Err(source) => return Err(failed(source)),
        };
        if !output.status.success() {
            return Ok(Err(String::from_utf8_lossy(&output.stderr)
                .trim()
                .to_owned()));
        }
        let mut lines = output
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&output.stdout)
            .split(|&byte| byte == b'\n');
        let (Some(top), Some(exclude), None) = (lines.next(), lines.next(), lines.next()) else {
            return Ok(Err("a path git printed has a line break in it".to_owned()));
        };
        let top = Path::new(OsStr::from_bytes(top));
        let top = match top.canonicalize() {
            Ok(top) => top,
            Err(error) => return Ok(Err(format!("{}: {error}", top.display()))),
        };
        if top != root {
            return Ok(Err(format!("the working tree's top is {}", top.display())));
        }
        Ok(Ok(Git {
            exclude: root.join(OsStr::from_bytes(exclude)),
            top,
        }))
    }

    /// The working tree's top.
    pub(crate) fn top(&self) -> &Path {
        &self.top
    }

    /// `info/exclude`'s absolute path.
    pub(crate) fn exclude(&self) -> &Path {
        &self.exclude
    }

    /// Which of `files` (absolute, under [`Git::top`] or not) git tracks,
    /// in one `git ls-files` run for them all. A name that differs only in
    /// case counts as tracked: on a case-insensitive file system it is the
    /// same file.
    pub(crate) fn tracked(&self, files: &[&Path]) -> Result<HashSet<PathBuf>, FileError> {
        let under: Vec<(&Path, &Path)> = files
            .iter()
            .filter_map(|&file| Some((file, file.strip_prefix(&self.top).ok()?)))
            .collect();
        if under.is_empty() {
            return Ok(HashSet::new());
        }
        let mut command = git(&self.top);
        command.args(["ls-files", "-z", "--"]);
        for (_, relative) in &under {
            let mut spec = b":(literal,icase)".to_vec();
            spec.extend_from_slice(relative.as_os_str().as_bytes());
            command.arg(OsStr::from_bytes(&spec));
        }
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(failed)?;
        let Output { status, stdout, .. } = &output;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(failed(io::Error::other(format!(
                "git ls-files: {}",
                stderr.trim()
            ))));
        }
        let listed: Vec<&[u8]> = stdout
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
            .collect();
        Ok(under
            .into_iter()
            .filter(|(_, relative)| {
                let relative = relative.as_os_str().as_bytes();
                listed
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(relative))
            })
            .map(|(file, _)| file.to_owned())
            .collect())
    }

    /// Which of `files` (absolute, under [`Git::top`] or not) git's ignore
    /// rules leave showing, whether or not git tracks them, in one `git
    /// check-ignore` run for them all: each with the rule that un-ignores
    /// it as git reports it (`source:line: pattern`), or that none ignores
    /// it.
    pub(crate) fn shown(&self, files: &[&Path]) -> Result<Vec<(PathBuf, String)>, FileError> {
        let under: Vec<&Path> = files
            .iter()
            .filter_map(|file| file.strip_prefix(&self.top).ok())
            .collect();
        if under.is_empty() {
            return Ok(Vec::new());
        }
        let mut child = git(&self.top)
            .args(["check-ignore", "-v", "-n", "--no-index", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let mut input = Vec::new();
        for path in &under {
            input.extend_from_slice(path.as_os_str().as_bytes());
            input.push(0);
        }
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&input).map_err(failed)?;
        }
        let output = child.wait_with_output().map_err(failed)?;
        // 1: none of them is ignored.
        if !matches!(output.status.code(), Some(0 | 1)) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(failed(io::Error::other(format!(
                "git check-ignore: {}",
                stderr.trim()
            ))));
        }
        let fields: Vec<&[u8]> = output.stdout.split(|&byte| byte == 0).collect();
        Ok(fields
            .as_chunks::<4>()
            .0
            .iter()
            .filter_map(|[source, line, pattern, path]| {
                let why = match pattern.first() {
                    None => "no rule ignores it".to_owned(),
                    Some(b'!') => format!(
                        "{}:{}: {}",
                        String::from_utf8_lossy(source),
                        String::from_utf8_lossy(line),
                        String::from_utf8_lossy(pattern)
                    ),
                    Some(_) => return None,
                };
                Some((self.top.join(OsStr::from_bytes(path)), why))
            })
            .collect())
    }
}

/// The submodule paths `top`'s `.gitmodules` lists, relative to `top`;
/// none when it has no `.gitmodules` or git cannot read it.
pub(crate) fn submodules(top: &Path) -> Vec<PathBuf> {
    if !top.join(".gitmodules").is_file() {
        return Vec::new();
    }
    let Ok(output) = git(top)
        .args(["config", "--file", ".gitmodules", "-z", "--get-regexp"])
        .arg(r"^submodule\..*\.path$")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    // Each entry is the key, a newline, then the value.
    output
        .stdout
        .split(|&byte| byte == 0)
        .filter_map(|entry| Some(&entry[entry.iter().position(|&byte| byte == b'\n')? + 1..]))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect()
}

/// `git -C dir`, blind to the variables that name another repository:
/// Reef names the repository by its directory alone.
fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        // These change how git reads the `:(literal,icase)` pathspecs.
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(var);
    }
    command.arg("-C").arg(dir);
    command
}

fn failed(source: io::Error) -> FileError {
    FileError {
        op: "run",
        path: PathBuf::from("git"),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn open_needs_the_top_and_tracked_asks_once_for_all() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(Git::open(&root).unwrap().is_err());
        git(&root, &["init", "-q"]);
        std::fs::create_dir(root.join("sub")).unwrap();
        assert_eq!(
            Git::open(&root.join("sub")).unwrap(),
            Err(format!("the working tree's top is {}", root.display())),
        );
        let repo = Git::open(&root).unwrap().unwrap();
        assert_eq!(repo.top(), root);
        assert_eq!(repo.exclude(), root.join(".git/info/exclude"));
        for name in ["a.md", "sub/[x]*.md"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        git(&root, &["add", "a.md", "sub"]);
        let a = root.join("a.md");
        let glob = root.join("sub/[x]*.md");
        let upper = root.join("A.md");
        let untracked = root.join("sub/x.md");
        let outside = PathBuf::from("/elsewhere/a.md");
        let files = [&*a, &*glob, &*upper, &*untracked, &*outside];
        let tracked = repo.tracked(&files).unwrap();
        assert_eq!(tracked, HashSet::from([a.clone(), glob, upper]));
        assert!(repo.tracked(&[&*outside]).unwrap().is_empty());
    }
}
