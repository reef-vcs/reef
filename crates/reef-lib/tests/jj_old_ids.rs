//! A git commit id saved before a repository was migrated to the Reef backend (R4.03 PR 9d-1,
//! ADR 0128 decision 15): what resolves it, and what only claims to.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gix::objs::Write as _;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{Repo as _, RepoLoader};
use reef_lib::jj::git_check::tree_git_ids;
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::revset::RevisionError;
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{
    NoSources, OpKind, OpMeta, Repo, Resolved, ResolvedFrom, UserSettings, store_factories,
};
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Tree, decode};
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
}

fn git_id(hex: &str) -> gix::ObjectId {
    gix::ObjectId::from_hex(hex.as_bytes()).unwrap()
}

/// A commit with a `change-id` header whose value is none.
fn bad_header_commit(root: &Path, tree: &str, parent: &str) -> String {
    let repo = gix::open(root).unwrap();
    let by = "Reef Test <reef-test@example.com> 1700000000 +0100";
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor {by}\ncommitter {by}\nchange-id not-one\n\nbad\n"
    );
    let id = repo
        .objects
        .write_buf(gix::object::Kind::Commit, body.as_bytes())
        .unwrap();
    // The ref file, not `Repository::reference`: its reflog takes the machine's git identity.
    std::fs::write(root.join(".git/refs/heads/change"), format!("{id}\n")).unwrap();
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
    let tree = raw_tree(
        &root,
        &[("100644", b"file", &edited), ("040000", b"padded", &inner)],
    );
    let change = bad_header_commit(&root, &tree, &main);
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

    /// The Reef commit `git_map` pairs `git` with.
    fn paired(&self, git: &str) -> Option<ObjectId> {
        self.cache()
            .git_map()
            .to_reef(MapKind::Commit, git_id(git).as_bytes())
            .unwrap()
    }

    /// Leaves this machine as one that holds the objects and checked none of them, as a
    /// clone would: no pair of `kinds` in `git_map`.
    fn forget(&self, kinds: &[MapKind]) {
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

    /// Adds, as a visible head, a copy of the commit `of` with `edit` applied, as a peer
    /// could send it. Its `git_origin` makes it a claim.
    async fn add_copy(&self, of: ObjectId, edit: impl FnOnce(&mut Commit<'_>)) -> ObjectId {
        let cache = self.cache();
        let bytes = cache.get(&of).unwrap().unwrap();
        let Ok(Object::Commit(mut commit)) = decode(&bytes) else {
            panic!("{} is no commit", of.hex());
        };
        edit(&mut commit);
        let mut encoding = Vec::new();
        Object::Commit(commit).encode(&mut encoding);
        let id = cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
        let factories = store_factories(Arc::new(NoSources));
        let loader =
            RepoLoader::init_from_file_system(&settings(), &self.root.join(".jj/repo"), &factories)
                .unwrap();
        let repo = loader.load_at_head(None).await.unwrap();
        let commit = repo
            .store()
            .get_commit_async(&CommitId::from_bytes(id.as_bytes()))
            .await
            .unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().add_head(&commit).await.unwrap();
        tx.commit("a peer's commit").await.unwrap();
        id
    }

    /// Stores a tree of one file that no commit of this repository has, named `name`.
    fn junk_tree(&self, name: &str) -> ObjectId {
        let cache = self.cache();
        let content = b"a file\n";
        let mut blob = Vec::new();
        Object::Blob(content).encode(&mut blob);
        let file = cache.insert(&blob, false).unwrap();
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name,
                value: EntryValue::File {
                    id: file,
                    executable: false,
                    size: content.len() as u64,
                },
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
    matches!(
        error,
        RevisionError::NotFound {
            old_id_prefix: false,
            ..
        }
    )
}

mod resolve {
    use super::*;

    #[tokio::test]
    async fn an_old_id_resolves_from_git() {
        let repo = migrated().await;
        for old in [&repo.main, &repo.change] {
            let found = repo.resolve(old).await.unwrap();
            assert_eq!(found.resolved_from, Some(ResolvedFrom::Git));
            assert_eq!(
                found.commit_id.as_str(),
                repo.paired(old).unwrap().hex(),
                "{old}"
            );
            let now = repo.resolve(found.commit_id.as_str()).await.unwrap();
            assert_eq!(now.resolved_from, None);
            assert_eq!(now.change_id, found.change_id);
        }
        // A prefix never resolves, and says why.
        for prefix in [&repo.main[..12], &repo.main[..39]] {
            let error = repo.resolve(prefix).await.unwrap_err();
            assert!(
                matches!(
                    error,
                    RevisionError::NotFound {
                        old_id_prefix: true,
                        ..
                    }
                ),
                "{error:?}"
            );
            assert!(error.to_string().contains("only in full"), "{error}");
        }
        // Only a whole revision is looked up, and a name that is no hex is no prefix.
        for other in [format!("{}-", repo.change), "no-such-bookmark".to_owned()] {
            let error = repo.resolve(&other).await.unwrap_err();
            assert!(not_found(&error), "{error:?}");
        }
        let error = repo.resolve(&"0f".repeat(20)).await.unwrap_err();
        assert!(not_found(&error), "{error:?}");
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
        let found = repo.resolve(&change.hex()).await.unwrap();
        assert_eq!(found.commit_id.as_str(), change.hex());
        assert_eq!(found.resolved_from, None);
    }

    #[tokio::test]
    async fn a_claim_that_passes_is_checked_and_recorded() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let change = repo.paired(&repo.change).unwrap();
        repo.forget(&[
            MapKind::Commit,
            MapKind::Tree,
            MapKind::File,
            MapKind::Symlink,
        ]);
        repo.claim(&repo.main, main);
        repo.claim(&repo.change, change);
        // `change`'s origin has a header that is no change id, and `main`'s none.
        for (old, reef) in [(&repo.change, change), (&repo.main, main)] {
            assert_eq!(repo.paired(old), None);
            let found = repo.resolve(old).await.unwrap();
            assert_eq!(found.commit_id.as_str(), reef.hex());
            assert_eq!(found.resolved_from, Some(ResolvedFrom::Git));
            assert_eq!(repo.paired(old), Some(reef), "the check was not kept");
        }
    }

    #[tokio::test]
    async fn a_copied_origin_is_only_a_claim() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let change = repo.paired(&repo.change).unwrap();
        let cache = repo.cache();
        let bytes = cache.get(&main).unwrap().unwrap();
        let Ok(Object::Commit(of_main)) = decode(&bytes) else {
            panic!("no commit");
        };
        let another_tree = of_main.trees.clone();
        repo.forget(&[MapKind::Commit]);
        repo.add_copy(change, |commit| commit.trees = another_tree)
            .await;
        let error = repo.resolve(&repo.change).await.unwrap_err();
        assert!(not_found(&error), "{error:?}");
        assert_eq!(repo.paired(&repo.change), None);
    }

    /// A machine that has no record of the git commit takes ADR 0130's change id, so a
    /// commit with another one, as jj can have recorded, stays a claim there. Where it was
    /// migrated, the checked pair is what resolves.
    #[tokio::test]
    async fn a_claim_with_another_change_id_is_no_pair() {
        let repo = migrated().await;
        let change = repo.paired(&repo.change).unwrap();
        let other = repo
            .add_copy(change, |commit| commit.change_id = [7; 16])
            .await;
        assert_eq!(
            repo.resolve(&repo.change).await.unwrap().commit_id.as_str(),
            change.hex()
        );
        repo.forget(&[MapKind::Commit]);
        let error = repo.resolve(&repo.change).await.unwrap_err();
        assert!(not_found(&error), "{error:?}");
        repo.cache()
            .git_map()
            .record_checked(MapKind::Commit, git_id(&repo.change).as_bytes(), &other)
            .unwrap();
        assert_eq!(
            repo.resolve(&repo.change).await.unwrap().commit_id.as_str(),
            other.hex()
        );
    }

    #[tokio::test]
    async fn a_near_copy_does_not_displace_the_pairing() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        // The check does not cover predecessors, so this copy passes it too. One whose id
        // sorts first would be checked first, were it not for `main`'s bookmark.
        let mut n = 0u8;
        let copy = loop {
            n += 1;
            let other = ObjectId::of(&[n]);
            let copy = repo
                .add_copy(main, |commit| commit.predecessors = vec![other])
                .await;
            if copy.as_bytes() < main.as_bytes() {
                break copy;
            }
        };
        let found = repo.resolve(&repo.main).await.unwrap();
        assert_eq!(found.commit_id.as_str(), main.hex(), "the checked pair");

        repo.forget(&[MapKind::Commit]);
        repo.claim(&repo.main, main);
        let claims = repo
            .cache()
            .git_map()
            .claims(MapKind::Commit, git_id(&repo.main).as_bytes())
            .unwrap();
        assert!(
            claims.contains(&copy) && claims.contains(&main),
            "{claims:?}"
        );
        let found = repo.resolve(&repo.main).await.unwrap();
        assert_eq!(found.commit_id.as_str(), main.hex(), "trunk's is first");
        assert_eq!(repo.paired(&repo.main), Some(main));
    }

    #[tokio::test]
    async fn checks_one_snapshot_at_most() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        repo.forget(&[MapKind::Commit, MapKind::Tree]);
        // Two claims that say what `main`'s origin says, on trees that are not its tree.
        let junk = [repo.junk_tree("one"), repo.junk_tree("two")];
        for tree in junk {
            repo.add_copy(main, |commit| commit.trees = vec![tree])
                .await;
        }
        let computed = || junk.map(|tree| repo.git_ids_of_tree(tree));
        repo.resolve(&repo.main).await.unwrap_err();
        assert_eq!(computed().iter().sum::<usize>(), 1, "{:?}", computed());
        repo.resolve(&repo.main).await.unwrap_err();
        assert_eq!(computed(), [1, 1], "the next call goes on");

        // The commit itself is on a bookmark, so no copy stands before it.
        repo.claim(&repo.main, main);
        let found = repo.resolve(&repo.main).await.unwrap();
        assert_eq!(found.commit_id.as_str(), main.hex());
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
        let checked = tree_git_ids(&head, &tree).await.unwrap();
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
        assert_eq!(tree_git_ids(&head, &tree).await.unwrap(), checked);
        assert_eq!(repo.git_ids_of_tree(reef), 1, "the pair was not kept");
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        CommitId::try_from_hex(hex).unwrap().to_bytes()
    }
}
