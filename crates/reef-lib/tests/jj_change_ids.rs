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

/// Writes the branch as a file: a ref update through gix writes a reflog,
/// which needs a git identity the machine may not have.
fn point(root: &Path, branch: &str, commit: &str) {
    std::fs::write(
        root.join(".git/refs/heads").join(branch),
        format!("{commit}\n"),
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
    /// The header lines between the committer and the message.
    header: &'static str,
    /// The commit id and the change id.
    sha1: [&'static str; 2],
    sha256: [&'static str; 2],
}

// The ids were computed from ADR 0130's text by a script that shares no code
// with jj. A failure here means the rule changed: see the ADR before editing
// a value.
const VECTORS: [Vector; 8] = [
    Vector {
        branch: "none",
        header: "",
        sha1: [
            "7379d04bbd25aea9fbb15f83e4ae9013d1099666",
            "tttqqzronrzqsuxsnykprmmkqusupvom",
        ],
        sha256: [
            "f570f518454d1cbcf6eeb66e4cc8ed14900f28d02c0b750a39ff139ba1116a66",
            "ttutrrrumqnrkkqnuzplmzwvzoyvkzzq",
        ],
    },
    Vector {
        branch: "lower-case",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\n",
        sha1: [
            "158eebcfabaf7a18a6e2d2a97771b6ca646ef594",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
        sha256: [
            "f9ce31d381fd7e4972e57a95a70122a60175a2a7baf2e6c26bcee2ec7d61f7b8",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
    },
    Vector {
        branch: "upper-case",
        header: "change-id MZVWUTVLKQWYRLKMNZQPSVTUXOPLKMNW\n",
        sha1: [
            "b519058a5159aab0da52ed76afdcae4f312f235e",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
        sha256: [
            "da157800724b40e92107f5dda5c8759d1875d12d91830c52b494826ead5da7cd",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
    },
    Vector {
        branch: "thirty-letters",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkm\n",
        sha1: [
            "461ecee07b1c3792886a0051f7788a40f7926db4",
            "xmotvqlkzxuyyllkrpzzutyyvqlnwrml",
        ],
        sha256: [
            "74c340c863367b7d7be68feee5b720960bb79bcf6010d24447c8f813bf490527",
            "lvpzqxkmnrykywlxxxvozrztkwmqlmmz",
        ],
    },
    Vector {
        branch: "letter-outside",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmna\n",
        sha1: [
            "8896c541dc7a9a3e64067a83519651faf5be8e67",
            "ltsysmpkukrptqrpnyultzxtsnuqulwo",
        ],
        sha256: [
            "171b21782b43a664bf488ba018a60f0a04183b0160902893965ef8521e800eb2",
            "vmszzysrvpyksptqnqyvzqztrzmnyrxz",
        ],
    },
    Vector {
        branch: "two-valid",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\nchange-id zyxwvutsrqponmlkklmnopqrstuvwxyz\n",
        sha1: [
            "9891128a540729efe2fc19dd730ce5c2b0f633a0",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
        sha256: [
            "b9d025c1c9afaf8fce5eb0784e804c1883e114a22581a6300363597fa4d60f67",
            "mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw",
        ],
    },
    Vector {
        branch: "invalid-first",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkm\nchange-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\n",
        sha1: [
            "310b8fef810f3717c600306dc0672f2b5a782847",
            "lxyvylupmvkvltzwotznzztwlrlnkzry",
        ],
        sha256: [
            "ef6e54ba6b64440125a9b0738370112059d84bcb99f0509bda252c1e640eb821",
            "rvymszxtsrwvpvuomqzpzkqqmwmxyoqp",
        ],
    },
    Vector {
        branch: "folded",
        header: "change-id mzvwutvlkqwyrlkmnzqpsvtuxoplkmnw\n mnop\n",
        sha1: [
            "357b1b532051e543fca95a63e5f5f1e58dbe60d9",
            "qoztsmoypsrkpkpsntupquwknxpsrpzv",
        ],
        sha256: [
            "b8be4240117184467d9478fa0e12341860848260f06381e67d0e16712b5d2dc0",
            "zwovopmvrltrszoltsryntzkztvyxyzt",
        ],
    },
];

async fn check_vectors(object_hash: gix::hash::Kind) {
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
    let ids = |vector: &Vector| match object_hash {
        gix::hash::Kind::Sha1 => vector.sha1,
        _ => vector.sha256,
    };
    for vector in &VECTORS {
        let [commit_id, _] = ids(vector);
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
        assert_eq!(id.to_string(), commit_id, "{}", vector.branch);
        point(dir.path(), vector.branch, commit_id);
    }

    let repo = import(dir.path()).await;
    for vector in &VECTORS {
        let [commit_id, expected] = ids(vector);
        assert_eq!(
            change_id(&repo, commit_id).await,
            expected,
            "{}",
            vector.branch
        );
    }
}

#[tokio::test]
async fn sha1_commits_get_the_pinned_change_ids() {
    check_vectors(gix::hash::Kind::Sha1).await;
}

#[tokio::test]
async fn sha256_commits_get_the_pinned_change_ids() {
    check_vectors(gix::hash::Kind::Sha256).await;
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
