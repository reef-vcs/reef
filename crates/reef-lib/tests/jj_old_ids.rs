//! A git commit id saved before a repository was migrated to the Reef backend (R4.03 PR 9d-1,
//! ADR 0128 decision 15): what resolves it, and what only claims to.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::objs::Write as _;
use jj_lib::backend::{BackendError, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{Repo as _, RepoLoader};
use reef_lib::jj::git_check::{checked_commit, checked_tree, tree_git_ids};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::revert;
use reef_lib::jj::revset::{OldId, RESOLVED_FROM_GIT, RevisionError};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{NoSources, OpKind, OpMeta, Repo, Resolved, UserSettings, store_factories};
use reef_objects::{Entry, EntryValue, Object, ObjectId, Tree, decode};
use reef_pack::{MapKind, ObjectCache};
use reef_testing::git::{blob, commit_tree, raw_tree};

fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: "reef-test@example.com".into(),
    })
    .unwrap()
}

/// A repository migrated from git: `main`, and `change` on a branch, neither commit with a
/// `change-id` header of jj's. The tree holds what git's id is hardest to give back for: a
/// padded directory mode, a symlink and an executable.
struct Migrated {
    _dir: tempfile::TempDir,
    root: PathBuf,
    main: String,
    change: String,
    /// A conflicted commit as jj writes one to git: its `tree` is what git shows, here
    /// `main`'s, and its conflict is in the `jj:trees` header.
    conflict: String,
}

fn git_id(hex: &str) -> gix::ObjectId {
    gix::ObjectId::from_hex(hex.as_bytes()).unwrap()
}

/// A commit on `refs/heads/{branch}` with `header` after its committer line.
fn headered_commit(root: &Path, branch: &str, tree: &str, parent: &str, header: &str) -> String {
    let repo = gix::open(root).unwrap();
    let by = "Reef Test <reef-test@example.com> 1700000000 +0100";
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor {by}\ncommitter {by}\n{header}\n\n{branch}\n"
    );
    let id = repo
        .objects
        .write_buf(gix::object::Kind::Commit, body.as_bytes())
        .unwrap();
    // The ref file, not `Repository::reference`: its reflog takes the machine's git identity.
    std::fs::write(root.join(".git/refs/heads").join(branch), format!("{id}\n")).unwrap();
    id.to_string()
}

async fn migrated() -> Migrated {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    gix::init(&root).unwrap();
    std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let file = blob(&root, b"a file\n");
    let target = blob(&root, b"file");
    let inner = raw_tree(&root, &[("100755", b"run", &file)]);
    let tree = raw_tree(
        &root,
        &[
            ("100644", b"file", &file),
            ("120000", b"link", &target),
            ("040000", b"padded", &inner),
        ],
    );
    let main = commit_tree(&root, "refs/heads/main", &tree, None);
    let edited = blob(&root, b"edited\n");
    let shown = tree;
    let tree = raw_tree(
        &root,
        &[("100644", b"file", &edited), ("040000", b"padded", &inner)],
    );
    // A `change-id` header whose value is none.
    let change = headered_commit(&root, "change", &tree, &main, "change-id not-one");
    let terms = format!("jj:trees {tree} {shown} {inner}");
    let conflict = headered_commit(&root, "conflict", &shown, &main, &terms);
    let mut repo = Repo::init_in_git_repo(&root, &settings(), None)
        .await
        .unwrap();
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import"))
        .await
        .unwrap();
    let cancel = AtomicBool::new(false);
    let options = MigrateOptions {
        min_free_bytes: 0,
        cancel: &cancel,
    };
    migrate(&root, &settings(), options, &mut |_| {})
        .await
        .unwrap();
    std::fs::rename(root.join(".jj/repo"), root.join(".jj/repo.git-backend")).unwrap();
    std::fs::rename(root.join(STAGING_DIR), root.join(".jj/repo")).unwrap();
    Migrated {
        _dir: dir,
        root,
        main,
        change,
        conflict,
    }
}

impl Migrated {
    fn store(&self) -> PathBuf {
        self.root.join(".jj/repo/store/reef")
    }

    fn cache(&self) -> ObjectCache {
        ObjectCache::open(&self.store()).unwrap()
    }

    async fn resolve(&self, revision: &str) -> Result<Resolved, RevisionError> {
        Repo::open(&self.root, &settings())
            .await
            .unwrap()
            .resolve_revision(revision)
            .await
    }

    async fn head(&self) -> Arc<reef_lib::jj::ReadonlyRepo> {
        let factories = store_factories(Arc::new(NoSources));
        let loader =
            RepoLoader::init_from_file_system(&settings(), &self.root.join(".jj/repo"), &factories)
                .unwrap();
        loader.load_at_head(None).await.unwrap()
    }

    /// [`Migrated::resolve`], and whether it was through an old id.
    async fn resolve_noting(&self, revision: &str) -> (Resolved, bool) {
        let old = Arc::new(AtomicBool::new(false));
        let found = RESOLVED_FROM_GIT
            .scope(Arc::clone(&old), self.resolve(revision))
            .await
            .unwrap();
        (found, old.load(Ordering::Relaxed))
    }

    /// The Reef commit `git_map` pairs `git` with.
    fn paired(&self, git: &str) -> Option<ObjectId> {
        self.cache()
            .git_map()
            .to_reef(MapKind::Commit, git_id(git).as_bytes())
            .unwrap()
    }

    /// Leaves this machine as one that holds the objects and checked none of them, as a
    /// clone would: no pair of `kinds` in `git_map`, and no migrator's record.
    fn forget(&self, kinds: &[MapKind]) {
        std::fs::remove_file(self.store().join("migration.sqlite3")).ok();
        self.unpair(kinds);
    }

    /// Takes the pairs of `kinds` out of `git_map`, and keeps the record.
    fn unpair(&self, kinds: &[MapKind]) {
        let conn = rusqlite::Connection::open(self.store().join("index.sqlite3")).unwrap();
        for kind in kinds {
            conn.execute("DELETE FROM git_map WHERE kind = ?1", [*kind as u8])
                .unwrap();
        }
    }

    fn claim(&self, git: &str, reef: ObjectId) {
        self.cache()
            .git_map()
            .record_claim(MapKind::Commit, git_id(git).as_bytes(), &reef)
            .unwrap();
    }

    /// The one tree of the commit `id`.
    fn tree_of(&self, id: ObjectId) -> ObjectId {
        let bytes = self.cache().get(&id).unwrap().unwrap();
        let Ok(Object::Commit(commit)) = decode(&bytes) else {
            panic!("{} is no commit", id.hex());
        };
        commit.trees[0]
    }

    /// Stores a tree whose one entry, `name`, is `value`.
    fn tree_with(&self, name: &str, value: EntryValue<'_>) -> ObjectId {
        let cache = self.cache();
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name,
                value,
                git_mode: None,
            }],
        })
        .encode(&mut encoding);
        let id = cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
        id
    }

    fn git_ids_of_tree(&self, tree: ObjectId) -> usize {
        self.cache()
            .git_map()
            .to_git(MapKind::Tree, &tree)
            .unwrap()
            .len()
    }
}

fn not_found(error: &RevisionError) -> bool {
    matches!(error, RevisionError::NotFound { old: None, .. })
}

mod resolve {
    use super::*;

    #[tokio::test]
    async fn an_old_id_resolves_from_git() {
        let repo = migrated().await;
        for old in [&repo.main, &repo.change] {
            let (found, from_git) = repo.resolve_noting(old).await;
            assert!(from_git);
            assert_eq!(
                found.commit_id.as_str(),
                repo.paired(old).unwrap().hex(),
                "{old}"
            );
            let (now, from_git) = repo.resolve_noting(found.commit_id.as_str()).await;
            assert!(!from_git);
            assert_eq!(now.change_id, found.change_id);
        }
        // A prefix never resolves, and says why.
        for prefix in [&repo.main[..12], &repo.main[..39]] {
            let error = repo.resolve(prefix).await.unwrap_err();
            assert!(
                matches!(
                    error,
                    RevisionError::NotFound {
                        old: Some(OldId::Partial),
                        ..
                    }
                ),
                "{error:?}"
            );
            assert!(error.to_string().contains("only in full"), "{error}");
        }
        // A name that is no hex is no prefix.
        let error = repo.resolve("no-such-bookmark").await.unwrap_err();
        assert!(not_found(&error), "{error:?}");
        // One as long as a git id cannot be told from an old id with no pair.
        let error = repo.resolve(&"0f".repeat(20)).await.unwrap_err();
        assert!(
            matches!(
                error,
                RevisionError::NotFound {
                    old: Some(OldId::Unpaired),
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_current_id_wins_over_an_old_one() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let change = repo.paired(&repo.change).unwrap();
        // As an old SHA-256 id can be: the same 64 digits as a commit's id here.
        repo.cache()
            .git_map()
            .record_checked(MapKind::Commit, change.as_bytes(), &main)
            .unwrap();
        let (found, from_git) = repo.resolve_noting(&change.hex()).await;
        assert_eq!(found.commit_id.as_str(), change.hex());
        assert!(!from_git);
    }

    /// A machine that has the objects and checked none of them, as a clone would: a claim
    /// that says nothing false still resolves nothing.
    #[tokio::test]
    async fn no_claim_resolves_an_old_id() {
        let repo = migrated().await;
        let change = repo.paired(&repo.change).unwrap();
        let main = repo.paired(&repo.main).unwrap().hex();
        repo.forget(&[
            MapKind::Commit,
            MapKind::Tree,
            MapKind::File,
            MapKind::Symlink,
        ]);
        repo.claim(&repo.change, change);
        let old = &repo.change;
        for revision in [old.clone(), old.to_uppercase(), format!("{old}-")] {
            let error = repo.resolve(&revision).await.unwrap_err().to_string();
            assert!(error.contains("before the repository moved"), "{error}");
            assert!(error.contains("change id"), "{error}");
            assert!(!error.contains(&change.hex()), "{error}");
        }
        // Also for a write that takes commit ids and no other revision.
        let head = repo.head().await;
        let reverted = revert::plan(&head, "main", &main, std::slice::from_ref(old), None).await;
        let error = reverted.unwrap_err().to_string();
        assert!(error.contains("change id"), "{error}");
        assert_eq!(repo.paired(old), None);
    }

    /// A conflicted commit is no pair, so its old id names no commit where it was migrated
    /// either.
    #[tokio::test]
    async fn a_conflicted_commits_old_id_names_no_commit() {
        let repo = migrated().await;
        let error = repo.resolve(&repo.conflict).await.unwrap_err().to_string();
        assert!(error.contains("change id"), "{error}");
    }

    /// Only an id as long as this repository's git ids looks like one of them.
    #[tokio::test]
    async fn an_unknown_reef_id_is_no_old_id() {
        let repo = migrated().await;
        let error = repo.resolve(&"0f".repeat(32)).await.unwrap_err();
        assert!(not_found(&error), "{error:?}");
    }

    #[tokio::test]
    async fn a_tree_git_cannot_encode_has_no_git_id() {
        let repo = migrated().await;
        // A submodule named by a SHA-256 id in a SHA-1 repository.
        let bad = repo.tree_with("sub", EntryValue::GitSubmodule(&[3; 32]));
        let head = repo.head().await;
        let ids = tree_git_ids(&head, &bad.hex(), &["0f".repeat(20)])
            .await
            .unwrap();
        assert_eq!(ids, Vec::<String>::new());
    }

    /// A tree with a missing object may be the one evidence names, so it is not passed over.
    #[tokio::test]
    async fn a_tree_with_a_missing_object_is_an_error() {
        let repo = migrated().await;
        let missing = ObjectId::from_bytes(&[7; 32]).unwrap();
        let tree = repo.tree_with(
            "gone",
            EntryValue::File {
                id: missing,
                executable: false,
                size: 1,
            },
        );
        let head = repo.head().await;
        let found = tree_git_ids(&head, &tree.hex(), &["0f".repeat(20)]).await;
        let error = found.unwrap_err();
        assert!(
            matches!(&error, BackendError::ObjectNotFound { hash, .. } if *hash == missing.hex()),
            "{error:?}"
        );
        assert_eq!(repo.git_ids_of_tree(tree), 0);
    }

    /// Two Reef trees can have one git id, as when one gives a file another size (S-441).
    /// `git_map` pairs one of them, and the other is still that git tree.
    #[tokio::test]
    async fn an_id_another_tree_holds_is_still_given() {
        let repo = migrated().await;
        let tree = repo.tree_of(repo.paired(&repo.main).unwrap());
        let cache = repo.cache();
        let map = cache.git_map();
        let git = map.to_git(MapKind::Tree, &tree).unwrap().remove(0);
        let bytes = cache.get(&tree).unwrap().unwrap();
        let Ok(Object::Tree(mut twin)) = decode(&bytes) else {
            panic!("no tree");
        };
        for entry in &mut twin.entries {
            if let EntryValue::File { size, .. } = &mut entry.value {
                *size += 1;
            }
        }
        let mut encoding = Vec::new();
        Object::Tree(twin).encode(&mut encoding);
        let twin = cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
        repo.unpair(&[MapKind::Tree]);
        map.record_checked(MapKind::Tree, &git, &twin).unwrap();
        cache.flush().unwrap();
        assert_eq!(map.to_reef(MapKind::Tree, &git).unwrap(), Some(twin));
        assert_eq!(repo.git_ids_of_tree(tree), 0);
        let head = repo.head().await;
        let ids = tree_git_ids(&head, &tree.hex(), &["0f".repeat(20)])
            .await
            .unwrap();
        assert_eq!(ids.len(), 1, "{ids:?}");
    }

    #[tokio::test]
    async fn an_uppercase_id_resolves_as_it_did_in_git() {
        let repo = migrated().await;
        let found = repo.resolve(&repo.change.to_uppercase()).await.unwrap();
        assert_eq!(
            found.commit_id.as_str(),
            repo.paired(&repo.change).unwrap().hex()
        );
    }

    #[tokio::test]
    async fn an_old_id_inside_a_revset_says_what_became_of_it() {
        let repo = migrated().await;
        let now = repo.paired(&repo.change).unwrap().hex();
        let old = &repo.change;
        for revset in [
            format!("{old}-"),
            format!("ancestors({old})"),
            format!("({old}) | main"),
            format!("{old}..main"),
            format!("{}-", old.to_uppercase()),
        ] {
            let error = repo.resolve(&revset).await.unwrap_err().to_string();
            assert!(error.contains("before the repository moved"), "{error}");
            assert!(error.contains(&now), "{error}");
        }
        let error = repo.resolve(&format!("{}-", &old[..12])).await.unwrap_err();
        assert!(error.to_string().contains("only in full"), "{error}");
    }

    /// What grants reads `git_map` alone, also where the claim would pass.
    #[tokio::test]
    async fn a_claim_grants_nothing() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let tree = repo.tree_of(main);
        let git_tree = repo
            .cache()
            .git_map()
            .to_git(MapKind::Tree, &tree)
            .unwrap()
            .remove(0);
        let git_tree_hex = gix::ObjectId::try_from(git_tree.as_slice())
            .unwrap()
            .to_string();
        repo.forget(&[MapKind::Commit, MapKind::Tree]);
        repo.claim(&repo.main, main);
        repo.cache()
            .git_map()
            .record_claim(MapKind::Tree, &git_tree, &tree)
            .unwrap();
        let head = repo.head().await;
        assert_eq!(checked_commit(&head, &repo.main).unwrap(), None);
        assert_eq!(checked_tree(&head, &git_tree_hex).unwrap(), None);
    }

    /// Decision 16: a machine without a tree's row computes it before it counts evidence.
    #[tokio::test]
    async fn an_unpaired_tree_is_computed_when_asked() {
        let repo = migrated().await;
        let factories = store_factories(Arc::new(NoSources));
        let loader =
            RepoLoader::init_from_file_system(&settings(), &repo.root.join(".jj/repo"), &factories)
                .unwrap();
        let head = loader.load_at_head(None).await.unwrap();
        let commit = CommitId::from_bytes(repo.paired(&repo.main).unwrap().as_bytes());
        let tree = head.store().get_commit_async(&commit).await.unwrap();
        let tree = tree.tree_ids().as_resolved().unwrap().hex();
        let unpaired = ["0f".repeat(20)];
        let checked = tree_git_ids(&head, &tree, &unpaired).await.unwrap();
        assert_eq!(checked.len(), 1, "{checked:?}");

        // Another repository's pair is left, to say which hash git uses here.
        let reef = ObjectId::from_bytes(&hex_bytes(&tree)).unwrap();
        let conn = rusqlite::Connection::open(repo.store().join("index.sqlite3")).unwrap();
        conn.execute(
            "DELETE FROM git_map WHERE kind != 5 AND reef_id = ?1",
            [reef.as_bytes().as_slice()],
        )
        .unwrap();
        drop(conn);
        assert_eq!(repo.git_ids_of_tree(reef), 0);
        // Nothing to compare it with, so nothing is computed.
        let unasked = tree_git_ids(&head, &tree, &[]).await.unwrap();
        assert_eq!(unasked, Vec::<String>::new());
        assert_eq!(repo.git_ids_of_tree(reef), 0);
        assert_eq!(
            tree_git_ids(&head, &tree, &unpaired).await.unwrap(),
            checked
        );
        assert_eq!(repo.git_ids_of_tree(reef), 1, "the pair was not kept");
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        CommitId::try_from_hex(hex).unwrap().to_bytes()
    }
}
