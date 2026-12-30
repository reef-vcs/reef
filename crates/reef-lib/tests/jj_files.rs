//! Files without a working copy over jj-lib (R2.04, ADR 0032): reading a
//! file and listing a directory at a commit, edits applied in order to an
//! overlay, and recorded as a rewritten commit or a new change. Each test
//! builds its repository with jj-lib transactions in its own temporary
//! directory, on both the internal git store and the Reef backend.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::sync::Arc;

use jj_lib::backend::{CommitId, CopyId, TreeId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::{RefName, WorkspaceName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::transaction::Transaction;
use reef_lib::error::{Classify as _, ErrorKind};
use reef_lib::jj::diff::{self, ChangeKind, DiffBase, DiffFormat, DiffOptions, EntryKind};
use reef_lib::jj::files::{
    self, Edit, EditAction, EditError, EditProblem, FileError, ListOptions, MAX_EDITS,
};
use reef_lib::jj::oplog::{self, ATTR_AGENT, ATTR_KIND, ATTR_WORKSPACE};
use reef_lib::jj::revset::RevsetScope;
use reef_lib::jj::rewrite::{self, RewriteError};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::undo::{Landings, UndoError};
use reef_lib::jj::{CommitIdHex, OpKind, OpMeta, Repo};
use reef_objects::{EntryValue, GitMode, Object, ObjectId};
use tempfile::TempDir;

mod common;
use common::TestBackend;

const EMAIL: &str = "reef-test@example.com";

struct Fixture {
    _dir: TempDir,
    repo: Repo,
}

impl Fixture {
    async fn new(backend: TestBackend) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("main");
        std::fs::create_dir(&root).expect("create main");
        let settings = user_settings(&Identity {
            name: "Reef Test".into(),
            email: EMAIL.into(),
        })
        .expect("settings");
        let repo = backend.init(&root, &settings).await.expect("init repo");
        Self { _dir: dir, repo }
    }

    fn head(&self) -> Arc<ReadonlyRepo> {
        self.repo.readonly()
    }

    fn tx(&self) -> Transaction {
        self.repo.head().start_transaction()
    }

    async fn commit(&mut self, mut tx: Transaction) {
        tx.repo_mut().rebase_descendants().await.unwrap();
        let repo = tx.commit("test").await.unwrap();
        self.repo.set_head(repo);
    }

    fn scope(&self) -> RevsetScope<'_> {
        RevsetScope {
            workspace: None,
            user_email: EMAIL,
            root: self.repo.workspace_root(),
        }
    }

    async fn get(&self, id: &CommitIdHex) -> Commit {
        self.head()
            .store()
            .get_commit_async(&commit_id(id))
            .await
            .unwrap()
    }

    fn wc(&self, name: &str) -> CommitId {
        self.head()
            .view()
            .get_wc_commit_id(WorkspaceName::new(name))
            .cloned()
            .unwrap()
    }

    async fn read(&self, commit: &CommitIdHex, text: &str) -> Result<files::FileRead, FileError> {
        files::read_file(&self.head(), commit, &path(text), 0, 0).await
    }

    async fn bytes(&self, commit: &CommitIdHex, text: &str) -> Vec<u8> {
        self.read(commit, text).await.unwrap().content
    }

    async fn list(
        &self,
        commit: &CommitIdHex,
        dir: &str,
        recursive: bool,
    ) -> Result<Vec<(String, EntryKind)>, FileError> {
        let options = ListOptions {
            dir: (!dir.is_empty()).then(|| path(dir)),
            recursive,
            include_directories: false,
            after: None,
            limit: 1000,
        };
        let page = files::list_files(&self.head(), commit, &options, &|| false).await?;
        assert!(!page.more);
        Ok(page
            .entries
            .into_iter()
            .map(|entry| (entry.path, entry.kind))
            .collect())
    }
}

fn path(text: &str) -> RepoPathBuf {
    RepoPathBuf::from_internal_string(text).unwrap()
}

fn hex(commit: &Commit) -> CommitIdHex {
    commit.id().hex().parse().unwrap()
}

fn commit_id(id: &CommitIdHex) -> CommitId {
    CommitId::try_from_hex(id.as_str()).unwrap()
}

fn meta() -> OpMeta {
    OpMeta::new(OpKind::Edit, "test: edit")
        .workspace("0123456789abcdef")
        .agent("tester")
}

/// One path's content in [`tree_with`].
enum Entry<'a> {
    File(&'a [u8]),
    Exec(&'a [u8]),
    Link(&'a str),
    Submodule,
}

/// `base` with `entries` written over it.
async fn tree_with(
    tx: &Transaction,
    base: MergedTree,
    entries: &[(&str, Entry<'_>)],
) -> MergedTree {
    let store = tx.repo().store();
    let mut builder = MergedTreeBuilder::new(base);
    for (text, entry) in entries {
        let path = path(text);
        let value = match entry {
            Entry::File(bytes) | Entry::Exec(bytes) => TreeValue::File {
                id: store.write_file(&path, &mut &bytes[..]).await.unwrap(),
                executable: matches!(entry, Entry::Exec(_)),
                copy_id: CopyId::placeholder(),
            },
            Entry::Link(target) => {
                TreeValue::Symlink(store.write_symlink(&path, target).await.unwrap())
            }
            Entry::Submodule => TreeValue::GitSubmodule(store.root_commit_id().clone()),
        };
        builder.set_or_remove(path, Some(value));
    }
    builder.write_tree().await.unwrap()
}

/// A new commit on `parents` (the root when empty) holding `entries`.
async fn new_commit(
    tx: &mut Transaction,
    parents: &[&Commit],
    entries: &[(&str, Entry<'_>)],
) -> Commit {
    let parent_commits: Vec<Commit> = parents.iter().map(|commit| (*commit).clone()).collect();
    let base = if parents.is_empty() {
        tx.repo().store().empty_merged_tree()
    } else {
        merge_commit_trees(tx.repo(), &parent_commits)
            .await
            .unwrap()
    };
    let tree = tree_with(tx, base, entries).await;
    let parents = if parents.is_empty() {
        vec![tx.repo().store().root_commit_id().clone()]
    } else {
        parents.iter().map(|commit| commit.id().clone()).collect()
    };
    tx.repo_mut()
        .new_commit(parents, tree)
        .write()
        .await
        .unwrap()
}

fn edit(text: &str, action: EditAction) -> Edit {
    Edit {
        path: text.into(),
        action: Some(action),
        executable: None,
    }
}

fn content(text: &str, bytes: &str) -> Edit {
    edit(text, EditAction::Content(bytes.as_bytes().to_vec()))
}

fn replace(text: &str, old: &str, new: &str, all: bool) -> Edit {
    edit(
        text,
        EditAction::Replace {
            old: old.into(),
            new: new.into(),
            all,
        },
    )
}

fn delete(text: &str) -> Edit {
    edit(text, EditAction::Delete)
}

fn copy(text: &str, from: &str) -> Edit {
    edit(text, EditAction::CopyFrom(from.into()))
}

/// The problem and index of a failed edit.
fn problem(error: EditError) -> (usize, EditProblem) {
    match error {
        EditError::Edit { index, problem, .. } => (index, problem),
        other => panic!("not an edit's problem: {other:?}"),
    }
}

/// `base`'s tree with `edits` applied, or the first edit's problem.
async fn applied(base: &Commit, edits: &[Edit]) -> Result<MergedTree, (usize, EditProblem)> {
    files::apply(&base.tree(), edits, true)
        .await
        .map(Option::unwrap)
        .map_err(problem)
}

async fn value(tree: &MergedTree, text: &str) -> Option<TreeValue> {
    tree.path_value(&path(text))
        .await
        .unwrap()
        .into_resolved()
        .unwrap()
}

async fn tree_bytes(tree: &MergedTree, text: &str) -> Vec<u8> {
    use futures::AsyncReadExt as _;
    let Some(TreeValue::File { id, .. }) = value(tree, text).await else {
        panic!("{text} is not a file");
    };
    let mut bytes = Vec::new();
    tree.store()
        .read_file(&path(text), &id)
        .await
        .unwrap()
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    bytes
}

/// A commit whose tree conflicts at `f` (a file conflict) and at `d` (a
/// file against a directory), on two parents.
async fn conflicted(fx: &mut Fixture) -> Commit {
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[("f", Entry::File(b"base\n")), ("g", Entry::File(b"g\n"))],
    )
    .await;
    let left = new_commit(
        &mut tx,
        &[&base],
        &[("f", Entry::File(b"left\n")), ("d", Entry::File(b"file\n"))],
    )
    .await;
    let right = new_commit(
        &mut tx,
        &[&base],
        &[("f", Entry::File(b"right\n")), ("d/x", Entry::File(b"x\n"))],
    )
    .await;
    let merged = new_commit(&mut tx, &[&left, &right], &[]).await;
    fx.commit(tx).await;
    assert!(merged.tree().has_conflict());
    merged
}

// 1
#[tokio::test]
async fn read_file_entries() {
    for backend in TestBackend::ALL {
        backend.announce();
        read_file_entries_on(backend).await;
    }
}

async fn read_file_entries_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let big: Vec<u8> = (0..3 * (1 << 20) + 17)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let mut tx = fx.tx();
    let commit = new_commit(
        &mut tx,
        &[],
        &[
            ("a.txt", Entry::File(b"hello\n")),
            ("run.sh", Entry::Exec(b"#!/bin/sh\n")),
            ("link", Entry::Link("a.txt")),
            ("dir/inner", Entry::File(b"inner\n")),
            ("big.bin", Entry::File(&big)),
            ("sub", Entry::Submodule),
        ],
    )
    .await;
    fx.commit(tx).await;
    let id = hex(&commit);

    let read = fx.read(&id, "a.txt").await.unwrap();
    assert_eq!(
        (read.entry.kind, read.content.as_slice(), read.size),
        (EntryKind::File, &b"hello\n"[..], 6)
    );
    assert!(read.entry.id.is_some());
    assert_eq!(
        fx.read(&id, "run.sh").await.unwrap().entry.kind,
        EntryKind::Executable
    );
    let link = fx.read(&id, "link").await.unwrap();
    assert_eq!(
        (link.entry.kind, link.content.as_slice()),
        (EntryKind::Symlink, &b"a.txt"[..])
    );

    // Paged: 1 MiB at a time until `size`; past the end is empty.
    let mut whole = Vec::new();
    loop {
        let offset = u64::try_from(whole.len()).unwrap();
        let page = files::read_file(&fx.head(), &id, &path("big.bin"), offset, 0)
            .await
            .unwrap();
        assert_eq!(page.size, u64::try_from(big.len()).unwrap());
        assert!(page.content.len() <= files::MAX_READ_BYTES);
        if page.content.is_empty() {
            break;
        }
        whole.extend(page.content);
    }
    assert_eq!(whole, big);
    let past = files::read_file(&fx.head(), &id, &path("a.txt"), 100, 3)
        .await
        .unwrap();
    assert!(past.content.is_empty() && past.size == 6);
    let range = files::read_file(&fx.head(), &id, &path("a.txt"), 1, 3)
        .await
        .unwrap();
    assert_eq!(range.content, b"ell");

    for (text, kind) in [("dir", EntryKind::Directory), ("sub", EntryKind::Submodule)] {
        let error = fx.read(&id, text).await.unwrap_err();
        assert!(
            matches!(&error, FileError::NotAFile { kind: k, .. } if *k == kind),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::Conflict);
    }
    for text in ["absent", "link/x", "a.txt/x"] {
        let error = fx.read(&id, text).await.unwrap_err();
        assert!(
            matches!(error, FileError::NotFound { .. }),
            "{text}: {error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    // Conflicts: markers for a file conflict, jj's description otherwise.
    let merged = conflicted(&mut fx).await;
    let read = fx.read(&hex(&merged), "f").await.unwrap();
    assert_eq!(read.entry.kind, EntryKind::Conflict);
    assert!(read.entry.id.is_none());
    let text = String::from_utf8(read.content).unwrap();
    assert!(
        text.contains("<<<<<<<") && text.contains("left") && text.contains("right"),
        "{text}"
    );
    let read = fx.read(&hex(&merged), "d").await.unwrap();
    assert_eq!(read.entry.kind, EntryKind::Conflict);
    assert_ne!(read.content, b"");

    // A hidden commit, by id, still reads.
    let mut tx = fx.tx();
    let old = fx.get(&id).await;
    tx.repo_mut().record_abandoned_commit(&old);
    fx.commit(tx).await;
    assert_eq!(fx.bytes(&id, "a.txt").await, b"hello\n");
}

// 2
#[tokio::test]
async fn list_files() {
    for backend in TestBackend::ALL {
        backend.announce();
        list_files_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture, every listing case")]
async fn list_files_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let commit = new_commit(
        &mut tx,
        &[],
        &[
            ("a.rs", Entry::File(b"1")),
            ("a/b", Entry::File(b"2")),
            ("a/c/d", Entry::File(b"3")),
            ("link", Entry::Link("a")),
            ("z", Entry::Exec(b"4")),
        ],
    )
    .await;
    fx.commit(tx).await;
    let id = hex(&commit);
    let names = |entries: Vec<(String, EntryKind)>| entries;
    assert_eq!(
        names(fx.list(&id, "", false).await.unwrap()),
        [
            ("a".into(), EntryKind::Directory),
            ("a.rs".into(), EntryKind::File),
            ("link".into(), EntryKind::Symlink),
            ("z".into(), EntryKind::Executable),
        ]
    );
    let recursive: Vec<String> = fx
        .list(&id, "", true)
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(recursive, ["a/b", "a/c/d", "a.rs", "link", "z"]);
    assert_eq!(
        fx.list(&id, "a", false).await.unwrap(),
        [
            ("a/b".into(), EntryKind::File),
            ("a/c".into(), EntryKind::Directory)
        ]
    );
    assert_eq!(fx.list(&id, "a", true).await.unwrap().len(), 2);
    let error = fx.list(&id, "a.rs", false).await.unwrap_err();
    assert!(
        matches!(
            error,
            FileError::NotADirectory {
                kind: EntryKind::File,
                ..
            }
        ),
        "{error:?}"
    );
    let error = fx.list(&id, "link", true).await.unwrap_err();
    assert!(
        matches!(
            error,
            FileError::NotADirectory {
                kind: EntryKind::Symlink,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(matches!(
        fx.list(&id, "nope", false).await.unwrap_err(),
        FileError::NotFound { .. }
    ));

    // Pages of 2 with a cursor concatenate to the one-shot listing.
    for recursive in [false, true] {
        let whole = fx.list(&id, "", recursive).await.unwrap();
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let options = ListOptions {
                dir: None,
                recursive,
                include_directories: false,
                after: after.clone(),
                limit: 2,
            };
            let page = files::list_files(&fx.head(), &id, &options, &|| false)
                .await
                .unwrap();
            seen.extend(
                page.entries
                    .iter()
                    .map(|entry| (entry.path.clone(), entry.kind)),
            );
            if !page.more {
                break;
            }
            after = Some(path(&page.entries.last().unwrap().path));
        }
        assert_eq!(seen, whole, "recursive {recursive}");
    }

    // In a conflicted tree, a directory differing between sides is a
    // directory; a file against a directory is a conflict.
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("dir/x", Entry::File(b"x"))]).await;
    let left = new_commit(
        &mut tx,
        &[&base],
        &[("dir/x", Entry::File(b"l")), ("both", Entry::File(b"f"))],
    )
    .await;
    let right = new_commit(
        &mut tx,
        &[&base],
        &[("dir/x", Entry::File(b"r")), ("both/y", Entry::File(b"y"))],
    )
    .await;
    let merged = new_commit(&mut tx, &[&left, &right], &[]).await;
    fx.commit(tx).await;
    let listed = fx.list(&hex(&merged), "", false).await.unwrap();
    assert_eq!(
        listed,
        [
            ("both".into(), EntryKind::Conflict),
            ("dir".into(), EntryKind::Directory)
        ]
    );
}

/// The listing `options` asks for, in pages of `options.limit`, as
/// `(path, kind, git_mode)`; and each page's length.
async fn pages(
    fx: &Fixture,
    commit: &CommitIdHex,
    mut options: ListOptions,
) -> (Vec<(String, EntryKind, String)>, Vec<usize>) {
    let mut seen = Vec::new();
    let mut lengths = Vec::new();
    loop {
        let page = files::list_files(&fx.head(), commit, &options, &|| false)
            .await
            .unwrap();
        lengths.push(page.entries.len());
        options.after = page.entries.last().map(|entry| path(&entry.path));
        seen.extend(
            page.entries
                .into_iter()
                .map(|entry| (entry.path, entry.kind, entry.git_mode)),
        );
        if !page.more {
            return (seen, lengths);
        }
    }
}

fn listing(dir: &str, recursive: bool, include_directories: bool, limit: usize) -> ListOptions {
    ListOptions {
        dir: (!dir.is_empty()).then(|| path(dir)),
        recursive,
        include_directories,
        after: None,
        limit,
    }
}

// R4.03 PR 9b: with `include_directories` a recursive listing holds every
// directory, each before what is under it; directories count in a page, and a
// page may end on any entry.
#[tokio::test]
async fn list_files_with_directories() {
    for backend in TestBackend::ALL {
        backend.announce();
        list_files_with_directories_on(backend).await;
    }
}

async fn list_files_with_directories_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[
            ("a.rs", Entry::File(b"1")),
            ("a/b", Entry::File(b"2")),
            ("a/c/d", Entry::File(b"3")),
            ("dir/x", Entry::File(b"x")),
            ("z", Entry::Exec(b"4")),
        ],
    )
    .await;
    let left = new_commit(
        &mut tx,
        &[&base],
        &[("dir/x", Entry::File(b"l")), ("both", Entry::File(b"f"))],
    )
    .await;
    let right = new_commit(
        &mut tx,
        &[&base],
        &[("dir/x", Entry::File(b"r")), ("both/y", Entry::File(b"y"))],
    )
    .await;
    let merged = new_commit(&mut tx, &[&left, &right], &[]).await;
    fx.commit(tx).await;

    let resolved = [
        ("a", EntryKind::Directory),
        ("a/b", EntryKind::File),
        ("a/c", EntryKind::Directory),
        ("a/c/d", EntryKind::File),
        ("a.rs", EntryKind::File),
        ("dir", EntryKind::Directory),
        ("dir/x", EntryKind::File),
        ("z", EntryKind::Executable),
    ];
    // A file against a directory is one conflict, with nothing under it; a
    // directory that differs between sides is still a directory.
    let conflicted = [
        ("a", EntryKind::Directory),
        ("a/b", EntryKind::File),
        ("a/c", EntryKind::Directory),
        ("a/c/d", EntryKind::File),
        ("a.rs", EntryKind::File),
        ("both", EntryKind::Conflict),
        ("dir", EntryKind::Directory),
        ("dir/x", EntryKind::Conflict),
        ("z", EntryKind::Executable),
    ];
    for (commit, expected) in [(&base, &resolved[..]), (&merged, &conflicted[..])] {
        let id = hex(commit);
        let expected: Vec<_> = expected
            .iter()
            .map(|(path, kind)| ((*path).to_owned(), *kind, String::new()))
            .collect();
        // Every page size ends a page on every entry: a directory, the entry
        // before one, and between a directory and its first child.
        for limit in 1..=expected.len() {
            let (seen, lengths) = pages(&fx, &id, listing("", true, true, limit)).await;
            assert_eq!(seen, expected, "limit {limit}");
            let (full, last) = lengths.split_at(lengths.len() - 1);
            assert!(full.iter().all(|&length| length == limit), "{lengths:?}");
            assert!(last[0] <= limit, "{lengths:?}");
        }
        // The same entries as without the flag, and the directories.
        let (plain, _) = pages(&fx, &id, listing("", true, false, 1000)).await;
        let files: Vec<_> = expected
            .iter()
            .filter(|(_, kind, _)| *kind != EntryKind::Directory)
            .cloned()
            .collect();
        assert_eq!(plain, files);
        // Under a directory, which is not listed itself.
        let (under, _) = pages(&fx, &id, listing("a", true, true, 1)).await;
        let below: Vec<_> = expected
            .iter()
            .filter(|(path, _, _)| path.starts_with("a/"))
            .cloned()
            .collect();
        assert_eq!(under, below);
        // Not recursive, the flag changes no entry.
        let (with, _) = pages(&fx, &id, listing("", false, true, 2)).await;
        let (without, _) = pages(&fx, &id, listing("", false, false, 2)).await;
        assert_eq!(with, without);
    }
}

/// The Reef tree of `entries`, each `(name, value, git mode)` in name order,
/// written into the repository's cache.
fn reef_tree(fx: &Fixture, entries: &[(&str, EntryValue<'_>, &str)]) -> ObjectId {
    let entries = entries
        .iter()
        .map(|(name, value, mode)| reef_objects::Entry {
            name,
            value: value.clone(),
            git_mode: (!mode.is_empty()).then(|| GitMode::new(value, mode.as_bytes()).unwrap()),
        })
        .collect();
    let mut encoding = Vec::new();
    Object::Tree(reef_objects::Tree { entries }).encode(&mut encoding);
    let cache = fx.repo.reef_cache().unwrap();
    let id = cache.insert_local(&encoding, false).unwrap();
    cache.flush().unwrap();
    id
}

// R4.03 PR 9b: a listing with `include_directories` gives each entry's git
// mode as the Reef tree holds it, an empty directory's too; a conflicted tree
// has no id to recompute and gives none.
#[tokio::test]
async fn list_files_reports_git_modes() {
    let mut fx = Fixture::new(TestBackend::Reef).await;
    let mut tx = fx.tx();
    let store = tx.repo().store().clone();
    let file = store
        .write_file(&path("d/f"), &mut &b"f"[..])
        .await
        .unwrap();
    let inner = reef_tree(
        &fx,
        &[(
            "f",
            EntryValue::File {
                id: ObjectId::from_bytes(file.as_bytes()).unwrap(),
                executable: false,
                size: 1,
            },
            "100664",
        )],
    );
    let root = reef_tree(
        &fx,
        &[
            ("d", EntryValue::Tree(inner), "040000"),
            ("e", EntryValue::Tree(ObjectId::EMPTY_TREE), "040000"),
            ("s", EntryValue::GitSubmodule(&[0x11; 20]), "0160000"),
        ],
    );
    let tree = MergedTree::resolved(store.clone(), TreeId::new(root.as_bytes().to_vec()));
    let commit = tx
        .repo_mut()
        .new_commit(vec![store.root_commit_id().clone()], tree)
        .write()
        .await
        .unwrap();
    let left = new_commit(&mut tx, &[&commit], &[("c", Entry::File(b"l"))]).await;
    let right = new_commit(&mut tx, &[&commit], &[("c", Entry::File(b"r"))]).await;
    let merged = new_commit(&mut tx, &[&left, &right], &[]).await;
    fx.commit(tx).await;

    let id = hex(&commit);
    let entry = |path: &str, kind, mode: &str| (path.to_owned(), kind, mode.to_owned());
    let whole = vec![
        entry("d", EntryKind::Directory, "040000"),
        entry("d/f", EntryKind::File, "100664"),
        entry("e", EntryKind::Directory, "040000"),
        entry("s", EntryKind::Submodule, "0160000"),
    ];
    let (seen, _) = pages(&fx, &id, listing("", true, true, 1)).await;
    assert_eq!(seen, whole);
    let (under, _) = pages(&fx, &id, listing("d", true, true, 1000)).await;
    assert_eq!(under, whole[1..2]);
    let (top, _) = pages(&fx, &id, listing("", false, true, 1000)).await;
    assert_eq!(top, [whole[0].clone(), whole[2].clone(), whole[3].clone()]);
    let (plain, _) = pages(&fx, &id, listing("", true, false, 1000)).await;
    assert_eq!(
        plain,
        [
            entry("d/f", EntryKind::File, ""),
            entry("s", EntryKind::Submodule, ""),
        ]
    );

    let (seen, _) = pages(&fx, &hex(&merged), listing("", true, true, 1000)).await;
    assert!(seen.iter().all(|(_, _, mode)| mode.is_empty()), "{seen:?}");
    assert_eq!(seen.len(), 5, "{seen:?}");
}

// 4
#[tokio::test]
async fn edits_apply_in_order() {
    for backend in TestBackend::ALL {
        backend.announce();
        edits_apply_in_order_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture, every edit action")]
async fn edits_apply_in_order_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[
            ("f", Entry::File(b"one two\n")),
            ("x", Entry::Exec(b"x\n")),
            ("link", Entry::Link("f")),
            ("dir/a", Entry::File(b"a\n")),
            ("only/last", Entry::File(b"l\n")),
            ("aaa", Entry::File(b"aaa")),
        ],
    )
    .await;
    fx.commit(tx).await;

    // content: a new file's bit is false; an executable keeps its bit; the
    // bit alone flips.
    let tree = applied(&base, &[content("new", "n"), content("x", "y\n")])
        .await
        .unwrap();
    assert!(matches!(
        value(&tree, "new").await,
        Some(TreeValue::File {
            executable: false,
            ..
        })
    ));
    assert!(matches!(
        value(&tree, "x").await,
        Some(TreeValue::File {
            executable: true,
            ..
        })
    ));
    let bit = Edit {
        path: "f".into(),
        action: None,
        executable: Some(true),
    };
    let tree = applied(&base, &[bit]).await.unwrap();
    assert!(matches!(
        value(&tree, "f").await,
        Some(TreeValue::File {
            executable: true,
            ..
        })
    ));
    assert_eq!(tree_bytes(&tree, "f").await, b"one two\n");

    // replace: once, all, after a content in the same request.
    let tree = applied(&base, &[replace("f", "two", "2", false)])
        .await
        .unwrap();
    assert_eq!(tree_bytes(&tree, "f").await, b"one 2\n");
    let tree = applied(&base, &[replace("aaa", "a", "b", true)])
        .await
        .unwrap();
    assert_eq!(tree_bytes(&tree, "aaa").await, b"bbb");
    let tree = applied(
        &base,
        &[content("f", "x y x"), replace("f", "y", "z", false)],
    )
    .await
    .unwrap();
    assert_eq!(tree_bytes(&tree, "f").await, b"x z x");
    let (index, error) = applied(&base, &[replace("f", "nope", "", false)])
        .await
        .unwrap_err();
    assert!(
        matches!(error, EditProblem::TextNotFound(_)) && index == 0,
        "{error:?}"
    );
    let (_, error) = applied(&base, &[replace("aaa", "aa", "b", false)])
        .await
        .unwrap_err();
    assert!(
        matches!(error, EditProblem::TextNotUnique { occurrences: 2, .. }),
        "{error:?}"
    );
    let (_, error) = applied(&base, &[replace("absent", "a", "b", false)])
        .await
        .unwrap_err();
    assert!(matches!(error, EditProblem::PathNotFound(_)), "{error:?}");
    assert_eq!(error.kind(), ErrorKind::NotFound);

    // A symlink is replaced only after a delete; nothing is written under
    // a file or a symlink.
    let (_, error) = applied(&base, &[content("link", "x")]).await.unwrap_err();
    assert!(
        matches!(
            error,
            EditProblem::NotAFile {
                kind: EntryKind::Symlink,
                ..
            }
        ),
        "{error:?}"
    );
    let tree = applied(&base, &[delete("link"), content("link", "now a file")])
        .await
        .unwrap();
    assert!(matches!(
        value(&tree, "link").await,
        Some(TreeValue::File { .. })
    ));
    for (text, ancestor) in [("link/x", "link"), ("f/x", "f"), ("f/y/z", "f")] {
        let (index, error) = applied(&base, &[content("ok", "1"), content(text, "x")])
            .await
            .unwrap_err();
        assert_eq!(index, 1);
        assert!(
            matches!(&error, EditProblem::NotADirectory { path, .. } if path == ancestor),
            "{text}: {error:?}"
        );
    }

    // delete: nothing is an error, a directory too; the last file of a
    // directory takes the directory with it.
    let (_, error) = applied(&base, &[delete("absent")]).await.unwrap_err();
    assert!(matches!(error, EditProblem::PathNotFound(_)), "{error:?}");
    let (_, error) = applied(&base, &[delete("dir")]).await.unwrap_err();
    assert!(
        matches!(
            error,
            EditProblem::NotAFile {
                kind: EntryKind::Directory,
                ..
            }
        ),
        "{error:?}"
    );
    let tree = applied(&base, &[delete("only/last"), content("only", "a file now")])
        .await
        .unwrap();
    assert!(matches!(
        value(&tree, "only").await,
        Some(TreeValue::File { .. })
    ));
    // A file deleted, then written below, is a directory for later edits.
    for last in [
        content("f", "lost?"),
        delete("f"),
        replace("f", "one", "1", false),
    ] {
        let (index, error) = applied(&base, &[delete("f"), content("f/b", "b"), last])
            .await
            .unwrap_err();
        assert_eq!(index, 2);
        assert!(
            matches!(
                error,
                EditProblem::NotAFile {
                    kind: EntryKind::Directory,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    // copy_from keeps the id and bit, copies a symlink, and with a delete
    // is a rename.
    let tree = applied(&base, &[copy("y", "x"), copy("link2", "link")])
        .await
        .unwrap();
    let (
        Some(TreeValue::File { id: from, .. }),
        Some(TreeValue::File {
            id: to, executable, ..
        }),
    ) = (value(&base.tree(), "x").await, value(&tree, "y").await)
    else {
        panic!("not files");
    };
    assert_eq!((from, executable), (to, true));
    assert!(matches!(
        value(&tree, "link2").await,
        Some(TreeValue::Symlink(_))
    ));
    let (_, error) = applied(&base, &[copy("y", "dir")]).await.unwrap_err();
    assert!(matches!(error, EditProblem::NotAFile { .. }), "{error:?}");
    let (_, error) = applied(&base, &[copy("y", "gone")]).await.unwrap_err();
    assert!(
        matches!(&error, EditProblem::PathNotFound(path) if path == "gone"),
        "{error:?}"
    );

    // A rename is reported as one.
    let mut tx = fx.tx();
    let tree = applied(&base, &[copy("g", "f"), delete("f")])
        .await
        .unwrap();
    let renamed = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], tree)
        .write()
        .await
        .unwrap();
    fx.commit(tx).await;
    let page = diff::diff_page(
        &fx.head(),
        &DiffBase::Parents,
        &hex(&renamed),
        &DiffOptions {
            format: DiffFormat::Summary,
            context: 3,
            max_lines: 100,
            max_hunk_bytes: 1 << 20,
            max_file_bytes: 1 << 20,
            paths: Vec::new(),
            after: None,
            limit: 100,
            pairs: false,
            sizes: false,
        },
        &|| false,
    )
    .await
    .unwrap();
    assert_eq!(page.files.len(), 1, "{page:?}");
    assert_eq!(page.files[0].kind, Some(ChangeKind::Renamed));

    // Too large to replace in.
    let mut tx = fx.tx();
    let huge = vec![b'a'; usize::try_from(files::MAX_REPLACE_BYTES).unwrap() + 1];
    let big = new_commit(&mut tx, &[], &[("huge", Entry::File(&huge))]).await;
    fx.commit(tx).await;
    let (_, error) = applied(&big, &[replace("huge", "a", "b", false)])
        .await
        .unwrap_err();
    assert!(
        matches!(error, EditProblem::FileTooLarge { .. }),
        "{error:?}"
    );

    // Malformed edits and reserved names fail with their index; a failing
    // edit after good ones writes nothing, in a dry run or not.
    let invalid = applied(&base, &[content("ok", "1"), content(".git/config", "x")])
        .await
        .unwrap_err();
    assert!(
        matches!(invalid, (1, EditProblem::InvalidPath(_))),
        "{invalid:?}"
    );
    let many = vec![content("a", "1"); MAX_EDITS + 1];
    assert!(matches!(
        files::apply(&base.tree(), &many, false).await,
        Err(EditError::TooMany(_))
    ));
    let dry = files::apply(&base.tree(), &[content("ok", "1")], false)
        .await
        .unwrap();
    assert!(dry.is_none());
    let op = fx.head().op_id().clone();
    let failed = fx
        .repo
        .edit_commit(
            &hex(&base),
            &[content("ok", "1"), delete("absent")],
            None,
            &meta(),
        )
        .await;
    assert!(failed.is_err());
    assert_eq!(*fx.head().op_id(), op, "no operation");
    // Content held in memory is bounded, replacements' results included.
    let grow = vec![
        content("g", &"a".repeat(1 << 20)),
        replace("g", "a", &"b".repeat(2 << 20), true),
    ];
    let (_, error) = applied(&base, &grow).await.unwrap_err();
    assert!(
        matches!(error, EditProblem::FileTooLarge { .. }),
        "{error:?}"
    );
}

// 5
#[tokio::test]
async fn edit_commit() {
    for backend in TestBackend::ALL {
        backend.announce();
        edit_commit_on(backend).await;
    }
}

async fn edit_commit_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", Entry::File(b"1\n2\n3\n"))]).await;
    let mid = new_commit(&mut tx, &[&base], &[("m", Entry::File(b"m\n"))]).await;
    let child = new_commit(&mut tx, &[&mid], &[("f", Entry::File(b"1\nchild\n3\n"))]).await;
    tx.repo_mut()
        .set_wc_commit("w1".into(), mid.id().clone())
        .unwrap();
    tx.repo_mut()
        .set_wc_commit("w2".into(), child.id().clone())
        .unwrap();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("mid"),
        jj_lib::op_store::RefTarget::normal(mid.id().clone()),
    );
    fx.commit(tx).await;

    // Identical content writes nothing.
    let none = fx
        .repo
        .edit_commit(&hex(&mid), &[content("m", "m\n")], None, &meta())
        .await
        .unwrap();
    assert!(none.is_none());

    let edited = fx
        .repo
        .edit_commit(
            &hex(&mid),
            &[replace("f", "2", "two", false)],
            None,
            &meta(),
        )
        .await
        .unwrap()
        .unwrap();
    let new = fx.get(&edited.commit_id).await;
    assert_eq!(new.change_id(), mid.change_id());
    assert_eq!(new.description(), mid.description());
    assert_eq!(new.author().email, mid.author().email);
    assert_eq!(tree_bytes(&new.tree(), "f").await, b"1\ntwo\n3\n");
    // The descendant edited the same line: it is rebased and conflicted.
    let w2 = fx
        .head()
        .store()
        .get_commit_async(&fx.wc("w2"))
        .await
        .unwrap();
    assert_eq!(w2.change_id(), child.change_id());
    assert_eq!(w2.parent_ids(), [new.id().clone()]);
    assert!(w2.tree().has_conflict());
    assert_eq!(fx.wc("w1"), *new.id());
    assert_eq!(
        fx.head()
            .view()
            .get_local_bookmark(RefName::new("mid"))
            .as_normal(),
        Some(new.id())
    );
    let attributes = oplog::entry(fx.head().operation()).attributes;
    assert_eq!(attributes.get(ATTR_KIND).map(String::as_str), Some("edit"));
    assert_eq!(
        attributes.get(ATTR_WORKSPACE).map(String::as_str),
        Some("0123456789abcdef")
    );
    assert_eq!(
        attributes.get(ATTR_AGENT).map(String::as_str),
        Some("tester")
    );

    // A description set gains its newline.
    let described = fx
        .repo
        .edit_commit(&edited.commit_id, &[], Some("message"), &meta())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fx.get(&described.commit_id).await.description(),
        "message\n"
    );

    // On a conflicted commit, writing the conflicted path resolves it and
    // another conflicted path stays.
    let merged = conflicted(&mut fx).await;
    let resolved = fx
        .repo
        .edit_commit(&hex(&merged), &[content("f", "resolved\n")], None, &meta())
        .await
        .unwrap()
        .unwrap();
    let tree = fx.get(&resolved.commit_id).await.tree();
    assert_eq!(tree_bytes(&tree, "f").await, b"resolved\n");
    assert!(
        tree.path_value(RepoPath::from_internal_string("d").unwrap())
            .await
            .unwrap()
            .as_resolved()
            .is_none()
    );
}

// 5, the executable bit of a conflict
#[tokio::test]
async fn content_over_a_conflict_keeps_jjs_bit() {
    for backend in TestBackend::ALL {
        backend.announce();
        content_over_a_conflict_keeps_jjs_bit_on(backend).await;
    }
}

async fn content_over_a_conflict_keeps_jjs_bit_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("x", Entry::Exec(b"base\n"))]).await;
    let modified = new_commit(&mut tx, &[&base], &[("x", Entry::Exec(b"modified\n"))]).await;
    let deleted = new_commit(&mut tx, &[&base], &[]).await;
    let deleted = {
        let tree = files::apply(&deleted.tree(), &[delete("x")], true)
            .await
            .unwrap()
            .unwrap();
        tx.repo_mut()
            .rewrite_commit(&deleted)
            .set_tree(tree)
            .write()
            .await
            .unwrap()
    };
    let merged = new_commit(&mut tx, &[&modified, &deleted], &[]).await;
    fx.commit(tx).await;
    assert!(merged.tree().has_conflict());
    // Modified on one side, deleted on the other: jj keeps the base's bit.
    let tree = applied(&merged, &[content("x", "resolved\n")])
        .await
        .unwrap();
    assert!(matches!(
        value(&tree, "x").await,
        Some(TreeValue::File {
            executable: true,
            ..
        })
    ));
}

// 6
#[tokio::test]
async fn new_change_on() {
    for backend in TestBackend::ALL {
        backend.announce();
        new_change_on_on(backend).await;
    }
}

async fn new_change_on_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let trunk = new_commit(&mut tx, &[], &[("f", Entry::File(b"f\n"))]).await;
    tx.repo_mut()
        .set_wc_commit("w".into(), trunk.id().clone())
        .unwrap();
    fx.commit(tx).await;
    let made = fx
        .repo
        .new_change_on(&hex(&trunk), &[content("g", "g\n")], None, &meta())
        .await
        .unwrap();
    let new = fx.get(&made.commit_id).await;
    assert_ne!(new.change_id(), trunk.change_id());
    assert_eq!(new.parent_ids(), [trunk.id().clone()]);
    assert_eq!(new.description(), "");
    assert_eq!(tree_bytes(&new.tree(), "f").await, b"f\n");
    assert_eq!(tree_bytes(&new.tree(), "g").await, b"g\n");
    assert_eq!(fx.wc("w"), *trunk.id(), "no working copy moves");
    let empty = fx
        .repo
        .new_change_on(&hex(&trunk), &[], Some("empty"), &meta())
        .await
        .unwrap();
    let empty = fx.get(&empty.commit_id).await;
    assert_eq!(empty.tree_ids(), trunk.tree_ids());
    assert_eq!(empty.description(), "empty\n");

    // `buildable` allows the immutable root and refuses a hidden parent.
    let root = fx.head().store().root_commit_id().hex();
    let found = rewrite::buildable(&fx.head(), &root, None, &fx.scope())
        .await
        .unwrap();
    assert_eq!(found.workspaces, Vec::<String>::new());
    let found = rewrite::buildable(&fx.head(), &trunk.id().hex(), None, &fx.scope())
        .await
        .unwrap();
    assert_eq!(found.workspaces, ["w"]);
    let mut tx = fx.tx();
    tx.repo_mut().record_abandoned_commit(&new);
    fx.commit(tx).await;
    let error = rewrite::buildable(&fx.head(), &new.id().hex(), None, &fx.scope())
        .await
        .unwrap_err();
    assert!(matches!(error, RewriteError::Hidden(_)), "{error:?}");
}

// 7
#[tokio::test]
async fn edits_respect_store_mounts() {
    for backend in TestBackend::ALL {
        backend.announce();
        edits_respect_store_mounts_on(backend).await;
    }
}

async fn edits_respect_store_mounts_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"package-lock.json\"\nmount = \"node_modules\"\nbuild = [\"npm\", \"ci\"]\n";
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[
            ("reef.toml", Entry::File(spec.as_bytes())),
            ("package-lock.json", Entry::File(b"{}")),
        ],
    )
    .await;
    let without = new_commit(&mut tx, &[], &[("package-lock.json", Entry::File(b"{}"))]).await;
    fx.commit(tx).await;
    let (index, error) = applied(&base, &[content("ok", "1"), content("node_modules/x", "x")])
        .await
        .unwrap_err();
    assert_eq!(index, 1);
    assert!(
        matches!(&error, EditProblem::StoreMountPath { mount, .. } if mount == "node_modules"),
        "{error:?}"
    );
    assert_eq!(error.kind(), ErrorKind::Conflict);
    applied(&base, &[content("node_modules_x", "x")])
        .await
        .unwrap();
    // A store added in the same request protects its mount too.
    let (_, error) = applied(
        &without,
        &[content("node_modules/x", "x"), content("reef.toml", spec)],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, EditProblem::StoreMountPath { .. }),
        "{error:?}"
    );
    // An unparsable reef.toml afterwards falls back to the base tree's.
    let (_, error) = applied(
        &base,
        &[
            content("reef.toml", "not toml ["),
            content("node_modules/y", "y"),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, EditProblem::StoreMountPath { .. }),
        "{error:?}"
    );
}

// 8
#[tokio::test]
async fn edits_are_undoable() {
    for backend in TestBackend::ALL {
        backend.announce();
        edits_are_undoable_on(backend).await;
    }
}

async fn edits_are_undoable_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let trunk = new_commit(&mut tx, &[], &[("f", Entry::File(b"f\n"))]).await;
    let change = new_commit(&mut tx, &[&trunk], &[("g", Entry::File(b"g\n"))]).await;
    fx.commit(tx).await;
    let undo = OpMeta::new(OpKind::Undo, "test: undo");

    let edited = fx
        .repo
        .edit_commit(&hex(&change), &[content("g", "h\n")], None, &meta())
        .await
        .unwrap()
        .unwrap();
    fx.repo
        .revert_operation(&edited.op_id, &undo, &Landings::default())
        .await
        .unwrap();
    let view = fx.head();
    let heads: Vec<_> = view.view().heads().iter().cloned().collect();
    assert!(heads.contains(change.id()), "the rewrite is undone");

    let made = fx
        .repo
        .new_change_on(&hex(&trunk), &[content("n", "n\n")], None, &meta())
        .await
        .unwrap();
    fx.repo
        .revert_operation(&made.op_id, &undo, &Landings::default())
        .await
        .unwrap();
    assert!(
        !fx.head()
            .view()
            .heads()
            .contains(&commit_id(&made.commit_id)),
        "the new change is hidden"
    );

    // An edit rewritten again by a later edit is superseded.
    let first = fx
        .repo
        .edit_commit(&hex(&change), &[content("g", "1\n")], None, &meta())
        .await
        .unwrap()
        .unwrap();
    fx.repo
        .edit_commit(&first.commit_id, &[content("g", "2\n")], None, &meta())
        .await
        .unwrap()
        .unwrap();
    let error = fx
        .repo
        .revert_operation(&first.op_id, &undo, &Landings::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UndoError::Superseded { .. }), "{error:?}");

    // Both kinds classify as edits, with attributes and without.
    let entry = oplog::entry(fx.head().operation());
    assert_eq!(oplog::classify(&entry).kind, Some(OpKind::Edit));
    for description in [
        format!("{}{}", oplog::EDIT_PREFIX, change.id().hex()),
        format!("{}{}", oplog::NEW_CHANGE_PREFIX, trunk.id().hex()),
    ] {
        let edited = fx
            .repo
            .new_change_on(
                &hex(&trunk),
                &[],
                None,
                &OpMeta::new(OpKind::External, description),
            )
            .await
            .unwrap();
        let operation = oplog::resolve_operation(&fx.head(), edited.op_id.as_str())
            .await
            .unwrap();
        let entry = oplog::entry(&operation);
        assert!(!entry.attributes.contains_key(ATTR_KIND));
        assert_eq!(oplog::classify(&entry).kind, Some(OpKind::Edit));
    }
}

// R2.14's tree reads: `walk_files`, `changed_files`, `tree_file` and
// `read_file_id`.
#[tokio::test]
async fn walk_and_changed_files() {
    for backend in TestBackend::ALL {
        backend.announce();
        walk_and_changed_files_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture, every read")]
async fn walk_and_changed_files_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let parent = new_commit(
        &mut tx,
        &[],
        &[
            ("a.py", Entry::File(b"a = 1\n")),
            ("bin/run.py", Entry::Exec(b"run()\n")),
            ("gone.py", Entry::File(b"gone\n")),
            ("keep.py", Entry::File(b"keep\n")),
            ("link.py", Entry::Link("a.py")),
            ("mod", Entry::Submodule),
            ("notes.md", Entry::File(b"# notes\n")),
        ],
    )
    .await;
    let mut builder = MergedTreeBuilder::new(
        tree_with(
            &tx,
            parent.tree(),
            &[
                ("a.py", Entry::File(b"a = 2\n")),
                ("new.py", Entry::File(b"new\n")),
            ],
        )
        .await,
    );
    builder.set_or_remove(path("gone.py"), None);
    let tree = builder.write_tree().await.unwrap();
    let child = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .write()
        .await
        .unwrap();
    fx.commit(tx).await;
    let merged = conflicted(&mut fx).await;

    let all = |_: &str| true;
    let py = |p: &str| p.rsplit_once('.').is_some_and(|(_, ext)| ext == "py");
    let walked = files::walk_files(&parent.tree(), &all).unwrap();
    let kinds: Vec<(&str, EntryKind, bool)> = walked
        .iter()
        .map(|f| (f.path.as_str(), f.kind, f.file_id.is_empty()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("a.py", EntryKind::File, false),
            ("bin/run.py", EntryKind::Executable, false),
            ("gone.py", EntryKind::File, false),
            ("keep.py", EntryKind::File, false),
            ("link.py", EntryKind::Symlink, true),
            ("mod", EntryKind::Submodule, true),
            ("notes.md", EntryKind::File, false),
        ]
    );
    assert!(walked[0].is_file() && walked[1].is_file() && !walked[4].is_file());
    let walked_py: Vec<String> = files::walk_files(&parent.tree(), &py)
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(
        walked_py,
        ["a.py", "bin/run.py", "gone.py", "keep.py", "link.py"]
    );
    let in_bin: Vec<String> = files::walk_files_in(&parent.tree(), "bin", &all)
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(in_bin, ["bin/run.py"]);
    let one: Vec<String> = files::walk_files_in(&parent.tree(), "a.py", &all)
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(one, ["a.py"]);

    // Conflicted paths are reported as conflicts, with no id.
    let conflicts: Vec<(String, EntryKind)> = files::walk_files(&merged.tree(), &all)
        .unwrap()
        .into_iter()
        .filter(|f| f.kind == EntryKind::Conflict)
        .map(|f| (f.path, f.kind))
        .collect();
    assert_eq!(conflicts.len(), 2, "{conflicts:?}");

    let changed = files::changed_files(&parent.tree(), &child.tree(), &all)
        .await
        .unwrap();
    let changed: Vec<(&str, Option<EntryKind>, Option<EntryKind>)> = changed
        .iter()
        .map(|c| {
            (
                c.path.as_str(),
                c.before.as_ref().map(|f| f.kind),
                c.after.as_ref().map(|f| f.kind),
            )
        })
        .collect();
    assert_eq!(
        changed,
        [
            ("a.py", Some(EntryKind::File), Some(EntryKind::File)),
            ("gone.py", Some(EntryKind::File), None),
            ("new.py", None, Some(EntryKind::File)),
        ]
    );
    let changed_md = files::changed_files(&parent.tree(), &child.tree(), &|p: &str| {
        p.rsplit_once('.').is_some_and(|(_, ext)| ext == "md")
    })
    .await
    .unwrap();
    assert_eq!(changed_md, []);

    // The key names the tree, so an identical tree has the same key.
    assert_ne!(
        files::tree_key(&parent.tree()),
        files::tree_key(&child.tree())
    );
    assert_eq!(
        files::tree_key(&child.tree()),
        files::tree_key(&child.tree())
    );
    assert!(
        files::tree_key(&merged.tree()).contains('+'),
        "a conflicted tree"
    );

    let a = files::tree_file(&child.tree(), "a.py")
        .await
        .unwrap()
        .unwrap();
    let bytes = files::read_file_id(&child.tree(), "a.py", &a.file_id, 16)
        .await
        .unwrap();
    assert_eq!(bytes.as_deref(), Some(&b"a = 2\n"[..]));
    let capped = files::read_file_id(&child.tree(), "a.py", &a.file_id, 3)
        .await
        .unwrap();
    assert_eq!(capped, None, "larger than the cap");
    assert_eq!(
        files::tree_file(&child.tree(), "gone.py").await.unwrap(),
        None
    );
    assert_eq!(
        files::tree_file(&child.tree(), "bin").await.unwrap(),
        None,
        "a directory"
    );
}
