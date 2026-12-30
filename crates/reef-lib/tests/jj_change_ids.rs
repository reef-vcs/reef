//! The change ids a git import gives (R4.15, ADR 0130).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::Path;

use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::Workspace;
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{OpKind, OpMeta, Repo};

fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: "reef-test@example.com".into(),
    })
    .expect("settings")
}

/// A jj user's settings with `git.write-change-id-header = false`.
fn settings_without_change_id_header() -> UserSettings {
    let mut config = StackedConfig::with_defaults();
    config.add_layer(
        ConfigLayer::parse(
            ConfigSource::User,
            r#"
            user.name = "Ada"
            user.email = "ada@example.com"
            operation.hostname = ""
            operation.username = ""
            git.write-change-id-header = false
            "#,
        )
        .expect("config layer"),
    );
    UserSettings::from_config_and_home_dir(config, None).expect("settings")
}

/// What `reef init` and the daemon's ref import do with a git repository.
async fn import(root: &Path) -> Repo {
    let mut repo = Repo::init_in_git_repo(root, &settings(), None)
        .await
        .expect("init alongside git");
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import git refs"))
        .await
        .expect("import git refs");
    repo
}

/// The change id of `commit`, as `reef log` and `jj log` show it.
async fn change_id(repo: &Repo, commit: &str) -> String {
    let resolved = repo.resolve_revision(commit).await.expect("the commit");
    assert_eq!(resolved.commit_id.as_str(), commit);
    resolved.change_id.reverse_hex()
}

fn point(root: &Path, branch: &str, commit: &str) {
    gix::open(root)
        .expect("open the git repository")
        .reference(
            format!("refs/heads/{branch}"),
            gix::ObjectId::from_hex(commit.as_bytes()).expect("a commit id"),
            gix::refs::transaction::PreviousValue::Any,
            "test",
        )
        .expect("write a branch");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create a directory");
    for entry in std::fs::read_dir(from).expect("read a directory") {
        let entry = entry.expect("a directory entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy a file");
        }
    }
}

/// A directory holding `origin`'s git repository and nothing else of it.
fn git_history_of(origin: &Path) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&origin.join(".git"), &dir.path().join(".git"));
    dir
}

/// One commit written byte for byte, and the ids it must get.
struct Vector {
    branch: &'static str,
    /// A header line between the committer and the message.
    header: &'static str,
    commit_id: &'static str,
    change_id: &'static str,
}

// The ids were computed from ADR 0130's text by a script that shares no code
// with jj. A failure here means the rule changed: see the ADR before editing
// a value.
const SHA1_VECTORS: [Vector; 3] = [
    Vector {
        branch: "none",
        header: "",
        commit_id: "7379d04bbd25aea9fbb15f83e4ae9013d1099666",
        change_id: "tttqqzronrzqsuxsnykprmmkqusupvom",
    },
    Vector {
        branch: "valid",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\n",
        commit_id: "71fe8df7ca49600b377bd06ca649f1f28e16baaf",
        change_id: "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
    },
    Vector {
        branch: "malformed",
        header: "change-id not-a-change-id\n",
        commit_id: "dd6365bfe559dc95986e54c3929ca525d5b8c577",
        change_id: "llpwympopvpuwqvqnwxpstyqpqwoqpps",
    },
];

const SHA256_VECTORS: [Vector; 3] = [
    Vector {
        branch: "none",
        header: "",
        commit_id: "f570f518454d1cbcf6eeb66e4cc8ed14900f28d02c0b750a39ff139ba1116a66",
        change_id: "ttutrrrumqnrkkqnuzplmzwvzoyvkzzq",
    },
    Vector {
        branch: "valid",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\n",
        commit_id: "0600e63b86c794546f7a0e7580f6328666d27e16b833f21dc6ac48de9d3d7470",
        change_id: "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
    },
    Vector {
        branch: "malformed",
        header: "change-id not-a-change-id\n",
        commit_id: "19e8efa5ae5db5e3644dabfc40486c157e8042b4806a6c4e0cbc5aa60aed5168",
        change_id: "ytrposuztuupwmwzsxwtutzyxmvxzysl",
    },
];

async fn check_vectors(object_hash: gix::hash::Kind, vectors: &[Vector]) {
    let dir = tempfile::tempdir().unwrap();
    let git = gix::ThreadSafeRepository::init_opts(
        dir.path(),
        gix::create::Kind::WithWorktree,
        gix::create::Options {
            object_hash: Some(object_hash),
            ..Default::default()
        },
        gix::open::Options::isolated(),
    )
    .expect("git init")
    .to_thread_local();
    let tree = git
        .write_object(gix::objs::Tree::empty())
        .expect("write the tree");
    for vector in vectors {
        let body = format!(
            "tree {tree}\n\
             author Ada <ada@example.com> 1700000000 +0000\n\
             committer Ada <ada@example.com> 1700000000 +0000\n\
             {}\n{}\n",
            vector.header, vector.branch
        );
        let id =
            gix::objs::Write::write_buf(&git.objects, gix::object::Kind::Commit, body.as_bytes())
                .expect("write a commit");
        assert_eq!(id.to_string(), vector.commit_id, "{}", vector.branch);
        point(dir.path(), vector.branch, vector.commit_id);
    }

    let repo = import(dir.path()).await;
    for vector in vectors {
        assert_eq!(
            change_id(&repo, vector.commit_id).await,
            vector.change_id,
            "{}",
            vector.branch
        );
    }
}

#[tokio::test]
async fn sha1_commits_get_the_pinned_change_ids() {
    check_vectors(gix::hash::Kind::Sha1, &SHA1_VECTORS).await;
}

#[tokio::test]
async fn sha256_commits_get_the_pinned_change_ids() {
    check_vectors(gix::hash::Kind::Sha256, &SHA256_VECTORS).await;
}

/// The history holds plain git commits and one Reef made, which carries the
/// change id the first machine gave it.
#[tokio::test]
async fn two_imports_of_one_history_agree_on_every_change_id() {
    let origin = tempfile::tempdir().unwrap();
    let first = reef_testing::git::init_repo(origin.path(), &[("README", "one\n")]);
    let second = reef_testing::git::commit(
        origin.path(),
        "refs/heads/main",
        Some(&first),
        &[("README", "two\n")],
    );
    let mut repo = import(origin.path()).await;
    std::fs::write(origin.path().join("new.txt"), "from Reef\n").unwrap();
    assert!(repo.snapshot("snapshot").await.unwrap().changed);
    let reef_made = repo.resolve_revision("@").await.unwrap();
    let reef_commit = reef_made.commit_id.as_str();
    point(origin.path(), "reef-made", reef_commit);

    let (left, right) = (git_history_of(origin.path()), git_history_of(origin.path()));
    let (left, right) = (import(left.path()).await, import(right.path()).await);

    for commit in [first.as_str(), &second, reef_commit] {
        assert_eq!(
            change_id(&left, commit).await,
            change_id(&right, commit).await,
            "{commit}"
        );
    }
    assert_eq!(
        change_id(&left, reef_commit).await,
        reef_made.change_id.reverse_hex()
    );
}

/// ADR 0130's gap: without the header, the change id is only in its author's
/// jj side table, and nothing in the git history carries it.
#[tokio::test]
async fn a_commit_written_without_the_header_has_another_change_id_elsewhere() {
    let origin = tempfile::tempdir().unwrap();
    let (_workspace, repo) = Workspace::init_colocated_git(
        &settings_without_change_id_header(),
        origin.path(),
        WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    )
    .await
    .expect("init colocated git repo");
    let mut tx = repo.start_transaction();
    let written = tx
        .repo_mut()
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            repo.store().empty_merged_tree(),
        )
        .set_description("written without the header\n")
        .write()
        .await
        .expect("write a commit");
    tx.commit("write a commit").await.expect("commit");
    let commit = written.id().hex();
    point(origin.path(), "topic", &commit);

    let git = gix::open(origin.path()).unwrap();
    let object = git
        .find_commit(gix::ObjectId::from_hex(commit.as_bytes()).unwrap())
        .unwrap();
    assert!(
        object
            .decode()
            .unwrap()
            .extra_headers()
            .find("change-id")
            .is_none()
    );
    let author = Repo::open(origin.path(), &settings()).await.unwrap();
    let authored = change_id(&author, &commit).await;
    assert_eq!(authored, written.change_id().reverse_hex());

    let (left, right) = (git_history_of(origin.path()), git_history_of(origin.path()));
    let (left, right) = (import(left.path()).await, import(right.path()).await);
    let imported = change_id(&left, &commit).await;
    assert_eq!(imported, change_id(&right, &commit).await);
    assert_ne!(imported, authored);
}
