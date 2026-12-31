//! A git commit id saved before a repository was migrated to the Reef backend (R4.03 PR 9d-1,
//! ADR 0128 decision 15): what resolves it, and what only claims to.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::objs::Write as _;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{Repo as _, RepoLoader};
use reef_lib::jj::git_check::{checked_commit, checked_tree, tree_git_ids};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::revset::{
    OldId, RESOLVED_FROM_GIT, RevisionError, RevsetScope, resolve_revision_within,
};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{
    CheckLimit, NoSources, OpKind, OpMeta, Repo, Resolved, UserSettings, store_factories,
};
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Tree, decode};
use reef_pack::{Converted, MapKind, MigrationRecord, ObjectCache};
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

    /// Takes away the claim that `reef` is some git commit.
    fn drop_claim(&self, reef: ObjectId) {
        let conn = rusqlite::Connection::open(self.store().join("index.sqlite3")).unwrap();
        conn.execute(
            "DELETE FROM git_claims WHERE reef_id = ?1",
            [reef.as_bytes().as_slice()],
        )
        .unwrap();
    }

    fn commit(&self, id: ObjectId, read: impl FnOnce(&Commit<'_>)) {
        let bytes = self.cache().get(&id).unwrap().unwrap();
        let Ok(Object::Commit(commit)) = decode(&bytes) else {
            panic!("{} is no commit", id.hex());
        };
        read(&commit);
    }

    /// The one tree of the commit `id`.
    fn tree_of(&self, id: ObjectId) -> ObjectId {
        let mut tree = None;
        self.commit(id, |commit| tree = Some(commit.trees[0]));
        tree.unwrap()
    }

    async fn bookmark(&self, name: &str, at: ObjectId) {
        let factories = store_factories(Arc::new(NoSources));
        let loader =
            RepoLoader::init_from_file_system(&settings(), &self.root.join(".jj/repo"), &factories)
                .unwrap();
        let repo = loader.load_at_head(None).await.unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(name),
            RefTarget::normal(CommitId::from_bytes(at.as_bytes())),
        );
        tx.commit("a bookmark").await.unwrap();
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

    /// Stores a tree git cannot encode here: a submodule named by a SHA-256 id in a SHA-1
    /// repository.
    fn unencodable_tree(&self) -> ObjectId {
        let cache = self.cache();
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name: "sub",
                value: EntryValue::GitSubmodule(&[3; 32]),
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
        let (found, from_git) = repo.resolve_noting(&change.hex()).await;
        assert_eq!(found.commit_id.as_str(), change.hex());
        assert!(!from_git);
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
            let (found, from_git) = repo.resolve_noting(old).await;
            assert_eq!(found.commit_id.as_str(), reef.hex());
            assert!(from_git);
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

    #[tokio::test]
    async fn a_conflicted_commits_old_id_is_no_peers_commit() {
        let repo = migrated().await;
        let real = repo
            .cache()
            .git_map()
            .claims(MapKind::Commit, git_id(&repo.conflict).as_bytes())
            .unwrap()[0];
        // The peer's copy: the same origin, on an unconflicted commit of the shown tree.
        let shown = repo.tree_of(repo.paired(&repo.main).unwrap());
        let copy = repo
            .add_copy(real, |commit| {
                commit.trees = vec![shown];
                commit.labels.clear();
            })
            .await;
        repo.forget(&[MapKind::Commit]);
        repo.claim(&repo.conflict, copy);
        let found = repo.resolve(&repo.conflict).await;
        assert!(found.is_err(), "{found:?}");
        assert_eq!(repo.paired(&repo.conflict), None);
    }

    /// jj kept older conflicts in a table of its own, so the origin does not say. The
    /// migrator's record does: it names the object the id was converted to.
    #[tokio::test]
    async fn the_record_naming_another_object_refuses_a_claim() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let change = repo.paired(&repo.change).unwrap();
        repo.unpair(&[MapKind::Commit]);
        repo.claim(&repo.main, main);
        let record = MigrationRecord::open(&repo.store()).unwrap();
        let git = git_id(&repo.main);
        let row = record
            .get(MapKind::Commit, git.as_bytes())
            .unwrap()
            .unwrap();
        record
            .put(&[Converted {
                reef_id: change,
                checked: false,
                ..row.clone()
            }])
            .unwrap();
        let found = repo.resolve(&repo.main).await;
        assert!(found.is_err(), "{found:?}");
        // The record never grants: naming the claim's object only lets the check run.
        record.put(&[row]).unwrap();
        repo.resolve(&repo.main).await.unwrap();
    }

    /// A parent's `git_origin` is as easy to copy as the commit's, so its tree is checked
    /// too: the commit's own diff is made against it.
    #[tokio::test]
    async fn a_copy_on_a_parent_that_lies_is_no_pair() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        let change = repo.paired(&repo.change).unwrap();
        let junk = repo.junk_tree("one");
        let liar = repo
            .add_copy(main, |commit| commit.trees = vec![junk])
            .await;
        let parent = [liar];
        let copy = repo
            .add_copy(change, |commit| commit.parents = parent.to_vec())
            .await;
        repo.forget(&[MapKind::Commit]);
        repo.drop_claim(change);
        repo.claim(&repo.change, copy);
        for _ in 0..3 {
            let found = repo.resolve(&repo.change).await;
            assert!(found.is_err(), "{found:?}");
        }
        assert_eq!(repo.paired(&repo.change), None);
        repo.claim(&repo.change, change);
        let found = repo.resolve(&repo.change).await.unwrap();
        assert_eq!(found.commit_id.as_str(), change.hex());
    }

    /// The blocking claim is on a bookmark and checked before the real one.
    #[tokio::test]
    async fn a_tree_git_cannot_encode_is_passed_over() {
        let repo = migrated().await;
        let change = repo.paired(&repo.change).unwrap();
        let bad = repo.unencodable_tree();
        let mut n = 0u8;
        let blocker = loop {
            n += 1;
            let other = ObjectId::of(&[n]);
            let copy = repo
                .add_copy(change, |commit| {
                    commit.trees = vec![bad];
                    commit.predecessors = vec![other];
                })
                .await;
            if copy.as_bytes() < change.as_bytes() {
                break copy;
            }
        };
        repo.bookmark("blocker", blocker).await;
        repo.forget(&[MapKind::Commit, MapKind::Tree]);
        repo.claim(&repo.change, change);
        let found = repo.resolve(&repo.change).await.unwrap();
        assert_eq!(found.commit_id.as_str(), change.hex());
        let remembered = repo.cache().git_map().is_unencodable(&bad, 20).unwrap();
        assert!(remembered);
    }

    /// One call hashes only so much; what it hashed is kept, so the next goes on.
    #[tokio::test]
    async fn a_snapshot_over_the_limit_takes_more_calls() {
        let repo = migrated().await;
        let change = repo.paired(&repo.change).unwrap();
        repo.forget(&[
            MapKind::Commit,
            MapKind::Tree,
            MapKind::File,
            MapKind::Symlink,
        ]);
        repo.claim(&repo.change, change);
        let head = repo.head().await;
        let scope = RevsetScope {
            workspace: None,
            user_email: "reef-test@example.com",
            root: &repo.root,
        };
        let limit = CheckLimit {
            files: 1,
            ..CheckLimit::default()
        };
        let mut calls = 0;
        let found = loop {
            calls += 1;
            assert!(calls < 10, "no call got further");
            match resolve_revision_within(&head, &repo.change, &scope, limit).await {
                Ok(found) => break found,
                Err(RevisionError::CheckLimit { .. }) => {}
                Err(error) => panic!("{error}"),
            }
        };
        assert_eq!(found.commit_id.as_str(), change.hex());
        assert!(calls > 1);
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

    #[tokio::test]
    async fn a_claim_for_another_id_is_no_pair() {
        let repo = migrated().await;
        let main = repo.paired(&repo.main).unwrap();
        // ADR 0130 derives a change id from the last 16 bytes of the git id, so this one
        // has `main`'s, and only the origin's hash tells the two apart.
        let first = if repo.main.starts_with('0') { "1" } else { "0" };
        let other = format!("{first}{}", &repo.main[1..]);
        repo.claim(&other, main);
        let found = repo.resolve(&other).await;
        assert!(found.is_err(), "{found:?}");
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
