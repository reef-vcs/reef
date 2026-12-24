//! Where cargo will put a workspace's build output (#559). When the target
//! directory or the build directory resolves outside the workspace, another
//! workspace's build there can make this workspace's tests pass or fail
//! wrongly, so `reef here` and `reef ws run` warn. Cargo resolves both from
//! the environment and its config files; this module follows the same order
//! without running cargo, and treats any config it cannot read or parse as
//! no warning.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Which cargo output directory the setting resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Target,
    Build,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Self::Target => "target directory",
            Self::Build => "build directory",
        }
    }
}

/// A configured directory outside the workspace and the setting that
/// resolved it.
#[derive(Debug, PartialEq, Eq)]
struct Shared {
    kind: Kind,
    setting: &'static str,
    directory: PathBuf,
}

impl Shared {
    fn sentence(&self) -> String {
        format!(
            "Cargo's {} {} ({}) is outside this workspace; other workspaces' builds there can make this workspace's tests pass or fail wrongly (docs/disk.md#one-target-directory-per-workspace).",
            self.kind.noun(),
            self.directory.display(),
            self.setting,
        )
    }
}

/// The warning sentence for `workspace`, or `None` when this process's
/// environment and cargo config leave its target and build directories
/// inside it (or unreadable).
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
    let cargo_home = cargo_home(&env);
    let shared = shared_directories(workspace, cwd, cargo_home.as_deref(), &env);
    if shared.is_empty() {
        return None;
    }
    Some(
        shared
            .iter()
            .map(Shared::sentence)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn cargo_home(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
}

/// The target and build directories that resolve outside `workspace`.
fn shared_directories(
    workspace: &Path,
    cwd: &Path,
    cargo_home: Option<&Path>,
    env: &impl Fn(&str) -> Option<String>,
) -> Vec<Shared> {
    let Ok(root) = workspace.canonicalize() else {
        return Vec::new();
    };
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let configured = resolve(&root, &cwd, cargo_home, env);
    let mut shared = Vec::new();
    for (kind, resolved) in [
        (Kind::Target, configured.target),
        (Kind::Build, configured.build),
    ] {
        if let Some((path, setting)) = resolved
            && let Some(directory) = canonical_best(&path)
            && !directory.starts_with(&root)
        {
            shared.push(Shared {
                kind,
                setting,
                directory,
            });
        }
    }
    shared
}

#[derive(Default)]
struct Configured {
    target: Option<(PathBuf, &'static str)>,
    build: Option<(PathBuf, &'static str)>,
}

/// Cargo's order for each directory: the environment, then the config from
/// the current directory (or the workspace root when outside it) up to `/`,
/// then `$CARGO_HOME`'s config. An unset `build.build-dir` defaults to the
/// target directory, so it only warns when set outside the workspace.
fn resolve(
    workspace: &Path,
    cwd: &Path,
    cargo_home: Option<&Path>,
    env: &impl Fn(&str) -> Option<String>,
) -> Configured {
    let mut configured = Configured::default();
    let mut target_settled = false;
    let mut build_settled = false;
    for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
        if let Some(value) = env(name).filter(|value| !value.is_empty()) {
            configured.target = Some((join_from(cwd, Path::new(&value)), name));
            target_settled = true;
            break;
        }
    }
    if let Some(value) = env("CARGO_BUILD_BUILD_DIR").filter(|value| !value.is_empty()) {
        configured.build = Some((join_from(cwd, Path::new(&value)), "CARGO_BUILD_BUILD_DIR"));
        build_settled = true;
    }
    if !(target_settled && build_settled) {
        let start = if cwd.starts_with(workspace) {
            cwd
        } else {
            workspace
        };
        let mut dir = Some(start);
        while let Some(current) = dir {
            if target_settled && build_settled {
                break;
            }
            match read_config(&current.join(".cargo")) {
                ReadConfig::Absent => {}
                ReadConfig::Invalid => {
                    target_settled = true;
                    build_settled = true;
                    break;
                }
                ReadConfig::Values(values) => {
                    if !target_settled && let Some(value) = values.target_dir {
                        target_settled = true;
                        if !value.is_empty() {
                            configured.target =
                                Some((join_from(current, Path::new(&value)), "build.target-dir"));
                        }
                    }
                    if !build_settled && let Some(value) = values.build_dir {
                        build_settled = true;
                        if !value.is_empty() {
                            configured.build =
                                Some((join_from(current, Path::new(&value)), "build.build-dir"));
                        }
                    }
                }
            }
            dir = current.parent();
        }
    }
    if (!target_settled || !build_settled)
        && let Some(cargo_home) = cargo_home
    {
        let cargo_home = join_from(cwd, cargo_home);
        if let Some(base) = cargo_home.parent() {
            match read_config(&cargo_home) {
                ReadConfig::Invalid | ReadConfig::Absent => {}
                ReadConfig::Values(values) => {
                    if !target_settled
                        && let Some(value) = values.target_dir
                        && !value.is_empty()
                    {
                        configured.target =
                            Some((join_from(base, Path::new(&value)), "build.target-dir"));
                    }
                    if !build_settled
                        && let Some(value) = values.build_dir
                        && !value.is_empty()
                    {
                        configured.build =
                            Some((join_from(base, Path::new(&value)), "build.build-dir"));
                    }
                }
            }
        }
    }
    configured
}

fn join_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

enum ReadConfig {
    Absent,
    Values(ConfigValues),
    Invalid,
}

#[derive(Default)]
struct ConfigValues {
    target_dir: Option<String>,
    build_dir: Option<String>,
}

/// Reads `config` (legacy) or `config.toml` in `cargo_dir`; cargo prefers
/// `config` when both exist.
fn read_config(cargo_dir: &Path) -> ReadConfig {
    for name in ["config", "config.toml"] {
        let path = cargo_dir.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => return parse_config(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return ReadConfig::Invalid,
        }
    }
    ReadConfig::Absent
}

fn parse_config(text: &str) -> ReadConfig {
    let value: toml::Value = match toml::from_str(text) {
        Ok(value) => value,
        Err(_) => return ReadConfig::Invalid,
    };
    let build = match value.get("build") {
        None => return ReadConfig::Values(ConfigValues::default()),
        Some(toml::Value::Table(build)) => build,
        Some(_) => return ReadConfig::Invalid,
    };
    let read = |key: &str| match build.get(key) {
        None => Ok(None),
        Some(toml::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(()),
    };
    match (read("target-dir"), read("build-dir")) {
        (Ok(target_dir), Ok(build_dir)) => ReadConfig::Values(ConfigValues {
            target_dir,
            build_dir,
        }),
        _ => ReadConfig::Invalid,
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

    fn found(shared: &[Shared]) -> Vec<(PathBuf, &'static str)> {
        shared
            .iter()
            .map(|shared| (shared.directory.clone(), shared.setting))
            .collect()
    }

    fn assert_none(shared: &[Shared], why: &str) {
        assert_eq!(shared.len(), 0, "{why}: {shared:?}");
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
        assert_none(
            &shared_directories(
                &ws,
                &ws,
                Some(&base.join("home")),
                &env(&[("CARGO_TARGET_DIR", "cfg-out")]),
            ),
            "environment beats config, and this value is inside",
        );
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                Some(&base.join("home")),
                &env(&[("CARGO_TARGET_DIR", "..")])
            )),
            vec![(base.clone(), "CARGO_TARGET_DIR")],
            "a relative value is relative to cwd"
        );
        // CARGO_BUILD_TARGET_DIR is used when CARGO_TARGET_DIR is unset, and
        // CARGO_TARGET_DIR wins over it.
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_BUILD_TARGET_DIR", "../build-out")])
            )),
            vec![(base.join("build-out"), "CARGO_BUILD_TARGET_DIR")]
        );
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[
                    ("CARGO_TARGET_DIR", "../target-out"),
                    ("CARGO_BUILD_TARGET_DIR", "../build-out"),
                ])
            )),
            vec![(base.join("target-out"), "CARGO_TARGET_DIR")]
        );
    }

    #[test]
    fn a_target_inside_the_workspace_is_no_warning() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        assert_none(
            &shared_directories(&ws, &ws, None, &env(&[("CARGO_TARGET_DIR", "target")])),
            "target inside the workspace",
        );
        assert_none(
            &shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", ws.to_str().unwrap())]),
            ),
            "the workspace root itself counts as inside",
        );
        // A directory that does not exist yet compares by its existing
        // ancestor inside the workspace.
        assert_none(
            &shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", "target/not/built/yet")]),
            ),
            "a missing directory under the workspace is inside",
        );
        // No build-dir set defaults to that inside target directory.
        assert_none(
            &shared_directories(&ws, &ws, None, &env(&[])),
            "default target and build directories are inside",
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
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("from-parent"), "build.target-dir")],
            "an ancestor's config applies and is relative to its own parent"
        );
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../from-ws\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("from-ws"), "build.target-dir")],
            "the workspace's own config wins and is relative to the workspace"
        );
        // A config without the key leaves the deeper setting in force.
        write(&ws.join(".cargo/config.toml"), "[build]\njobs = 2\n");
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("from-parent"), "build.target-dir")]
        );
        // The legacy `.cargo/config` wins when both files exist, and its
        // missing key does not fall back to `config.toml` in the same dir.
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"/toml-out\"\n",
        );
        write(
            &ws.join(".cargo/config"),
            "[build]\ntarget-dir = \"/legacy-out\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(PathBuf::from("/legacy-out"), "build.target-dir")]
        );
        write(&ws.join(".cargo/config"), "[build]\njobs = 2\n");
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("from-parent"), "build.target-dir")]
        );
        // Only config.toml: it is read.
        std::fs::remove_file(ws.join(".cargo/config")).unwrap();
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(PathBuf::from("/toml-out"), "build.target-dir")]
        );
    }

    #[test]
    fn config_search_starts_at_the_current_directory_inside_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        let sub = ws.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../root-out\"\n",
        );
        write(
            &sub.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"../../sub-out\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &sub, None, &env(&[]))),
            vec![(base.join("sub-out"), "build.target-dir")],
            "a subdirectory's config is read when cargo runs there"
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("root-out"), "build.target-dir")],
            "the workspace root does not look down into subdirectories"
        );
        assert_eq!(
            found(&shared_directories(&ws, &base, None, &env(&[]))),
            vec![(base.join("root-out"), "build.target-dir")],
            "outside the workspace the walk starts at the workspace root"
        );
    }

    #[test]
    fn build_dir_resolves_with_its_own_setting_and_default() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let ws = workspace(&base);
        let build_out = base.join("build-out");
        // Environment, relative to cwd.
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_BUILD_BUILD_DIR", "../build-out")])
            )),
            vec![(build_out.clone(), "CARGO_BUILD_BUILD_DIR")]
        );
        // A target dir inside the workspace with an outside build-dir warns
        // for the build directory.
        let shared = shared_directories(
            &ws,
            &ws,
            None,
            &env(&[
                ("CARGO_TARGET_DIR", "target"),
                ("CARGO_BUILD_BUILD_DIR", "../build-out"),
            ]),
        );
        assert_eq!(
            found(&shared),
            vec![(build_out.clone(), "CARGO_BUILD_BUILD_DIR")]
        );
        assert_eq!(shared[0].kind, Kind::Build);
        // Config value relative to the parent of `.cargo`.
        write(
            &ws.join(".cargo/config.toml"),
            "[build]\nbuild-dir = \"../from-config-build\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, None, &env(&[]))),
            vec![(base.join("from-config-build"), "build.build-dir")]
        );
        // The environment wins over config for build-dir too.
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_BUILD_BUILD_DIR", "../build-out")])
            )),
            vec![(build_out.clone(), "CARGO_BUILD_BUILD_DIR")]
        );
        // An outside target dir with no build-dir set warns once for the
        // target dir, not again for build-dir's default.
        std::fs::remove_file(ws.join(".cargo/config.toml")).unwrap();
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", "../target-out")])
            )),
            vec![(base.join("target-out"), "CARGO_TARGET_DIR")]
        );
        // Both outside and configured warn for each setting.
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[
                    ("CARGO_TARGET_DIR", "../target-out"),
                    ("CARGO_BUILD_BUILD_DIR", "../build-out"),
                ])
            )),
            vec![
                (base.join("target-out"), "CARGO_TARGET_DIR"),
                (build_out, "CARGO_BUILD_BUILD_DIR"),
            ]
        );
        // A CARGO_HOME config sets build.build-dir when project configs do not.
        let home = base.join("cargo-home");
        write(
            &home.join("config.toml"),
            "[build]\nbuild-dir = \"home-build\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, Some(&home), &env(&[]))),
            vec![(base.join("home-build"), "build.build-dir")]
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
            found(&shared_directories(&ws, &ws, Some(&home), &env(&[]))),
            vec![(base.join("from-ws"), "build.target-dir")],
            "a project config wins over CARGO_HOME"
        );
        std::fs::remove_file(ws.join(".cargo/config.toml")).unwrap();
        assert_eq!(
            found(&shared_directories(&ws, &ws, Some(&home), &env(&[]))),
            vec![(base.join("from-home"), "build.target-dir")],
            "a relative value in CARGO_HOME's config is relative to its parent"
        );
        write(
            &base.join("cargo-home/config.toml"),
            "[build]\ntarget-dir = \"/home-abs\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, Some(&home), &env(&[]))),
            vec![(PathBuf::from("/home-abs"), "build.target-dir")]
        );
        // Relative CARGO_HOME is relative to cwd.
        assert_eq!(
            found(&shared_directories(
                &ws,
                &base,
                Some(Path::new("cargo-home")),
                &env(&[])
            )),
            vec![(PathBuf::from("/home-abs"), "build.target-dir")]
        );
        // The legacy config wins in CARGO_HOME too.
        write(
            &home.join("config"),
            "[build]\ntarget-dir = \"/home-legacy\"\n",
        );
        assert_eq!(
            found(&shared_directories(&ws, &ws, Some(&home), &env(&[]))),
            vec![(PathBuf::from("/home-legacy"), "build.target-dir")]
        );
        std::fs::remove_file(home.join("config")).unwrap();
        // An unreadable or invalid config gives no warning, not an error.
        write(&home.join("config.toml"), "not = [valid toml\n");
        assert_none(
            &shared_directories(&ws, &ws, Some(&home), &env(&[])),
            "invalid TOML gives no warning",
        );
        write(&home.join("config.toml"), "[build]\ntarget-dir = 7\n");
        assert_none(
            &shared_directories(&ws, &ws, Some(&home), &env(&[])),
            "a wrong value type gives no warning",
        );
        write(&home.join("config.toml"), "build = 3\n");
        assert_none(
            &shared_directories(&ws, &ws, Some(&home), &env(&[])),
            "a non-table build key gives no warning",
        );
        std::fs::remove_file(home.join("config.toml")).unwrap();
        std::fs::create_dir(home.join("config.toml")).unwrap();
        assert_none(
            &shared_directories(&ws, &ws, Some(&home), &env(&[])),
            "an unreadable config gives no warning",
        );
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
        assert_none(
            &shared_directories(&ws, &ws, None, &env(&[])),
            "an invalid deeper config does not fall through to a warning",
        );
        write(&ws.join(".cargo/config.toml"), "[build]\nbuild-dir = [1]\n");
        assert_none(
            &shared_directories(&ws, &ws, None, &env(&[])),
            "an invalid build-dir value gives no warning",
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
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", "out-link")])
            )),
            vec![(shared.canonicalize().unwrap(), "CARGO_TARGET_DIR")]
        );
        // A symlink outside that points inside the workspace is inside.
        std::os::unix::fs::symlink(ws.join("target"), shared.join("in-link")).unwrap();
        assert_none(
            &shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", shared.join("in-link").to_str().unwrap())]),
            ),
            "a symlink outside pointing inside the workspace is inside",
        );
        // A directory that does not exist yet is compared through its
        // longest existing ancestor.
        let future = ws.join("..").join("future-shared");
        assert_eq!(
            found(&shared_directories(
                &ws,
                &ws,
                None,
                &env(&[("CARGO_TARGET_DIR", future.to_str().unwrap())])
            )),
            vec![(base.join("future-shared"), "CARGO_TARGET_DIR")]
        );
    }

    #[test]
    fn the_sentence_names_the_directory_setting_and_doc() {
        let target = Shared {
            kind: Kind::Target,
            setting: "CARGO_TARGET_DIR",
            directory: PathBuf::from("/shared/target"),
        };
        let text = target.sentence();
        assert!(text.contains("target directory /shared/target"), "{text}");
        assert!(text.contains("CARGO_TARGET_DIR"), "{text}");
        assert!(text.contains("other workspaces' builds"), "{text}");
        assert!(text.contains("tests pass or fail wrongly"), "{text}");
        assert!(
            text.contains("docs/disk.md#one-target-directory-per-workspace"),
            "{text}"
        );
        let build = Shared {
            kind: Kind::Build,
            setting: "build.build-dir",
            directory: PathBuf::from("/shared/build"),
        };
        let text = build.sentence();
        assert!(text.contains("build directory /shared/build"), "{text}");
        assert!(text.contains("build.build-dir"), "{text}");
        assert!(
            text.contains("docs/disk.md#one-target-directory-per-workspace"),
            "{text}"
        );
    }
}
