//! `reef repo export` (R4.16) with the real CLI against a daemon's socket, on repositories
//! the converter made from real git histories, and with plain git as the judge.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "test code; one scenario to a function"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use jj_lib::backend::{CopyId, FileId, MillisSinceEpoch, TreeValue};
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{Repo as _, RepoLoader};
use jj_lib::repo_path::RepoPathBuf;
use reef_api::v1::ExportRepositoryRequest;
use reef_daemon::testing::{
    TestDaemon, export_cancelled, export_reached, hold_exports, test_settings,
};
use reef_lib::jj::git_export::ExportStep;
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::{NoSources, store_factories};
use serde_json::Value;

mod common;

const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:aa\nsize 12\n";

/// `program` in `dir`, with nothing of the user's git or Reef settings.
fn command(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A Person")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A Person")
        .env("GIT_COMMITTER_EMAIL", "a@example.com");
    for name in [
        "REEF_SOCKET",
        "REEF_CONFIG",
        "REEF_LOG",
        "RUST_LOG",
        "REEF_OUTPUT",
        "REEF_WORKSPACE",
        "REEF_AGENT",
        "AI_AGENT",
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "OPENCODE",
    ] {
        command.env_remove(name);
    }
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = command("git", dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

fn reef_command(daemon: &TestDaemon, dir: &Path, args: &[&str]) -> Command {
    common::daemon_bin();
    let mut command = command(env!("CARGO_BIN_EXE_reef"), dir);
    command
        .env("REEF_STATE_DIR", daemon.state_dir())
        .arg("--no-autostart")
        .args(args);
    command
}

/// Runs `reef` off the runtime's threads, which the in-process daemon needs, and checks
/// what it printed against `reef schema`.
async fn reef(daemon: &TestDaemon, dir: &Path, args: &[&str]) -> Output {
    let mut command = reef_command(daemon, dir, args);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    common::schema::check(args, &output);
    output
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

async fn json(daemon: &TestDaemon, dir: &Path, args: &[&str]) -> Value {
    let output = reef(daemon, dir, args).await;
    assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The error document of `reef`, which failed.
async fn refused(daemon: &TestDaemon, dir: &Path, args: &[&str]) -> Value {
    let output = reef(daemon, dir, args).await;
    assert!(!output.status.success(), "{args:?} succeeded");
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    let document: Value = serde_json::from_str(&said).unwrap_or_else(|_| panic!("{said}"));
    document["error"].clone()
}

/// A registered git repository with a remote, as a team's is before it migrates:
/// `main` with an annotated tag, a plain one and an LFS pointer, `release` and `pushed` off
/// it, `pushed` and `main` on the remote, and `local` on no remote.
async fn git_repository(daemon: &TestDaemon, extra: impl FnOnce(&Path)) -> PathBuf {
    let dir = daemon.tmp.path().canonicalize().unwrap();
    let root = dir.join("team");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "--initial-branch=main"]);
    // No `git` of git's own starts a repack while a test reads the repository.
    git(&root, &["config", "gc.auto", "0"]);
    let write = |name: &str, contents: &str| std::fs::write(root.join(name), contents).unwrap();
    let commit = |message: &str| {
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", message]);
    };
    write("a.txt", "one\n");
    write(
        "reef-policy.toml",
        "version = 1\n\n[owners]\nidentities = [\"alice\"]\n",
    );
    write("big.bin", LFS_POINTER);
    commit("first");
    git(&root, &["tag", "-a", "v1", "-m", "version one"]);
    write("a.txt", "two\n");
    commit("second");
    git(&root, &["tag", "light"]);
    for branch in ["release", "pushed", "local"] {
        git(&root, &["checkout", "-qb", branch, "main"]);
        write(&format!("{branch}.txt"), "of a branch\n");
        commit(&format!("on {branch}"));
    }
    git(&root, &["checkout", "-q", "main"]);
    let remote = dir.join("origin.git");
    git(&dir, &["init", "-q", "--bare", remote.to_str().unwrap()]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&root, &["push", "-q", "origin", "main", "pushed"]);
    extra(&root);
    // Twice: the first makes jj's side, the second takes in what git has.
    for _ in 0..2 {
        json(daemon, &root, &["repo", "register", "."]).await;
    }
    root
}

/// `daemon` restarted on the repository at `root` moved to the Reef backend. No command
/// migrates one yet, so the test swaps the stores itself.
async fn migrated(daemon: TestDaemon, root: &Path) -> TestDaemon {
    let stopped = daemon.stop_keeping().await;
    let at = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        let options = MigrateOptions {
            min_free_bytes: 0,
            cancel: &cancel,
        };
        pollster::block_on(migrate(&at, &test_settings(), options, &mut |_| {})).unwrap();
        std::fs::rename(at.join(".jj/repo"), at.join(".jj/repo.git-backend")).unwrap();
        std::fs::rename(at.join(STAGING_DIR), at.join(".jj/repo")).unwrap();
    })
    .await
    .unwrap();
    stopped.start().await
}

async fn daemon() -> TestDaemon {
    TestDaemon::start_with(|config| {
        config.identity.name = "Me".into();
        config.identity.email = "me@example.com".into();
    })
    .await
}

/// Makes a change on `parent` in a Reef workspace adding `file`, and describes it. Returns
/// the workspace.
async fn change(daemon: &TestDaemon, root: &Path, parent: &str, file: &str) -> PathBuf {
    let created = json(daemon, root, &["ws", "create", "--new-on", parent]).await;
    let path = PathBuf::from(created["path"].as_str().unwrap());
    std::fs::write(path.join(file), format!("{file}\n")).unwrap();
    json(daemon, &path, &["describe", "-m", file]).await;
    path
}

/// Each ref of the repository at `dir`, with what it points to.
fn refs(dir: &Path) -> Vec<(String, String)> {
    git(dir, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .lines()
        .map(|line| {
            let (name, id) = line.split_once(' ').unwrap();
            (name.to_owned(), id.to_owned())
        })
        .collect()
}

fn names(export: &Value) -> Vec<&str> {
    let refs = export["refs"].as_array().unwrap();
    refs.iter().map(|r| r["name"].as_str().unwrap()).collect()
}

/// Why `export` left `name` out, if it did.
fn why<'a>(export: &'a Value, name: &str) -> Option<&'a str> {
    let left = export["left_out"].as_array().unwrap();
    let found = left.iter().find(|left| left["name"] == name)?;
    found["reason"].as_str()
}

fn has_object(dir: &Path, id: &str) -> bool {
    let mut command = command("git", dir);
    command.args(["cat-file", "-e", id]);
    command.output().unwrap().status.success()
}

/// The default branch, a landing destination and what a git remote has leave, and nothing
/// else; plain git clones the result with the ids git had.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_takes_what_has_landed_or_left_and_no_draft() {
    let daemon = daemon().await;
    // A branch only the store's remote has, which is no git remote.
    let root = git_repository(&daemon, |root| {
        let store = root.parent().unwrap().join("store.git");
        git(root, &["init", "-q", "--bare", store.to_str().unwrap()]);
        git(root, &["remote", "add", "store", store.to_str().unwrap()]);
        git(root, &["checkout", "-qb", "shared-draft", "main"]);
        std::fs::write(root.join("shared.txt"), "a draft on the store\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "a shared draft"]);
        git(root, &["push", "-q", "store", "shared-draft"]);
        git(root, &["checkout", "-q", "main"]);
    })
    .await;
    let before = refs(&root.join(".git"));
    let id = |name: &str| {
        let found = before.iter().find(|(found, _)| found == name);
        found.map(|(_, id)| id.clone()).expect(name)
    };
    let daemon = migrated(daemon, &root).await;
    std::fs::write(
        root.join(".jj/repo/store/reef/remote.toml"),
        "name = \"store\"\nurl = \"https://127.0.0.1:1\"\nrepository = \"r\"\n",
    )
    .unwrap();
    // A landing makes `release` a destination.
    let on_release = change(&daemon, &root, "release", "landed.txt").await;
    json(&daemon, &on_release, &["propose", "--to", "release"]).await;
    let landed = json(
        &daemon,
        &on_release,
        &["-o", "json", "land", "--wait", "60s"],
    )
    .await;
    assert_eq!(landed["outcome"], "landed", "{landed}");
    // A draft: a change nobody proposed.
    change(&daemon, &root, "main", "draft.txt").await;

    let dir = root.parent().unwrap();
    // A path from the caller's directory, not the daemon's.
    let args = [
        "repo",
        "export",
        "out.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let export = json(&daemon, dir, &args).await;
    let out = dir.join("out.git");
    assert_eq!(export["dir"], out.to_str().unwrap(), "{export}");
    assert_eq!(
        export["from_git"],
        root.join(".git").to_str().unwrap(),
        "{export}"
    );
    assert_eq!(
        names(&export),
        [
            "refs/heads/main",
            "refs/heads/pushed",
            "refs/heads/release",
            "refs/tags/light",
            "refs/tags/v1",
        ],
        "{export}"
    );
    assert_eq!(why(&export, "refs/heads/local"), Some("not_asked"));
    assert_eq!(why(&export, "refs/heads/shared-draft"), Some("not_asked"));
    assert_eq!(
        why(&export, "refs/remotes/origin/main"),
        Some("not_branch_or_tag")
    );
    assert_eq!(why(&export, "refs/jj/keep/*"), Some("kept_by_jj"));
    assert_eq!(export["lfs_pointers"], 1, "{export}");
    assert_eq!(export["plain_tags"], Value::Array(vec![]), "{export}");
    assert_eq!(export["unfinished"], Value::Array(vec![]), "{export}");

    for name in [
        "refs/heads/main",
        "refs/heads/pushed",
        "refs/tags/light",
        "refs/tags/v1",
    ] {
        assert_eq!(git(&out, &["rev-parse", name]), id(name), "{name}");
    }
    assert_eq!(git(&out, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    // Neither the draft's file nor the branches left out are among the objects.
    for gone in ["draft.txt", "shared-draft"] {
        let listed = git(&out, &["rev-list", "--objects", "--all"]);
        assert!(!listed.contains(gone), "{gone}: {listed}");
    }
    assert!(!has_object(&out, &id("refs/heads/local")));
    assert!(!has_object(&out, &id("refs/heads/shared-draft")));
    let blob = {
        let file = dir.join("draft-blob");
        std::fs::write(&file, "draft.txt\n").unwrap();
        git(dir, &["hash-object", file.to_str().unwrap()])
    };
    assert!(!has_object(&out, &blob), "the draft's file left");
    git(&out, &["fsck", "--strict", "--full"]);
    git(dir, &["clone", "-q", out.to_str().unwrap(), "clone"]);
    let clone = dir.join("clone");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), id("refs/heads/main"));
    assert_eq!(
        git(&clone, &["log", "--format=%s", "origin/release"])
            .lines()
            .next(),
        Some("landed.txt")
    );

    // The command it prints pushes it.
    git(dir, &["init", "-q", "--bare", "host.git"]);
    let push = export["push"]
        .as_str()
        .unwrap()
        .replace("<url>", "../host.git");
    let pushed = command("sh", &out).args(["-c", &push]).output().unwrap();
    assert!(pushed.status.success(), "{push}: {}", stderr(&pushed));
    assert_eq!(refs(&dir.join("host.git")), refs(&out));

    // Never into a directory that is there.
    let error = refused(&daemon, dir, &args).await;
    assert_eq!(error["kind"], "conflict", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("is there already"),
        "{error}"
    );
    assert!(
        error["hint"].as_str().unwrap().contains("new directory"),
        "{error}"
    );
    assert_eq!(refs(&out).len(), 5);

    // Text, and a branch named by hand.
    let args = [
        "-o",
        "text",
        "repo",
        "export",
        "text.git",
        "--bookmark",
        "local",
        "--repo",
        root.to_str().unwrap(),
    ];
    let output = reef(&daemon, dir, &args).await;
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    for said in [
        "written: 6 branches and tags",
        "refs/heads/local",
        "left out: ",
        "`--bookmark <name>` adds one",
        "refs/heads/shared-draft",
        "drafts among them",
        "LFS: 1 files are Git LFS pointers",
        "next: git -C ",
        "export to a new directory and push from it",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert_eq!(
        git(&dir.join("text.git"), &["rev-parse", "refs/heads/local"]),
        id("refs/heads/local")
    );
    let args = [
        "repo",
        "export",
        "none.git",
        "--bookmark",
        "nope",
        "--repo",
        root.to_str().unwrap(),
    ];
    let error = refused(&daemon, dir, &args).await;
    assert_eq!(error["kind"], "not_found", "{error}");
    assert!(!dir.join("none.git").exists());

    // The API takes no path of the daemon's own choosing: both must be absolute.
    for (to, from_git) in [("rel.git", ""), ("/tmp/rel.git", "elsewhere")] {
        let request = ExportRepositoryRequest {
            repo: root.to_str().unwrap().to_owned(),
            dir: to.to_owned(),
            bookmarks: Vec::new(),
            from_git: from_git.to_owned(),
        };
        let error = daemon.client.export_repository(request).await.unwrap_err();
        assert!(
            error.to_string().contains("is not an absolute path"),
            "{to} {from_git}: {error}"
        );
    }

    // A remote daemon is not asked.
    let args = [
        "--remote",
        "https://127.0.0.1:1",
        "repo",
        "export",
        "remote.git",
    ];
    let error = refused(&daemon, dir, &args).await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("does not run on a remote daemon"),
        "{error}"
    );

    // A machine that did not migrate: the tags may have had a message, and it says so.
    std::fs::rename(root.join(".git"), dir.join("elsewhere")).unwrap();
    let args = [
        "repo",
        "export",
        "alone.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let alone = json(&daemon, dir, &args).await;
    assert_eq!(alone["from_git"], Value::Null, "{alone}");
    assert_eq!(
        alone["plain_tags"],
        serde_json::json!(["light", "v1"]),
        "{alone}"
    );
    assert_eq!(
        git(&dir.join("alone.git"), &["rev-parse", "refs/heads/main"]),
        id("refs/heads/main")
    );
    let args = [
        "-o",
        "text",
        "repo",
        "export",
        "alone-text.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let output = reef(&daemon, dir, &args).await;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        text.contains("the machine that migrated this repository has the original"),
        "{text}"
    );
    // Named by hand, from the caller's directory.
    let args = [
        "repo",
        "export",
        "named.git",
        "--from-git",
        "elsewhere",
        "--repo",
        root.to_str().unwrap(),
    ];
    let named = json(&daemon, dir, &args).await;
    assert_eq!(named["plain_tags"], Value::Array(vec![]), "{named}");
    assert_eq!(
        git(&dir.join("named.git"), &["rev-parse", "refs/tags/v1"]),
        id("refs/tags/v1")
    );
    daemon.stop().await;
}

/// A commit on the bookmark `name` made with jj before the migration, on `main`, with the
/// author's time `millis` and `path` added.
fn from_git(root: &Path, name: &str, path: &str, millis: i64) {
    let repo = common::load_repo(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let main = repo.view().get_local_bookmark(RefName::new("main"));
    let main = main.as_normal().unwrap().clone();
    let parent = pollster::block_on(store.get_commit_async(&main)).unwrap();
    let mut builder = MergedTreeBuilder::new(parent.tree());
    let path = RepoPathBuf::from_internal_string(path).unwrap();
    let id = pollster::block_on(store.write_file(&path, &mut b"x\n".as_slice())).unwrap();
    builder.set_or_remove(
        path,
        Some(TreeValue::File {
            id,
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let mut author = parent.author().clone();
    author.timestamp.timestamp = MillisSinceEpoch(millis);
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![main], tree)
            .set_author(author)
            .set_description(name)
            .write(),
    )
    .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("from git")).unwrap();
}

/// A branch somebody adds has not landed: what git brought into it is held to what the
/// landing gate asks, by commit and path. What a git remote has is history.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_added_by_hand_is_asked_what_a_landing_asks() {
    let daemon = daemon().await;
    let root = git_repository(&daemon, |_| {}).await;
    let at = root.clone();
    tokio::task::spawn_blocking(move || {
        from_git(&at, "dot", "d/git~1", 1_700_000_000_000);
        from_git(&at, "old", "old.txt", -1_000);
    })
    .await
    .unwrap();
    let daemon = migrated(daemon, &root).await;
    let dir = root.parent().unwrap();
    let repo = root.to_str().unwrap();

    let export = json(
        &daemon,
        dir,
        &["repo", "export", "plain.git", "--repo", repo],
    )
    .await;
    assert_eq!(
        why(&export, "refs/heads/dot"),
        Some("not_asked"),
        "{export}"
    );

    for (bookmark, said) in [
        ("dot", "\"d/git~1\" is a name git reads as `.git`"),
        ("old", "its author time is before 1970"),
    ] {
        let args = [
            "repo",
            "export",
            "bad.git",
            "--bookmark",
            bookmark,
            "--repo",
            repo,
        ];
        let error = refused(&daemon, dir, &args).await;
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(said), "{bookmark}: {error}");
        // The commit, by its id here.
        let shown = json(&daemon, &root, &["-o", "json", "show", bookmark]).await;
        let commit = shown["commit_id"].as_str().unwrap();
        assert!(message.contains(commit), "{commit}: {message}");
        assert!(
            error["hint"]
                .as_str()
                .unwrap()
                .contains("Leave that branch out"),
            "{error}"
        );
        assert!(!dir.join("bad.git").exists());
    }

    // The same commit, once a git remote has it, is history and goes out as it is.
    std::fs::write(
        root.join(".jj/repo/store/reef/remote.toml"),
        "name = \"x\"\nurl = \"https://127.0.0.1:1\"\nrepository = \"r\"\n",
    )
    .unwrap();
    let daemon = {
        let stopped = daemon.stop_keeping().await;
        let at = root.clone();
        tokio::task::spawn_blocking(move || {
            on_remote(&at, "dot");
        })
        .await
        .unwrap();
        stopped.start().await
    };
    let export = json(
        &daemon,
        dir,
        &["repo", "export", "pushed.git", "--repo", repo],
    )
    .await;
    assert!(names(&export).contains(&"refs/heads/dot"), "{export}");
    daemon.stop().await;
}

/// A Reef repository loaded by this process.
fn load_reef(root: &Path) -> std::sync::Arc<jj_lib::repo::ReadonlyRepo> {
    let factories = store_factories(std::sync::Arc::new(NoSources));
    let loader =
        RepoLoader::init_from_file_system(&test_settings(), &root.join(".jj/repo"), &factories)
            .unwrap();
    pollster::block_on(loader.load_at_head(None)).unwrap()
}

/// Records, as a push would, that the git remote `origin` has the bookmark `name`.
fn on_remote(root: &Path, name: &str) {
    use jj_lib::op_store::{RemoteRef, RemoteRefState};
    use jj_lib::ref_name::RemoteName;

    let repo = load_reef(root);
    let target = repo.view().get_local_bookmark(RefName::new(name)).clone();
    let mut tx = repo.start_transaction();
    let symbol = RefName::new(name).to_remote_symbol(RemoteName::new("origin"));
    let state = RemoteRefState::New;
    tx.repo_mut()
        .set_remote_bookmark(symbol, RemoteRef { target, state });
    pollster::block_on(tx.commit("pushed")).unwrap();
}

/// An object the repository does not hold is an error that names it, and no repository is
/// left with a hole.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_object_is_named() {
    let daemon = daemon().await;
    let root = git_repository(&daemon, |_| {}).await;
    let daemon = migrated(daemon, &root).await;
    let stopped = daemon.stop_keeping().await;
    let at = root.clone();
    let gone = "07".repeat(32);
    let named = gone.clone();
    tokio::task::spawn_blocking(move || {
        let repo = load_reef(&at);
        let mut tx = repo.start_transaction();
        let store = tx.repo().store().clone();
        let main = repo.view().get_local_bookmark(RefName::new("main"));
        let main = main.as_normal().unwrap().clone();
        let parent = pollster::block_on(store.get_commit_async(&main)).unwrap();
        let mut builder = MergedTreeBuilder::new(parent.tree());
        let id = FileId::try_from_hex(&named).unwrap();
        builder.set_or_remove(
            RepoPathBuf::from_internal_string("lost.txt").unwrap(),
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        let tree = pollster::block_on(builder.write_tree()).unwrap();
        let commit =
            pollster::block_on(tx.repo_mut().new_commit(vec![main], tree).write()).unwrap();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("hole"),
            RefTarget::normal(commit.id().clone()),
        );
        pollster::block_on(tx.commit("a hole")).unwrap();
    })
    .await
    .unwrap();
    let daemon = stopped.start().await;
    let dir = root.parent().unwrap();
    let args = [
        "repo",
        "export",
        "out.git",
        "--bookmark",
        "hole",
        "--repo",
        root.to_str().unwrap(),
    ];
    let error = refused(&daemon, dir, &args).await;
    assert!(
        error["message"].as_str().unwrap().contains(&gone),
        "{error}"
    );
    assert!(
        error["hint"].as_str().unwrap().contains("reef restore"),
        "{error}"
    );
    assert!(!dir.join("out.git").exists());
    daemon.stop().await;
}

/// A git-backed repository is not exported: it is told how to push, and warned off the
/// mirror commands.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_backed_repository_is_told_how_to_push() {
    let daemon = daemon().await;
    let root = git_repository(&daemon, |_| {}).await;
    let dir = root.parent().unwrap();
    let args = [
        "repo",
        "export",
        "out.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let error = refused(&daemon, dir, &args).await;
    assert_eq!(error["kind"], "unsupported", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("in git already"),
        "{error}"
    );
    let hint = error["hint"].as_str().unwrap();
    for said in [
        "git push --mirror",
        "git clone --mirror",
        "refs/jj/keep/*",
        "drafts",
    ] {
        assert!(hint.contains(said), "{said}: {hint}");
    }
    assert!(!dir.join("out.git").exists());
    // The push it names is one that works.
    let push = hint.split('`').nth(1).unwrap();
    assert!(push.ends_with("push origin main"), "{push}");
    git(&root, &["commit", "-qm", "more", "--allow-empty"]);
    let pushed = command("sh", dir).args(["-c", push]).output().unwrap();
    assert!(pushed.status.success(), "{push}: {}", stderr(&pushed));
    assert_eq!(
        git(&dir.join("origin.git"), &["rev-parse", "main"]),
        git(&root, &["rev-parse", "main"])
    );
    daemon.stop().await;
}

/// A migrated repository to export, and the directory to export into.
async fn to_export() -> (TestDaemon, PathBuf, PathBuf) {
    let daemon = daemon().await;
    let root = git_repository(&daemon, |_| {}).await;
    let daemon = migrated(daemon, &root).await;
    let dir = root.parent().unwrap().join("exports");
    std::fs::create_dir(&dir).unwrap();
    (daemon, root, dir)
}

/// `reef repo export` started and not waited for.
fn start_export(daemon: &TestDaemon, root: &Path, dir: &Path, name: &str) -> Child {
    let args = ["repo", "export", name, "--repo", root.to_str().unwrap()];
    let mut command = reef_command(daemon, dir, &args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn().unwrap()
}

/// `reached`, or a failure rather than a test that never ends.
async fn soon(what: &str, reached: impl Future<Output = ()>) {
    let waited = tokio::time::timeout(Duration::from_mins(2), reached).await;
    assert!(waited.is_ok(), "waited too long for {what}");
}

fn entries(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

async fn emptied(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !entries(dir).is_empty() {
        assert!(Instant::now() < deadline, "left: {:?}", entries(dir));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The repository's other work goes on while an export is part way, a second one is refused,
/// and a caller that goes away ends the run with nothing left.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_export_leaves_nothing_and_blocks_no_work() {
    let (daemon, root, dir) = to_export().await;
    let held = hold_exports(ExportStep::Writing);
    let mut export = start_export(&daemon, &root, &dir, "out.git");
    soon("the export to be held", export_reached()).await;
    assert_eq!(entries(&dir).len(), 1, "{:?}", entries(&dir));
    assert!(entries(&dir)[0].starts_with("reef-export-unfinished"));

    // Reads and writes of the repository, its thread's among them.
    json(&daemon, &root, &["log"]).await;
    let workspace = change(&daemon, &root, "main", "meanwhile.txt").await;
    json(&daemon, &workspace, &["-o", "json", "propose"]).await;
    let landed = json(
        &daemon,
        &workspace,
        &["-o", "json", "land", "--wait", "60s"],
    )
    .await;
    assert_eq!(landed["outcome"], "landed", "{landed}");
    let args = [
        "repo",
        "export",
        "second.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let error = refused(&daemon, &dir, &args).await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("maintenance in progress (an export)"),
        "{error}"
    );

    export.kill().unwrap();
    export.wait().unwrap();
    soon("the daemon to cancel", export_cancelled()).await;
    drop(held);
    emptied(&dir).await;
    // And the daemon exports again.
    let args = [
        "repo",
        "export",
        "again.git",
        "--repo",
        root.to_str().unwrap(),
    ];
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = reef(&daemon, &dir, &args).await;
        if output.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(entries(&dir), ["again.git"]);
    daemon.stop().await;
}

/// A daemon that stops in the middle, here as the export reads back, leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_stop_leaves_no_export() {
    let (daemon, root, dir) = to_export().await;
    let held = hold_exports(ExportStep::ReadingBack);
    let export = start_export(&daemon, &root, &dir, "out.git");
    soon("the export to be held", export_reached()).await;
    daemon.handle.shutdown();
    soon("the daemon to cancel", export_cancelled()).await;
    drop(held);
    let output = tokio::task::spawn_blocking(move || export.wait_with_output().unwrap())
        .await
        .unwrap();
    daemon.stop().await;
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        said.contains("the daemon is stopping"),
        "{said} {}",
        stderr(&output)
    );
    assert_eq!(entries(&dir), Vec::<String>::new());
}
