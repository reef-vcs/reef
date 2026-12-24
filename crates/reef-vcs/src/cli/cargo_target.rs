//! Where cargo will put a workspace's build output (#559). When the target
//! directory resolves outside the workspace, another workspace's build there
//! can make this workspace's tests pass or fail wrongly, so `reef here` and
//! `reef ws run` warn. Cargo resolves the directory from the environment and
//! its config files; this module follows the same order without running
//! cargo, and treats any config it cannot read or parse as no warning.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// What cargo configured: the target directory outside `workspace`, or
/// nothing when it is inside, unset, or cannot be read.
pub(crate) fn outside_workspace(
    workspace: &Path,
    cwd: &Path,
    cargo_home: Option<&Path>,
    env: &impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let root = workspace.canonicalize().ok()?;
    let target = configured(&root, cwd, cargo_home, env)?;
    let target = canonical_best(&target)?;
    (!target.starts_with(&root)).then_some(target)
}

/// The warning sentence for `workspace`, or `None` when this process's
/// environment and cargo config leave the target directory inside it (or
/// unreadable).
pub(crate) fn warning(workspace: &Path) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    warning_in(workspace, &cwd, |name| std::env::var(name).ok())
}

/// [`warning`] with `cwd` and the environment looked up through `env`, so
/// `ws run` resolves relative values from the workspace its command runs in
/// and includes the command's `--env` overrides.
pub(crate) fn warning_in(
    workspace: &Path,
    cwd: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let cargo_home = env("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cargo"))
        });
    let target = outside_workspace(workspace, cwd, cargo_home.as_deref(), &env)?;
    Some(sentence(&target))
}

/// The one sentence `reef here` adds to its hint and `ws run` prints as a
/// note.
pub(crate) fn sentence(directory: &Path) -> String {
    format!(
        "Cargo's target directory {} is outside this workspace; other workspaces' builds there can make this workspace's tests pass or fail wrongly (docs/disk.md#one-target-directory-per-workspace).",
        directory.display()
    )
}

/// Cargo's order: the environment, then each `.cargo` config from the
/// workspace root up to `/`, then `$CARGO_HOME`'s config.
fn configured(
    workspace: &Path,
    cwd: &Path,
    cargo_home: Option<&Path>,
    env: &impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
        if let Some(value) = env(name).filter(|value| !value.is_empty()) {
            return Some(join_from(cwd, Path::new(&value)));
        }
    }
    let mut dir = Some(workspace);
    while let Some(current) = dir {
        match read_target_dir(&current.join(".cargo")) {
            ReadTarget::Absent => {}
            ReadTarget::Target(value) if !value.is_empty() => {
                // Relative to the parent of the `.cargo` directory.
                return Some(join_from(current, Path::new(&value)));
            }
            ReadTarget::Target(_) | ReadTarget::Invalid => return None,
        }
        dir = current.parent();
    }
    let cargo_home = join_from(cwd, cargo_home?);
    // Cargo resolves a relative path in `$CARGO_HOME/config.toml` against
    // the parent of the directory holding the config, as for any config file.
    let base = cargo_home.parent()?;
    match read_target_dir(&cargo_home) {
        ReadTarget::Target(value) if !value.is_empty() => Some(join_from(base, Path::new(&value))),
        ReadTarget::Absent | ReadTarget::Target(_) | ReadTarget::Invalid => None,
    }
}

fn join_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

enum ReadTarget {
    /// No file, or a valid file with no `build.target-dir`.
    Absent,
    Target(String),
    /// A file that cannot be read or parsed, or whose value is not a string.
    Invalid,
}

/// Reads `config.toml`, else the legacy `config` in `cargo_dir`.
fn read_target_dir(cargo_dir: &Path) -> ReadTarget {
    for name in ["config.toml", "config"] {
        let path = cargo_dir.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => return parse_target_dir(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return ReadTarget::Invalid,
        }
    }
    ReadTarget::Absent
}

fn parse_target_dir(text: &str) -> ReadTarget {
    let value: toml::Value = match toml::from_str(text) {
        Ok(value) => value,
        Err(_) => return ReadTarget::Invalid,
    };
    match value.get("build") {
        None => ReadTarget::Absent,
        Some(toml::Value::Table(build)) => match build.get("target-dir") {
            None => ReadTarget::Absent,
            Some(toml::Value::String(dir)) => ReadTarget::Target(dir.clone()),
            Some(_) => ReadTarget::Invalid,
        },
        Some(_) => ReadTarget::Invalid,
    }
}

/// The canonical form of `path`, or of its longest existing ancestor with
/// the missing remainder appended, so a directory not built into yet still
/// compares against the workspace.
fn canonical_best(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Some(canonical);
    }
    let mut ancestor = path.to_path_buf();
    while !ancestor.exists() {
        if !ancestor.pop() {
            return None;
        }
    }
    let mut resolved = ancestor.canonicalize().ok()?;
    let rest = path.strip_prefix(&ancestor).ok()?;
    for component in rest.components() {
        match component {
            Component::Normal(part) => resolved.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .rev()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn workspace(base: &Path) -> PathBuf {
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        ws.canonicalize().unwrap()
    }

    #[test]
    fn env_wins_and_relative_is_from_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        let shared = base.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        // A workspace config outside would lose to the environment.
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"cfg-out\"\n",
        );
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                Some(&base.join("home")),
                &env(&[("CARGO_TARGET_DIR", "cfg-out")])
            ),
            None,
            "environment beats config, and this value is inside"
        );
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                Some(&base.join("home")),
                &env(&[("CARGO_TARGET_DIR", "..")])
            ),
            Some(base.clone()),
            "a relative value is relative to cwd"
        );
        // CARGO_BUILD_TARGET_DIR is used when CARGO_TARGET_DIR is unset, and
        // CARGO_TARGET_DIR wins over it.
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_BUILD_TARGET_DIR", "../build-out")])
            ),
            Some(base.join("build-out"))
        );
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[
                    ("CARGO_TARGET_DIR", "../target-out"),
                    ("CARGO_BUILD_TARGET_DIR", "../build-out"),
                ])
            ),
            Some(base.join("target-out"))
        );
    }

    #[test]
    fn a_target_inside_the_workspace_is_no_warning() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[("CARGO_TARGET_DIR", "target")])),
            None
        );
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", ws.to_str().unwrap())])
            ),
            None,
            "the workspace root itself counts as inside"
        );
        // A directory that does not exist yet compares by its existing
        // ancestor inside the workspace.
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", "target/not/built/yet")])
            ),
            None
        );
    }

    #[test]
    fn the_deepest_cargo_config_wins() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        write(
            &base.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"from-parent\"\n",
        );
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[])),
            Some(base.join("from-parent")),
            "an ancestor's config applies and is relative to its own parent"
        );
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../from-ws\"\n",
        );
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[])),
            Some(base.join("from-ws")),
            "the workspace's own config wins and is relative to the workspace"
        );
        // A config without the key leaves the deeper setting in force.
        write(&ws.join(".cargo/config.toml"), "[build]\njobs = 2\n");
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[])),
            Some(base.join("from-parent"))
        );
        // The legacy `.cargo/config` is read when config.toml is absent.
        std::fs::remove_file(ws.join(".cargo/config.toml")).unwrap();
        write(
            &ws.join(".cargo/config"),
            "[build]\ntarget-dir = \"/legacy-out\"\n",
        );
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[])),
            Some(PathBuf::from("/legacy-out"))
        );
    }

    #[test]
    fn cargo_home_config_is_the_last_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        let home = base.join("cargo-home");
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../from-ws\"\n",
        );
        write(
            &base.join("cargo-home/config.toml"),
            "[build]\ntarget-dir = \"from-home\"\n",
        );
        assert_eq!(
            outside_workspace(&ws, &ws, Some(&home), &env(&[])),
            Some(base.join("from-ws")),
            "a project config wins over CARGO_HOME"
        );
        std::fs::remove_file(ws.join(".cargo/config.toml")).unwrap();
        assert_eq!(
            outside_workspace(&ws, &ws, Some(&home), &env(&[])),
            Some(base.join("from-home")),
            "a relative value in CARGO_HOME's config is relative to its parent"
        );
        write(
            &base.join("cargo-home/config.toml"),
            "[build]\ntarget-dir = \"/home-abs\"\n",
        );
        assert_eq!(
            outside_workspace(&ws, &ws, Some(&home), &env(&[])),
            Some(PathBuf::from("/home-abs"))
        );
        // Relative CARGO_HOME is relative to cwd.
        assert_eq!(
            outside_workspace(&ws, &base, Some(Path::new("cargo-home")), &env(&[])),
            Some(PathBuf::from("/home-abs"))
        );
        // An unreadable or invalid config gives no warning, not an error.
        write(&home.join("config.toml"), "not = [valid toml\n");
        assert_eq!(outside_workspace(&ws, &ws, Some(&home), &env(&[])), None);
        write(&home.join("config.toml"), "[build]\ntarget-dir = 7\n");
        assert_eq!(outside_workspace(&ws, &ws, Some(&home), &env(&[])), None);
        write(&home.join("config.toml"), "build = 3\n");
        assert_eq!(outside_workspace(&ws, &ws, Some(&home), &env(&[])), None);
        std::fs::remove_file(home.join("config.toml")).unwrap();
        std::fs::create_dir(home.join("config.toml")).unwrap();
        assert_eq!(outside_workspace(&ws, &ws, Some(&home), &env(&[])), None);
    }

    #[test]
    fn invalid_workspace_config_gives_no_warning() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        write(
            &base.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../outside\"\n",
        );
        write(&ws.join(".cargo/config.toml"), "this is = = not toml\n");
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[])),
            None,
            "an invalid deeper config does not fall through to a warning"
        );
    }

    #[test]
    fn canonical_comparison_follows_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        std::fs::create_dir_all(ws.join("target")).unwrap();
        let shared = base.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        // A symlink inside the workspace that points outside is outside.
        std::os::unix::fs::symlink(&shared, ws.join("out-link")).unwrap();
        assert_eq!(
            outside_workspace(&ws, &ws, None, &env(&[("CARGO_TARGET_DIR", "out-link")])),
            Some(shared.canonicalize().unwrap())
        );
        // A symlink outside that points inside the workspace is inside.
        std::os::unix::fs::symlink(ws.join("target"), shared.join("in-link")).unwrap();
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", shared.join("in-link").to_str().unwrap())])
            ),
            None
        );
        // A directory that does not exist yet is compared through its
        // longest existing ancestor.
        let future = ws.join("..").join("future-shared");
        assert_eq!(
            outside_workspace(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", future.to_str().unwrap())])
            ),
            Some(base.join("future-shared"))
        );
    }

    #[test]
    fn the_sentence_names_the_directory_and_the_doc() {
        let text = sentence(Path::new("/shared/target"));
        assert!(text.contains("/shared/target"), "{text}");
        assert!(text.contains("other workspaces' builds"), "{text}");
        assert!(text.contains("tests pass or fail wrongly"), "{text}");
        assert!(
            text.contains("docs/disk.md#one-target-directory-per-workspace"),
            "{text}"
        );
    }
}
