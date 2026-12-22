//! Helpers shared by `reef-vcs`'s integration tests.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "each test binary uses some of these helpers; a panic is the failure report"
)]

pub(crate) mod conflict;
pub(crate) mod mcp;
pub(crate) mod schema;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use serde_json::Value;

/// The crates `reef-daemon` is built from.
const DAEMON_SOURCES: &[&str] = &[
    "reef-daemon",
    "reef-client",
    "reef-lib",
    "reef-api",
    "reef-error",
];

/// This build's `reef-daemon`, which `reef` runs for `daemon run`, `config
/// show`, `restore` and autostart (R2.05). A test binary can only name its
/// own package's binaries, so it is looked for beside `reef`: a
/// workspace-wide build (`cargo nextest run --workspace`, `just test`)
/// puts it there. When it is missing (`-p reef-vcs`), or older than a
/// source file of a crate it is built from (`-p reef-vcs` after a daemon
/// change relinks neither binary), it is built once, with the features and
/// profile the workspace's test build gives it.
pub(crate) fn daemon_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let reef = Path::new(env!("CARGO_BIN_EXE_reef"));
        let beside = reef.with_file_name("reef-daemon");
        let modified = std::fs::metadata(&beside).and_then(|m| m.modified()).ok();
        if modified.is_some() && modified >= newest_source(DAEMON_SOURCES) {
            return beside;
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args([
                "build",
                "-p",
                "reef-daemon",
                "--bin",
                "reef-daemon",
                "--features",
                "testing",
                "--message-format=json-render-diagnostics",
            ])
            .args((!cfg!(debug_assertions)).then_some("--release"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        assert!(output.status.success(), "cargo build -p reef-daemon failed");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|message| {
                message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == "reef-daemon"
            })
            .and_then(|message| message["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no `reef-daemon` executable")
    })
}

/// The newest modification time of any file under `crates/<name>` for
/// each of `crates`: what a binary built from them must not be older than.
fn newest_source(crates: &[&str]) -> Option<SystemTime> {
    fn walk(dir: &Path, newest: &mut Option<SystemTime>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            if path.is_dir() {
                walk(&path, newest);
            } else if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                *newest = (*newest).max(Some(modified));
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut newest = None;
    for name in crates {
        walk(&root.join(name), &mut newest);
    }
    newest
}

/// Links this build's `reef-daemon` into `dir`, beside a copy of `reef`
/// there, so the daemon that copy starts is never another build's.
pub(crate) fn daemon_beside(dir: &Path) {
    std::os::unix::fs::symlink(daemon_bin(), dir.join("reef-daemon")).unwrap();
}

/// Opens `root` at its head with jj-lib.
pub(crate) fn load_repo(root: &Path) -> Arc<jj_lib::repo::ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = reef_daemon::testing::test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

/// Points `main` at a new commit on the head writing `files`, as a landing
/// would; its id.
pub(crate) fn land(root: &Path, files: &[(&str, &str)]) -> String {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::{RefName, WorkspaceName};
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPathBuf;
    let repo = load_repo(root);
    let head = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let parent = pollster::block_on(store.get_commit_async(&head)).unwrap();
    let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(parent.tree());
    for (file, text) in files {
        let path = RepoPathBuf::from_internal_string(*file).unwrap();
        let id = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![parent.id().clone()], tree)
            .set_description("landed")
            .write(),
    )
    .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("landed")).unwrap();
    commit.id().hex()
}

/// Points `main` at a new commit on the root commit holding `files` and
/// nothing else.
pub(crate) fn set_main_files(root: &Path, files: &[(&str, &str)]) {
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    use jj_lib::repo::Repo as _;
    let repo = load_repo(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let mut builder =
        jj_lib::merged_tree_builder::MergedTreeBuilder::new(store.empty_merged_tree());
    for (name, text) in files {
        let path = jj_lib::repo_path::RepoPathBuf::from_internal_string(*name).unwrap();
        let id = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        builder.set_or_remove(
            path,
            Some(jj_lib::backend::TreeValue::File {
                id,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let root_commit = tx.repo().store().root_commit_id().clone();
    let commit =
        pollster::block_on(tx.repo_mut().new_commit(vec![root_commit], tree).write()).unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("main")).unwrap();
}

/// Points `main` at a new commit on the root commit holding a permissive
/// `reef-policy.toml`, so a landing has a policy that allows it (R3.13).
pub(crate) fn set_main_with_policy(root: &Path) {
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    use jj_lib::repo::Repo as _;
    let repo = load_repo(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("reef-policy.toml").unwrap();
    let policy = "version = 1\n\n[owners]\nidentities = [\"alice\"]\n";
    let id = pollster::block_on(store.write_file(&path, &mut policy.as_bytes())).unwrap();
    let mut builder =
        jj_lib::merged_tree_builder::MergedTreeBuilder::new(store.empty_merged_tree());
    builder.set_or_remove(
        path,
        Some(jj_lib::backend::TreeValue::File {
            id,
            executable: false,
            copy_id: jj_lib::backend::CopyId::placeholder(),
        }),
    );
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let root_commit = store.root_commit_id().clone();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![root_commit], tree)
            .set_description("policy")
            .write(),
    )
    .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("policy on main")).unwrap();
}
