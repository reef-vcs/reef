//! The write side over jj-lib (R2.03, ADR 0031): the `reef.*` attributes
//! every write records, describing and abandoning commits (resolving a
//! divergent change), and reverting one operation with its refusals. Each
//! test builds its repository with jj-lib transactions in its own temporary
//! directory, on both the internal git store and the Reef backend.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{RefName, RemoteName, WorkspaceName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::settings::UserSettings;
use jj_lib::transaction::Transaction;
use reef_lib::error::{Classify as _, ErrorKind};
use reef_lib::jj::effects::{self, ChangeEffectKind};
use reef_lib::jj::oplog::{self, ATTR_AGENT, ATTR_KIND, ATTR_SNAPSHOT_KIND, ATTR_WORKSPACE};
use reef_lib::jj::revset::{self, Destinations, ImmutableHead, RevsetScope};
use reef_lib::jj::rewrite::{self, RewriteError};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::undo::{self, Landings, UndoError};
use reef_lib::jj::{CommitIdHex, OpKind, OpMeta, OperationIdHex, Repo, StartPoint};
use tempfile::TempDir;

mod common;
use common::{REPO_GC_BACKENDS, TestBackend};

const EMAIL: &str = "reef-test@example.com";

fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: EMAIL.into(),
    })
    .expect("settings")
}

/// A repository at `<tmp>/main`, with the user's `default` workspace.
struct Fixture {
    dir: TempDir,
    repo: Repo,
}

impl Fixture {
    async fn new(backend: TestBackend) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("main");
        std::fs::create_dir(&root).expect("create main");
        let repo = backend.init(&root, &settings()).await.expect("init repo");
        Self { dir, repo }
    }

    fn head(&self) -> Arc<ReadonlyRepo> {
        self.repo.readonly()
    }

    fn tx(&self) -> Transaction {
        self.repo.head().start_transaction()
    }

    async fn commit(&mut self, mut tx: Transaction, description: &str) -> OperationIdHex {
        tx.repo_mut().rebase_descendants().await.unwrap();
        let repo = tx.commit(description).await.unwrap();
        self.repo.set_head(repo);
        self.op()
    }

    fn op(&self) -> OperationIdHex {
        self.repo.op_id()
    }

    fn root(&self) -> &Path {
        self.repo.workspace_root()
    }

    fn scope(&self) -> RevsetScope<'_> {
        RevsetScope {
            workspace: None,
            user_email: EMAIL,
            root: self.root(),
        }
    }

    async fn get(&self, id: &CommitIdHex) -> Commit {
        self.head()
            .store()
            .get_commit_async(&CommitId::try_from_hex(id.as_str()).unwrap())
            .await
            .unwrap()
    }

    fn visible(&self, id: &CommitId) -> bool {
        let head = self.head();
        let index = head.index();
        head.view()
            .heads()
            .iter()
            .any(|head| pollster::block_on(index.is_ancestor(id, head)).unwrap())
    }

    fn wc(&self, name: &str) -> Option<CommitId> {
        self.head()
            .view()
            .get_wc_commit_id(WorkspaceName::new(name))
            .cloned()
    }

    fn local_bookmark(&self, name: &str) -> RefTarget {
        self.head()
            .view()
            .get_local_bookmark(RefName::new(name))
            .clone()
    }

    async fn writable(&self, commit: &Commit) -> Result<rewrite::Writable, RewriteError> {
        rewrite::writable(
            &self.head(),
            &commit.id().hex(),
            None,
            &self.scope(),
            &Destinations::none(),
        )
        .await
    }

    async fn describe(&mut self, commit: &Commit, text: &str) -> Option<rewrite::Described> {
        self.repo
            .describe_commit(&hex(commit), text, &meta(OpKind::Describe))
            .await
            .unwrap()
    }

    async fn abandon(&mut self, commit: &Commit) -> rewrite::Abandoned {
        self.repo
            .abandon_commit(&hex(commit), &meta(OpKind::Abandon))
            .await
            .unwrap()
    }

    async fn revert(&mut self, op: &OperationIdHex) -> Result<Option<undo::Reverted>, UndoError> {
        let meta = meta(OpKind::Undo).undo(oplog::UndoAttr::new("agent", "own"));
        self.repo
            .revert_operation(op, &meta, &Landings::default())
            .await
    }

    fn attributes(&self) -> std::collections::BTreeMap<String, String> {
        oplog::entry(self.head().operation()).attributes
    }
}

fn meta(kind: OpKind) -> OpMeta {
    OpMeta::new(kind, format!("test: {}", kind.as_str()))
        .workspace("0123456789abcdef")
        .agent("tester")
}

/// A new commit on `parents` (the root commit when empty) whose tree holds
/// `files`.
async fn new_commit(
    tx: &mut Transaction,
    parents: &[&Commit],
    files: &[(&str, &str)],
    description: &str,
) -> Commit {
    let parents: Vec<CommitId> = if parents.is_empty() {
        vec![tx.repo().store().root_commit_id().clone()]
    } else {
        parents.iter().map(|commit| commit.id().clone()).collect()
    };
    let tree = tree(tx, files).await;
    tx.repo_mut()
        .new_commit(parents, tree)
        .set_description(description)
        .write()
        .await
        .unwrap()
}

async fn tree(tx: &Transaction, files: &[(&str, &str)]) -> jj_lib::merged_tree::MergedTree {
    let store = tx.repo().store();
    let mut builder =
        jj_lib::merged_tree_builder::MergedTreeBuilder::new(store.empty_merged_tree());
    for (path, contents) in files {
        let path = jj_lib::repo_path::RepoPathBuf::from_internal_string(*path).unwrap();
        let id = store
            .write_file(&path, &mut contents.as_bytes())
            .await
            .unwrap();
        builder.set_or_remove(
            path,
            Some(jj_lib::backend::TreeValue::File {
                id,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
    }
    builder.write_tree().await.unwrap()
}

/// A second commit of `change` on `parent`, with `files`.
async fn same_change(
    tx: &mut Transaction,
    change: &ChangeId,
    parent: &Commit,
    files: &[(&str, &str)],
    description: &str,
) -> Commit {
    let tree = tree(tx, files).await;
    tx.repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_change_id(change.clone())
        .set_description(description)
        .write()
        .await
        .unwrap()
}

/// `commit` rewritten with `files` as its tree, as an amend does: the change
/// is kept and the old commit hidden.
async fn amend(
    tx: &mut Transaction,
    commit: &Commit,
    files: &[(&str, &str)],
    description: &str,
) -> Commit {
    let tree = tree(tx, files).await;
    tx.repo_mut()
        .rewrite_commit(commit)
        .set_tree(tree)
        .set_description(description)
        .write()
        .await
        .unwrap()
}

/// The value of `path` in `commit`'s tree, to compare two commits' content.
async fn file_value(
    fx: &Fixture,
    commit: &CommitIdHex,
    path: &str,
) -> jj_lib::merge::Merge<Option<jj_lib::backend::TreeValue>> {
    let commit = fx.get(commit).await;
    commit
        .tree()
        .path_value(jj_lib::repo_path::RepoPath::from_internal_string(path).unwrap())
        .await
        .unwrap()
}

/// A commit of `change` on `parent` whose committer time is `millis`.
async fn at_time(
    tx: &mut Transaction,
    change: &ChangeId,
    parent: &Commit,
    contents: &str,
    millis: i64,
) -> Commit {
    let tree = tree(tx, &[("f", contents)]).await;
    let mut committer = tx.repo().store().root_commit().committer().clone();
    committer.timestamp = jj_lib::backend::Timestamp {
        timestamp: jj_lib::backend::MillisSinceEpoch(millis),
        tz_offset: 0,
    };
    tx.repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_change_id(change.clone())
        .set_committer(committer)
        .set_description("w")
        .write()
        .await
        .unwrap()
}

fn bookmark(tx: &mut Transaction, name: &str, commit: &Commit) {
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
}

fn set_wc(tx: &mut Transaction, name: &str, commit: &Commit) {
    tx.repo_mut()
        .set_wc_commit(name.into(), commit.id().clone())
        .unwrap();
}

fn destinations(names: &[&str]) -> Landings {
    Landings {
        destinations: Destinations::new(names.iter().map(|name| (*name).to_owned())),
        landed: Vec::new(),
    }
}

fn hex(commit: &Commit) -> CommitIdHex {
    commit.id().hex().parse().unwrap()
}

fn id(hex: &CommitIdHex) -> CommitId {
    CommitId::try_from_hex(hex.as_str()).unwrap()
}

// 1
#[tokio::test]
async fn writes_are_tagged_before_gc() {
    for backend in TestBackend::ALL {
        backend.announce();
        let _ = writes_are_tagged_fixture(backend).await;
    }
}

#[tokio::test]
async fn writes_are_tagged() {
    for backend in REPO_GC_BACKENDS {
        backend.announce();
        let (mut fx, cut) = writes_are_tagged_fixture(backend).await;
        let before = fx.op();
        fx.repo.gc(cut).await.unwrap();
        assert_ne!(fx.op(), before, "GC rewrote the log");
        let entries = fx.repo.op_log(50).await.unwrap();
        let undo = entries
            .iter()
            .find(|entry| entry.attributes.get(ATTR_KIND).map(String::as_str) == Some("undo"))
            .expect("the undo survives GC");
        assert_eq!(
            undo.attributes.get(ATTR_AGENT).map(String::as_str),
            Some("tester")
        );
    }
}

async fn writes_are_tagged_fixture(backend: TestBackend) -> (Fixture, SystemTime) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let other = new_commit(&mut tx, &[], &[("b", "1")], "other").await;
    fx.commit(tx, "setup").await;
    // GC below drops the operations before this and rewrites the rest.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let cut = SystemTime::now();
    std::thread::sleep(std::time::Duration::from_millis(5));

    let expect = |attributes: &std::collections::BTreeMap<String, String>, kind: OpKind| {
        assert_eq!(
            attributes.get(ATTR_KIND).map(String::as_str),
            Some(kind.as_str())
        );
        assert_eq!(
            attributes.get(ATTR_WORKSPACE).map(String::as_str),
            Some("0123456789abcdef")
        );
        assert_eq!(
            attributes.get(ATTR_AGENT).map(String::as_str),
            Some("tester")
        );
    };

    let (root, state) = (fx.dir.path().join("ws-x"), fx.dir.path().join("wc-x"));
    std::fs::create_dir(&root).unwrap();
    let (ws, _) = fx
        .repo
        .create_workspace(
            "reef-x",
            &root,
            &state,
            StartPoint::NewOn(hex(&base)),
            &meta(OpKind::CreateWorkspace),
        )
        .await
        .unwrap();
    drop(ws);
    expect(&fx.attributes(), OpKind::CreateWorkspace);

    let moved = fx
        .repo
        .move_pointer(
            "reef-x",
            StartPoint::Edit(hex(&other)),
            &meta(OpKind::MoveWorkspace),
        )
        .await
        .unwrap();
    expect(&fx.attributes(), OpKind::MoveWorkspace);
    fx.repo
        .restore_pointer("reef-x", &moved.from, true, &meta(OpKind::MoveWorkspace))
        .await
        .unwrap();
    expect(&fx.attributes(), OpKind::MoveWorkspace);

    fx.describe(&base, "described").await.unwrap();
    expect(&fx.attributes(), OpKind::Describe);
    let class = oplog::classify(&oplog::entry(fx.head().operation()));
    assert_eq!(class.kind, Some(OpKind::Describe));
    assert_eq!(class.workspace_id.as_deref(), Some("0123456789abcdef"));
    let described = fx.op();

    fx.abandon(&other).await;
    expect(&fx.attributes(), OpKind::Abandon);
    fx.revert(&described).await.unwrap().unwrap();
    expect(&fx.attributes(), OpKind::Undo);
    let abandon_op = fx.repo.op_log(3).await.unwrap()[1].id.clone();
    fx.revert(&abandon_op).await.unwrap().unwrap();
    expect(&fx.attributes(), OpKind::Undo);

    fx.repo
        .forget_workspace("reef-x", &meta(OpKind::ReleaseWorkspace))
        .await
        .unwrap();
    expect(&fx.attributes(), OpKind::ReleaseWorkspace);

    // Empty values are left out; a snapshot kind is written.
    let sparse = OpMeta::new(OpKind::Snapshot, "sparse")
        .snapshot_kind("explicit")
        .workspace("")
        .agent("");
    let lone = new_commit_op(&mut fx, &sparse).await;
    let attributes = oplog::entry(&lone).attributes;
    assert_eq!(
        attributes.get(ATTR_KIND).map(String::as_str),
        Some("snapshot")
    );
    assert_eq!(
        attributes.get(ATTR_SNAPSHOT_KIND).map(String::as_str),
        Some("explicit")
    );
    assert!(!attributes.contains_key(ATTR_WORKSPACE));
    assert!(!attributes.contains_key(ATTR_AGENT));
    // External writes nothing.
    let external = new_commit_op(&mut fx, &OpMeta::new(OpKind::External, "outside")).await;
    assert!(oplog::entry(&external).attributes.is_empty());

    (fx, cut)
}

/// One operation recorded with `meta`: a describe of a fresh commit, so
/// the public API writes it.
async fn new_commit_op(fx: &mut Fixture, meta: &OpMeta) -> jj_lib::operation::Operation {
    let mut tx = fx.tx();
    let commit = new_commit(&mut tx, &[], &[("e", fx.op().as_str())], "fresh").await;
    fx.commit(tx, "fresh commit").await;
    fx.repo
        .describe_commit(&hex(&commit), "fresh, described", meta)
        .await
        .unwrap()
        .unwrap();
    fx.head().operation().clone()
}

// 2
#[tokio::test]
async fn describe_commit() {
    for backend in TestBackend::ALL {
        backend.announce();
        describe_commit_on(backend).await;
    }
}

async fn describe_commit_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    let b = new_commit(&mut tx, &[&a], &[("a", "1"), ("b", "1")], "b").await;
    let c = new_commit(&mut tx, &[&b], &[("a", "1"), ("b", "1"), ("c", "1")], "c").await;
    bookmark(&mut tx, "bm", &b);
    set_wc(&mut tx, "reef-1", &b);
    set_wc(&mut tx, "reef-2", &b);
    set_wc(&mut tx, "reef-3", &c);
    fx.commit(tx, "setup").await;

    let writable = fx.writable(&b).await.unwrap();
    assert_eq!(writable.workspaces, ["reef-1", "reef-2", "reef-3"]);
    assert!(!writable.divergent);

    let described = fx.describe(&b, "msg").await.unwrap();
    let new_b = fx.get(&described.commit_id).await;
    assert_ne!(new_b.id(), b.id());
    assert_eq!(new_b.change_id(), b.change_id());
    assert_eq!(new_b.tree_ids(), b.tree_ids());
    assert_eq!(new_b.description(), "msg\n");
    assert_eq!(new_b.author(), b.author());
    assert!(new_b.committer().timestamp.timestamp >= b.committer().timestamp.timestamp);
    assert_eq!(
        fx.local_bookmark("bm"),
        RefTarget::normal(new_b.id().clone())
    );
    assert_eq!(fx.wc("reef-1").as_ref(), Some(new_b.id()));
    assert_eq!(fx.wc("reef-2").as_ref(), Some(new_b.id()));
    let new_c = fx
        .get(&fx.wc("reef-3").unwrap().hex().parse().unwrap())
        .await;
    assert_eq!(new_c.change_id(), c.change_id());
    assert_eq!(new_c.parent_ids(), [new_b.id().clone()]);
    assert_eq!(new_c.tree_ids(), c.tree_ids());

    // Unchanged text writes nothing; empty stays empty.
    let op = fx.op();
    assert!(fx.describe(&new_b, "msg\n").await.is_none());
    assert_eq!(fx.op(), op);
    let emptied = fx.describe(&new_b, "").await.unwrap();
    assert_eq!(fx.get(&emptied.commit_id).await.description(), "");
    let nul = fx
        .repo
        .describe_commit(&emptied.commit_id, "a\0b", &meta(OpKind::Describe))
        .await
        .unwrap_err();
    assert!(matches!(nul, RewriteError::InvalidDescription));
    assert_eq!(nul.kind(), ErrorKind::InvalidArgument);
}

// 3
#[tokio::test]
async fn abandon_commit_plain() {
    for backend in TestBackend::ALL {
        backend.announce();
        abandon_commit_plain_on(backend).await;
    }
}

async fn abandon_commit_plain_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    let b = new_commit(&mut tx, &[&a], &[("a", "1"), ("b", "1")], "b").await;
    let c = new_commit(&mut tx, &[&b], &[("a", "1"), ("b", "1"), ("c", "1")], "c").await;
    let leaf = new_commit(&mut tx, &[&a], &[("a", "2")], "leaf").await;
    bookmark(&mut tx, "local", &leaf);
    tx.repo_mut().set_remote_bookmark(
        RefName::new("remote").to_remote_symbol(RemoteName::new("origin")),
        RemoteRef {
            target: RefTarget::normal(leaf.id().clone()),
            state: RemoteRefState::New,
        },
    );
    set_wc(&mut tx, "reef-1", &b);
    set_wc(&mut tx, "reef-2", &b);
    fx.commit(tx, "setup").await;

    let abandoned = fx.abandon(&leaf).await;
    assert_eq!(abandoned.successor, None);
    assert!(!fx.visible(leaf.id()));
    assert!(fx.local_bookmark("local").is_absent());
    let remote = fx
        .head()
        .view()
        .get_remote_bookmark(RefName::new("remote").to_remote_symbol(RemoteName::new("origin")))
        .target
        .clone();
    assert_eq!(remote, RefTarget::normal(leaf.id().clone()));
    let effects = effects::operation_effects(&fx.head(), fx.head().operation(), 100)
        .await
        .unwrap();
    assert!(
        effects
            .changes
            .iter()
            .any(|change| change.kind == ChangeEffectKind::Abandoned
                && change.previous_commit_id == Some(hex(&leaf)))
    );

    // Mid-stack: descendants move onto its parents; working copies share
    // one new empty commit on them.
    fx.abandon(&b).await;
    let wc1 = fx.wc("reef-1").unwrap();
    assert_eq!(fx.wc("reef-2").as_ref(), Some(&wc1));
    let wc1 = fx.get(&wc1.hex().parse().unwrap()).await;
    assert_eq!(wc1.parent_ids(), [a.id().clone()]);
    assert_ne!(wc1.change_id(), b.change_id());
    let rebased = fx
        .head()
        .view()
        .heads()
        .iter()
        .map(|id| pollster::block_on(fx.head().store().get_commit_async(id)).unwrap())
        .find(|commit| commit.change_id() == c.change_id())
        .unwrap();
    assert_eq!(rebased.parent_ids(), [a.id().clone()]);
}

// 4
#[tokio::test]
async fn abandon_commit_resolves_divergence() {
    for backend in TestBackend::ALL {
        backend.announce();
        abandon_commit_resolves_divergence_on(backend).await;
    }
}

async fn abandon_commit_resolves_divergence_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", "base")], "base").await;
    let ours = new_commit(&mut tx, &[&base], &[("f", "ours")], "work").await;
    let theirs = same_change(&mut tx, ours.change_id(), &base, &[("f", "theirs")], "work").await;
    let child = new_commit(
        &mut tx,
        &[&theirs],
        &[("f", "theirs"), ("g", "child")],
        "child",
    )
    .await;
    bookmark(&mut tx, "bm", &theirs);
    set_wc(&mut tx, "reef-a", &ours);
    set_wc(&mut tx, "reef-b", &theirs);
    fx.commit(tx, "setup").await;

    let writable = fx.writable(&theirs).await.unwrap();
    assert!(writable.divergent);
    assert_eq!(writable.workspaces, ["reef-b"]);

    let abandoned = fx.abandon(&theirs).await;
    assert_eq!(abandoned.successor, Some(hex(&ours)));
    assert!(!fx.visible(theirs.id()));
    assert!(fx.visible(ours.id()));
    let info = reef_lib::jj::log::Describer::new(&fx.head(), &fx.scope())
        .unwrap()
        .describe(&hex(&ours))
        .await
        .unwrap();
    assert!(!info.divergent, "one visible commit left");
    let effects = effects::operation_effects(&fx.head(), fx.head().operation(), 100)
        .await
        .unwrap();
    assert!(
        effects
            .changes
            .iter()
            .any(|change| change.kind == ChangeEffectKind::Hidden
                && change.previous_commit_id == Some(hex(&theirs))),
        "{effects:?}"
    );
    assert_eq!(
        fx.local_bookmark("bm"),
        RefTarget::normal(ours.id().clone())
    );
    assert_eq!(fx.wc("reef-b").as_ref(), Some(ours.id()));
    let rebased = fx
        .head()
        .view()
        .heads()
        .iter()
        .map(|id| pollster::block_on(fx.head().store().get_commit_async(id)).unwrap())
        .find(|commit| commit.change_id() == child.change_id())
        .unwrap();
    assert_eq!(rebased.parent_ids(), [ours.id().clone()]);

    // Several candidates: the newest by committer time takes over, a tie
    // goes to the higher commit id, and one that descends from the
    // abandoned commit is skipped however new it is.
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", "base")], "base").await;
    let lost = new_commit(&mut tx, &[&base], &[("f", "0")], "w").await;
    let change = lost.change_id().clone();
    let older = at_time(&mut tx, &change, &base, "1", 1_000).await;
    let newer = at_time(&mut tx, &change, &base, "2", 3_000).await;
    let middle = at_time(&mut tx, &change, &base, "3", 2_000).await;
    let descendant = at_time(&mut tx, &change, &lost, "4", 9_000).await;
    fx.commit(tx, "setup").await;
    assert_eq!(newer.committer().timestamp.timestamp.0, 3_000, "times set");
    let abandoned = fx.abandon(&lost).await;
    assert_eq!(
        abandoned.successor,
        Some(hex(&newer)),
        "not {older:?}, {middle:?} or the descendant {descendant:?}"
    );
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", "base")], "base").await;
    let lost = new_commit(&mut tx, &[&base], &[("f", "0")], "w").await;
    let change = lost.change_id().clone();
    let one = at_time(&mut tx, &change, &base, "1", 5_000).await;
    let two = at_time(&mut tx, &change, &base, "2", 5_000).await;
    fx.commit(tx, "setup").await;
    let higher = if one.id().hex() > two.id().hex() {
        &one
    } else {
        &two
    };
    assert_eq!(
        fx.abandon(&lost).await.successor,
        Some(hex(higher)),
        "a tie"
    );

    // Only a descendant left: a plain abandon.
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", "base")], "base").await;
    let parent = new_commit(&mut tx, &[&base], &[("f", "1")], "w").await;
    same_change(&mut tx, parent.change_id(), &parent, &[("f", "2")], "w").await;
    fx.commit(tx, "setup").await;
    assert_eq!(fx.abandon(&parent).await.successor, None);
}

// 5
#[tokio::test]
async fn rewrites_refuse_immutable_and_hidden() {
    for backend in TestBackend::ALL {
        backend.announce();
        rewrites_refuse_immutable_and_hidden_on(backend).await;
    }
}

async fn rewrites_refuse_immutable_and_hidden_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let old = new_commit(&mut tx, &[], &[("a", "1")], "old").await;
    let tagged = new_commit(&mut tx, &[&old], &[("a", "2")], "tagged").await;
    tx.repo_mut()
        .set_local_tag_target(RefName::new("v1"), RefTarget::normal(tagged.id().clone()));
    let work = new_commit(&mut tx, &[&tagged], &[("a", "3")], "work").await;
    fx.commit(tx, "setup").await;
    fx.describe(&work, "rewritten").await.unwrap();

    let root = fx.head().store().root_commit();
    for commit in [&tagged, &old, &root] {
        let error = fx.writable(commit).await.unwrap_err();
        assert!(matches!(error, RewriteError::Immutable(_)), "{error:?}");
        assert_eq!(error.kind(), ErrorKind::Conflict);
    }
    let error = fx.writable(&work).await.unwrap_err();
    assert!(matches!(error, RewriteError::Hidden(_)), "{error:?}");

    // The expected id: full and current only.
    let head = fx.head();
    assert!(matches!(
        rewrite::parse_expected(&head, "abc"),
        Err(RewriteError::InvalidCommitId(_))
    ));
    assert_eq!(rewrite::parse_expected(&head, "").unwrap(), None);
    let stale = rewrite::parse_expected(&head, &work.id().hex()).unwrap();
    let current = fx.wc_free_head_of(work.change_id());
    let error = rewrite::writable(
        &head,
        &current.hex(),
        stale.as_ref(),
        &fx.scope(),
        &Destinations::none(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RewriteError::Mismatch { .. }), "{error:?}");
}

impl Fixture {
    /// The visible commit of `change`.
    fn wc_free_head_of(&self, change: &ChangeId) -> CommitId {
        let head = self.head();
        head.view()
            .heads()
            .iter()
            .find(|id| {
                pollster::block_on(head.store().get_commit_async(id))
                    .unwrap()
                    .change_id()
                    == change
            })
            .cloned()
            .unwrap()
    }
}

// #479: what landed on a destination other than trunk is landed for every
// write: under the local bookmark, and under a remote's side ahead of it;
// never what is only beside it. Trunk answers first, and trunk's remote
// side ahead of it stays writable as before.
#[tokio::test]
async fn a_destination_holds_what_landed_on_it() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_destination_holds_what_landed_on_it_on(backend).await;
    }
}

async fn a_destination_holds_what_landed_on_it_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let landed = new_commit(&mut tx, &[&base], &[("a", "2")], "landed").await;
    let ahead = new_commit(&mut tx, &[&landed], &[("a", "3")], "ahead").await;
    let beside = new_commit(&mut tx, &[&base], &[("b", "1")], "beside").await;
    let fetched = new_commit(&mut tx, &[&base], &[("c", "1")], "fetched").await;
    bookmark(&mut tx, "main", &base);
    set_remote(
        &mut tx,
        "main",
        "origin",
        RefTarget::normal(fetched.id().clone()),
    );
    bookmark(&mut tx, "release", &landed);
    set_remote(
        &mut tx,
        "release",
        "origin",
        RefTarget::normal(ahead.id().clone()),
    );
    fx.commit(tx, "setup").await;
    let head = fx.head();
    let release = Destinations::new(["release".to_owned(), "main".to_owned()]);
    let landed_head = async |commit: &Commit| {
        revset::immutable_head(&head, &release, &hex(commit))
            .await
            .unwrap()
    };
    let on = |name: &str| Some(ImmutableHead::Destination(name.to_owned()));
    assert_eq!(landed_head(&landed).await, on("release"));
    assert_eq!(landed_head(&ahead).await, on("release@origin"));
    assert_eq!(landed_head(&beside).await, None);
    assert_eq!(
        landed_head(&base).await,
        Some(ImmutableHead::Trunk("main".to_owned()))
    );
    assert_eq!(
        landed_head(&fetched).await,
        Some(ImmutableHead::Trunk("main@origin".to_owned()))
    );
    let none = revset::immutable_head(&head, &Destinations::none(), &hex(&landed)).await;
    assert_eq!(none.unwrap(), None, "no records: only trunk's history");

    let writable = async |commit: &Commit| {
        rewrite::writable(&head, &commit.id().hex(), None, &fx.scope(), &release).await
    };
    for (commit, side) in [(&landed, "release"), (&ahead, "release@origin")] {
        let error = writable(commit).await.unwrap_err();
        assert!(
            matches!(&error, RewriteError::Landed { head, .. } if head == side),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::Conflict);
    }
    for commit in [&base, &head.store().root_commit()] {
        let error = writable(commit).await.unwrap_err();
        assert!(matches!(error, RewriteError::Immutable(_)), "{error:?}");
    }
    writable(&beside).await.unwrap();
    writable(&fetched).await.unwrap();
}

// #564: a branch of a destination's name on a remote other than origin,
// such as a fork's, is not a side the write check protects: a fork's
// `release@alice` above the local `release` leaves that work writable,
// while `release@origin` still refuses.
#[tokio::test]
async fn a_fork_remotes_branch_of_a_destination_does_not_lock_its_work() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_fork_remotes_branch_of_a_destination_does_not_lock_its_work_on(backend).await;
    }
}

async fn a_fork_remotes_branch_of_a_destination_does_not_lock_its_work_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let landed = new_commit(&mut tx, &[&base], &[("a", "2")], "landed").await;
    let ahead = new_commit(&mut tx, &[&landed], &[("a", "3")], "ahead").await;
    let forked = new_commit(&mut tx, &[&landed], &[("f", "1")], "forked").await;
    bookmark(&mut tx, "release", &landed);
    set_remote(
        &mut tx,
        "release",
        "origin",
        RefTarget::normal(ahead.id().clone()),
    );
    set_remote(
        &mut tx,
        "release",
        "alice",
        RefTarget::normal(forked.id().clone()),
    );
    fx.commit(tx, "setup").await;
    let head = fx.head();
    let release = Destinations::new(["release".to_owned()]);
    let landed_head = revset::immutable_head(&head, &release, &hex(&forked))
        .await
        .unwrap();
    assert_eq!(landed_head, None);
    rewrite::writable(&head, &forked.id().hex(), None, &fx.scope(), &release)
        .await
        .unwrap();
    let error = rewrite::writable(&head, &ahead.id().hex(), None, &fx.scope(), &release)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, RewriteError::Landed { head, .. } if head == "release@origin"),
        "{error:?}"
    );
}

// #479, review: `trunk()` skips a conflicted `main` and picks `master`;
// what landed on `main` as a destination is still landed, every side.
#[tokio::test]
async fn a_conflicted_destination_trunk_skips_still_holds_what_landed() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_conflicted_destination_trunk_skips_still_holds_what_landed_on(backend).await;
    }
}

async fn a_conflicted_destination_trunk_skips_still_holds_what_landed_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let x = new_commit(&mut tx, &[&base], &[("x", "1")], "x").await;
    let y = new_commit(&mut tx, &[&base], &[("y", "1")], "y").await;
    bookmark(&mut tx, "master", &base);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::from_legacy_form([base.id().clone()], [x.id().clone(), y.id().clone()]),
    );
    fx.commit(tx, "main conflicted").await;
    let head = fx.head();
    assert_eq!(revset::trunk(&head).unwrap().bookmark, "master");
    let main = Destinations::new(["main".to_owned()]);
    for commit in [&x, &y] {
        assert_eq!(
            revset::immutable_head(&head, &main, &hex(commit))
                .await
                .unwrap(),
            Some(ImmutableHead::Destination("main".to_owned()))
        );
        let error = rewrite::writable(&head, &commit.id().hex(), None, &fx.scope(), &main)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RewriteError::Landed { head, .. } if head == "main"),
            "{error:?}"
        );
    }
}

/// The same when the candidate `trunk()` falls back to is the conflicted
/// bookmark's own remote side.
#[tokio::test]
async fn a_conflicted_destination_under_its_remote_trunk_holds_what_landed() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_conflicted_destination_under_its_remote_trunk_holds_what_landed_on(backend).await;
    }
}

async fn a_conflicted_destination_under_its_remote_trunk_holds_what_landed_on(
    backend: TestBackend,
) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let x = new_commit(&mut tx, &[&base], &[("x", "1")], "x").await;
    let y = new_commit(&mut tx, &[&base], &[("y", "1")], "y").await;
    tx.repo_mut().set_remote_bookmark(
        RefName::new("main").to_remote_symbol(RemoteName::new("origin")),
        RemoteRef {
            target: RefTarget::normal(base.id().clone()),
            state: RemoteRefState::Tracked,
        },
    );
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::from_legacy_form([base.id().clone()], [x.id().clone(), y.id().clone()]),
    );
    fx.commit(tx, "main conflicted").await;
    let head = fx.head();
    assert_eq!(revset::trunk(&head).unwrap().bookmark, "main@origin");
    let main = Destinations::new(["main".to_owned()]);
    for commit in [&x, &y] {
        assert_eq!(
            revset::immutable_head(&head, &main, &hex(commit))
                .await
                .unwrap(),
            Some(ImmutableHead::Destination("main".to_owned()))
        );
    }
}

// 6
#[tokio::test]
async fn revert_operation() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_operation_on(backend).await;
    }
}

async fn revert_operation_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    let other = new_commit(&mut tx, &[], &[("o", "1")], "other").await;
    let leaf = new_commit(&mut tx, &[&a], &[("a", "1"), ("l", "1")], "leaf").await;
    bookmark(&mut tx, "bm", &a);
    set_wc(&mut tx, "reef-1", &a);
    fx.commit(tx, "setup").await;

    // A describe, then a later describe of another change, then the first
    // reverted: only what it touched goes back.
    let described = fx.describe(&a, "renamed").await.unwrap();
    let describe_op = described.op_id.clone();
    let other_described = fx.describe(&other, "other renamed").await.unwrap();
    let reverted = fx.revert(&describe_op).await.unwrap().unwrap();
    let a_now = fx.wc("reef-1").unwrap();
    assert_eq!(
        fx.get(&a_now.hex().parse().unwrap()).await.description(),
        "a"
    );
    assert_eq!(fx.local_bookmark("bm"), RefTarget::normal(a_now.clone()));
    assert!(
        fx.visible(&id(&other_described.commit_id)),
        "the later describe stays"
    );
    // Reverting the revert re-applies; reverting it again is superseded.
    fx.revert(&reverted.op_id).await.unwrap().unwrap();
    let again = fx.wc("reef-1").unwrap();
    assert_eq!(
        fx.get(&again.hex().parse().unwrap()).await.description(),
        "renamed\n"
    );
    let error = fx.revert(&reverted.op_id).await.unwrap_err();
    assert!(matches!(error, UndoError::Superseded { .. }), "{error:?}");

    // A plain abandon, reverted, brings the commit back (the describes
    // rebased the leaf).
    let leaf = fx.wc_free_head_of(leaf.change_id());
    let leaf = fx.get(&leaf.hex().parse().unwrap()).await;
    let abandon = fx.abandon(&leaf).await;
    assert!(!fx.visible(leaf.id()));
    fx.revert(&abandon.op_id).await.unwrap().unwrap();
    assert!(fx.visible(leaf.id()));

    // A resolving abandon, reverted, makes the change divergent again.
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("f", "base")], "base").await;
    let ours = new_commit(&mut tx, &[&base], &[("f", "ours")], "work").await;
    let theirs = same_change(&mut tx, ours.change_id(), &base, &[("f", "theirs")], "work").await;
    set_wc(&mut tx, "reef-b", &theirs);
    fx.commit(tx, "setup").await;
    let resolved = fx.abandon(&theirs).await;
    assert_eq!(fx.wc("reef-b").as_ref(), Some(ours.id()));
    fx.revert(&resolved.op_id).await.unwrap().unwrap();
    assert!(fx.visible(theirs.id()));
    assert_eq!(fx.wc("reef-b").as_ref(), Some(theirs.id()));
}

// 19
#[tokio::test]
async fn revert_reports_dependents_built_on_it() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_reports_dependents_built_on_it_on(backend).await;
    }
}

async fn revert_reports_dependents_built_on_it_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    let b = new_commit(&mut tx, &[&a1], &[("a", "1"), ("b", "1")], "b").await;
    fx.commit(tx, "b on a").await;
    let b_before = b.id().clone();
    assert_eq!(fx.wc_free_head_of(b.change_id()), b_before);

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    // The change the operation rewrote is back at its old commit.
    assert!(fx.visible(a0.id()));
    assert!(!fx.visible(a1.id()));
    // The change built on it was rebased onto the restored commit: a new
    // commit, with A0 as its parent.
    let b_after = fx.wc_free_head_of(b.change_id());
    assert_ne!(b_after, b_before);
    let b_after_commit = fx.get(&b_after.hex().parse().unwrap()).await;
    assert_eq!(b_after_commit.parent_ids(), [a0.id().clone()]);
    // Its own diff is kept, and it lost what the undone operation wrote.
    let (b_before, b_after): (CommitIdHex, CommitIdHex) = (
        b_before.hex().parse().unwrap(),
        b_after.hex().parse().unwrap(),
    );
    let a0_hex: CommitIdHex = a0.id().hex().parse().unwrap();
    assert_eq!(
        file_value(&fx, &b_after, "b").await,
        file_value(&fx, &b_before, "b").await
    );
    assert_eq!(
        file_value(&fx, &b_after, "a").await,
        file_value(&fx, &a0_hex, "a").await
    );
    // It is reported, named with the change below it and both commits, and
    // the undo's attribute lists it.
    assert_eq!(reverted.dependents.len(), 1, "{:?}", reverted.dependents);
    let dependent = &reverted.dependents[0];
    assert_eq!(dependent.change, b.change_id().hex());
    assert_eq!(dependent.below, a0.change_id().hex());
    assert_eq!(dependent.from, b_before.to_string());
    assert_eq!(dependent.to, b_after.to_string());
    assert!(!dependent.conflicted);
    let attributes = fx.attributes();
    let attr = attributes
        .get(oplog::ATTR_UNDO)
        .and_then(|value| oplog::UndoAttr::decode(value));
    assert_eq!(attr.map(|attr| attr.dependents), Some(reverted.dependents));
}

// 20
#[tokio::test]
async fn revert_restores_what_it_rebased_itself() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_restores_what_it_rebased_itself_on(backend).await;
    }
}

async fn revert_restores_what_it_rebased_itself_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    let b0 = new_commit(&mut tx, &[&a0], &[("a", "0"), ("b", "0")], "b").await;
    fx.commit(tx, "a and b").await;
    // One operation rewrites a and rebases b onto it.
    let mut tx = fx.tx();
    amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    assert_ne!(fx.wc_free_head_of(b0.change_id()), b0.id().clone());

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    assert_eq!(fx.wc_free_head_of(b0.change_id()), b0.id().clone());
    assert!(reverted.dependents.is_empty(), "{:?}", reverted.dependents);
}

// 22
#[tokio::test]
async fn empty_children_are_not_dependents() {
    for backend in TestBackend::ALL {
        backend.announce();
        empty_children_are_not_dependents_on(backend).await;
    }
}

async fn empty_children_are_not_dependents_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    let empty = new_commit(&mut tx, &[&a1], &[("a", "1")], "empty").await;
    fx.commit(tx, "empty on a").await;

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    assert_ne!(fx.wc_free_head_of(empty.change_id()), empty.id().clone());
    assert!(reverted.dependents.is_empty(), "{:?}", reverted.dependents);
}

// An empty change moves with no mark, and a change above it still names
// the nearest written change below.
#[tokio::test]
async fn empty_children_pass_their_below_up() {
    for backend in TestBackend::ALL {
        backend.announce();
        empty_children_pass_their_below_up_on(backend).await;
    }
}

async fn empty_children_pass_their_below_up_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    let empty = new_commit(&mut tx, &[&a1], &[("a", "1")], "empty").await;
    let c = new_commit(&mut tx, &[&empty], &[("a", "1"), ("c", "1")], "c").await;
    fx.commit(tx, "empty and c on a").await;
    let c_before = c.id().clone();

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    let below: Vec<(String, String)> = reverted
        .dependents
        .iter()
        .map(|dependent| (dependent.change.clone(), dependent.below.clone()))
        .collect();
    assert_eq!(
        below,
        [(c.change_id().hex(), a0.change_id().hex())],
        "only C is a dependent, below A"
    );
    let c_after = fx.wc_free_head_of(c.change_id());
    assert_ne!(c_after, c_before);
    let (c_before, c_after): (CommitIdHex, CommitIdHex) = (
        c_before.hex().parse().unwrap(),
        c_after.hex().parse().unwrap(),
    );
    assert_eq!(
        file_value(&fx, &c_after, "c").await,
        file_value(&fx, &c_before, "c").await,
        "C keeps its own diff"
    );
    let a0_hex: CommitIdHex = a0.id().hex().parse().unwrap();
    assert_eq!(
        file_value(&fx, &c_after, "a").await,
        file_value(&fx, &a0_hex, "a").await,
        "C loses what the undo took back"
    );
    assert!(
        reverted
            .dependents
            .iter()
            .all(|dependent| dependent.change != empty.change_id().hex())
    );
}

// 23
#[tokio::test]
async fn dependents_name_the_nearest_written_change() {
    for backend in TestBackend::ALL {
        backend.announce();
        dependents_name_the_nearest_written_change_on(backend).await;
    }
}

async fn dependents_name_the_nearest_written_change_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    let b = new_commit(&mut tx, &[&a1], &[("a", "1"), ("b", "1")], "b").await;
    let c = new_commit(&mut tx, &[&b], &[("a", "1"), ("b", "1"), ("c", "1")], "c").await;
    fx.commit(tx, "b and c on a").await;

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    let below: Vec<(String, String)> = reverted
        .dependents
        .iter()
        .map(|dependent| (dependent.change.clone(), dependent.below.clone()))
        .collect();
    assert_eq!(
        below,
        [
            (b.change_id().hex(), a0.change_id().hex()),
            (c.change_id().hex(), a0.change_id().hex()),
        ]
    );
}

// A divergent change moves twice; it is one dependent, so the record's
// one row per change holds.
#[tokio::test]
async fn a_divergent_change_is_one_dependent() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_divergent_change_is_one_dependent_on(backend).await;
    }
}

async fn a_divergent_change_is_one_dependent_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    let b = new_commit(&mut tx, &[&a1], &[("a", "1"), ("b", "1")], "b").await;
    let second = same_change(
        &mut tx,
        b.change_id(),
        &a1,
        &[("a", "1"), ("b", "2")],
        "b, divergent",
    )
    .await;
    fx.commit(tx, "divergent b on a").await;
    assert!(fx.visible(b.id()) && fx.visible(second.id()));

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    assert_eq!(reverted.dependents.len(), 1, "{:?}", reverted.dependents);
    assert_eq!(reverted.dependents[0].change, b.change_id().hex());
    assert_eq!(reverted.dependents[0].below, a0.change_id().hex());
}

// 24
#[tokio::test]
async fn a_dependent_that_no_longer_applies_is_conflicted() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_dependent_that_no_longer_applies_is_conflicted_on(backend).await;
    }
}

async fn a_dependent_that_no_longer_applies_is_conflicted_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    new_commit(&mut tx, &[&a1], &[("a", "2")], "b edits a").await;
    fx.commit(tx, "b on a").await;

    let reverted = fx.revert(&rewrite).await.unwrap().unwrap();

    assert_eq!(reverted.dependents.len(), 1);
    let dependent = &reverted.dependents[0];
    assert!(dependent.conflicted);
    let commit = fx.get(&dependent.to.parse().unwrap()).await;
    assert!(commit.has_conflict());
}

// 25
#[tokio::test]
async fn too_many_dependents_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        too_many_dependents_is_refused_on(backend).await;
    }
}

async fn too_many_dependents_is_refused_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    fx.commit(tx, "a").await;
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let mut tx = fx.tx();
    for n in 0..=undo::MAX_DEPENDENTS {
        let file = format!("f{n}");
        new_commit(
            &mut tx,
            &[&a1],
            &[("a", "1"), (file.as_str(), "x")],
            "child",
        )
        .await;
    }
    fx.commit(tx, "children").await;
    let before = fx.op();

    match fx.revert(&rewrite).await.unwrap_err() {
        UndoError::NotUndoable { why, .. } => {
            assert_eq!(why, "it would rebase more than 256 changes built on it");
        }
        error => panic!("{error:?}"),
    }
    assert_eq!(fx.op(), before, "the refusal wrote no operation");
    assert!(fx.visible(a1.id()), "nothing was taken back");
}

// 26
#[tokio::test]
async fn find_undos_finds_by_id() {
    for backend in TestBackend::ALL {
        backend.announce();
        find_undos_finds_by_id_on(backend).await;
    }
}

async fn find_undos_finds_by_id_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    let other = new_commit(&mut tx, &[], &[("o", "1")], "other").await;
    fx.commit(tx, "setup").await;
    let described = fx.describe(&a, "renamed").await.unwrap();
    let other_described = fx.describe(&other, "other renamed").await.unwrap();
    let mut found = BTreeSet::new();
    for (op, id) in [
        (&described.op_id, "und_0123456789abcdef"),
        (&other_described.op_id, "und_fedcba9876543210"),
    ] {
        found.insert(id.to_owned());
        let undo =
            meta(OpKind::Undo).undo(oplog::UndoAttr::new("agent", "own").with_id(id.to_owned()));
        fx.repo
            .revert_operation(op, &undo, &Landings::default())
            .await
            .unwrap()
            .unwrap();
    }
    found.insert("und_00000000000000ff".to_owned());

    let undos = undo::find_undos(&fx.head(), &found, SystemTime::UNIX_EPOCH)
        .await
        .unwrap();

    assert_eq!(undos.len(), 2);
    assert_eq!(
        undos["und_0123456789abcdef"].1.id.as_deref(),
        Some("und_0123456789abcdef")
    );
    assert_eq!(
        undos["und_fedcba9876543210"].1.id.as_deref(),
        Some("und_fedcba9876543210")
    );
    assert_eq!(undos["und_0123456789abcdef"].1.actor, "agent");
}

// R3.26 step 0: an operation that rebased a change itself, which its owner
// then wrote, is refused as superseded. This stays true after PR 2.
#[tokio::test]
async fn undo_today_refuses_a_rebased_change_written_since() {
    for backend in TestBackend::ALL {
        backend.announce();
        undo_today_refuses_a_rebased_change_written_since_on(backend).await;
    }
}

async fn undo_today_refuses_a_rebased_change_written_since_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a0 = new_commit(&mut tx, &[], &[("a", "0")], "a").await;
    let b0 = new_commit(&mut tx, &[&a0], &[("a", "0"), ("b", "0")], "b").await;
    fx.commit(tx, "a and b").await;

    // One operation rewrites a and rebases b onto it.
    let mut tx = fx.tx();
    let a1 = amend(&mut tx, &a0, &[("a", "1")], "a, changed").await;
    let rewrite = fx.commit(tx, "rewrite a").await;
    let b1 = fx.wc_free_head_of(b0.change_id());
    let b1_commit = fx.get(&b1.hex().parse().unwrap()).await;
    assert_eq!(b1_commit.parent_ids(), [a1.id().clone()]);

    // Its owner writes it since.
    let mut tx = fx.tx();
    amend(&mut tx, &b1_commit, &[("a", "1"), ("b", "2")], "b, changed").await;
    fx.commit(tx, "rewrite b").await;

    match fx.revert(&rewrite).await.unwrap_err() {
        UndoError::Superseded { what, .. } => {
            assert_eq!(what, format!("commit {} it made visible", b1.hex()));
        }
        error => panic!("{error:?}"),
    }
}

// R3.26: an undo's operation records who undid it and on whose authority.
#[tokio::test]
async fn an_undo_records_who_undid_it() {
    for backend in TestBackend::ALL {
        backend.announce();
        an_undo_records_who_undid_it_on(backend).await;
    }
}

async fn an_undo_records_who_undid_it_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    fx.commit(tx, "setup").await;
    let described = fx.describe(&a, "renamed").await.unwrap();
    let undo = meta(OpKind::Undo).undo(oplog::UndoAttr::new("agent", "own"));
    fx.repo
        .revert_operation(&described.op_id, &undo, &Landings::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fx.attributes().get(oplog::ATTR_UNDO).map(String::as_str),
        Some(r#"{"format":1,"actor":"agent","scope":"own"}"#)
    );
}

// 7
#[tokio::test]
async fn revert_refusals() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_refusals_on(backend).await;
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one repository walked through every refusal in turn"
)]
async fn revert_refusals_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let a = new_commit(&mut tx, &[], &[("a", "1")], "a").await;
    bookmark(&mut tx, "bm", &a);
    set_wc(&mut tx, "reef-1", &a);
    fx.commit(tx, "setup").await;
    let not_undoable = |error: UndoError| {
        assert!(matches!(error, UndoError::NotUndoable { .. }), "{error:?}");
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
    };

    let root: OperationIdHex = fx
        .head()
        .op_store()
        .root_operation_id()
        .hex()
        .parse()
        .unwrap();
    not_undoable(fx.revert(&root).await.unwrap_err());

    // Creates, moves, restores and forgets.
    let (dir, state) = (fx.dir.path().join("ws-x"), fx.dir.path().join("wc-x"));
    std::fs::create_dir(&dir).unwrap();
    let (ws, create_op) = fx
        .repo
        .create_workspace(
            "reef-x",
            &dir,
            &state,
            StartPoint::NewOn(hex(&a)),
            &meta(OpKind::CreateWorkspace),
        )
        .await
        .unwrap();
    drop(ws);
    not_undoable(fx.revert(&create_op).await.unwrap_err());
    let moved = fx
        .repo
        .move_pointer(
            "reef-x",
            StartPoint::Edit(hex(&a)),
            &meta(OpKind::MoveWorkspace),
        )
        .await
        .unwrap();
    not_undoable(fx.revert(moved.op_id.as_ref().unwrap()).await.unwrap_err());
    let restored = fx
        .repo
        .restore_pointer("reef-x", &moved.from, false, &meta(OpKind::MoveWorkspace))
        .await
        .unwrap();
    not_undoable(fx.revert(&restored).await.unwrap_err());
    let forgot = fx
        .repo
        .forget_workspace("reef-x", &meta(OpKind::ReleaseWorkspace))
        .await
        .unwrap();
    not_undoable(fx.revert(&forgot).await.unwrap_err());

    // A merge of concurrent operations.
    let base = fx.head();
    let mut one = base.start_transaction();
    new_commit(&mut one, &[], &[("x", "1")], "x").await;
    one.repo_mut().rebase_descendants().await.unwrap();
    one.commit("one").await.unwrap();
    let mut two = base.start_transaction();
    new_commit(&mut two, &[], &[("y", "1")], "y").await;
    two.repo_mut().rebase_descendants().await.unwrap();
    two.commit("two").await.unwrap();
    let merged = fx.head().loader().load_at_head(None).await.unwrap();
    fx.repo.set_head(merged);
    assert!(fx.head().operation().parent_ids().len() > 1);
    let merge_op = fx.op();
    not_undoable(fx.revert(&merge_op).await.unwrap_err());

    // Written and never published.
    let mut tx = fx.tx();
    new_commit(&mut tx, &[], &[("z", "1")], "z").await;
    tx.repo_mut().rebase_descendants().await.unwrap();
    let unpublished = tx.write("unpublished").await.unwrap();
    let unpublished: OperationIdHex = unpublished.operation().id().hex().parse().unwrap();
    let error = fx.revert(&unpublished).await.unwrap_err();
    assert!(matches!(error, UndoError::NotInHistory(_)), "{error:?}");
    assert_eq!(error.kind(), ErrorKind::Conflict);

    // Superseded: a describe rewritten again; a bookmark moved later; a
    // working copy moved later.
    let first = fx.describe(&a, "one").await.unwrap();
    let a1 = fx.get(&first.commit_id).await;
    fx.describe(&a1, "two").await.unwrap();
    let error = fx.revert(&first.op_id).await.unwrap_err();
    assert!(matches!(error, UndoError::Superseded { .. }), "{error:?}");

    let mut tx = fx.tx();
    let b = new_commit(&mut tx, &[], &[("b", "1")], "b").await;
    let c = new_commit(&mut tx, &[], &[("c", "1")], "c").await;
    set_wc(&mut tx, "reef-2", &c);
    fx.commit(tx, "b and c").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "moving", &b);
    set_wc(&mut tx, "reef-2", &b);
    let marked = fx.commit(tx, "mark b").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "moving", &c);
    fx.commit(tx, "move the bookmark").await;
    match fx.revert(&marked).await.unwrap_err() {
        UndoError::Superseded { what, .. } => assert!(what.contains("bookmark moving"), "{what}"),
        error => panic!("{error:?}"),
    }
    let mut tx = fx.tx();
    bookmark(&mut tx, "moving", &b);
    fx.commit(tx, "move it back").await;
    let mut tx = fx.tx();
    set_wc(&mut tx, "reef-2", &c);
    fx.commit(tx, "move the working copy").await;
    match fx.revert(&marked).await.unwrap_err() {
        UndoError::Superseded { what, .. } => assert!(what.contains("reef-2"), "{what}"),
        error => panic!("{error:?}"),
    }

    // An abandon whose commit a later operation made visible again.
    let abandoned = fx.abandon(&c).await;
    let mut tx = fx.tx();
    tx.repo_mut().add_head(&c).await.unwrap();
    fx.commit(tx, "bring c back").await;
    let error = fx.revert(&abandoned.op_id).await.unwrap_err();
    assert!(matches!(error, UndoError::Superseded { .. }), "{error:?}");

    // The plan lists the working copies the revert moves.
    let on = fx.wc("reef-2").unwrap();
    let on = fx.get(&on.hex().parse().unwrap()).await;
    let described = fx.describe(&on, "renamed").await.unwrap();
    let plan = undo::plan_revert(&fx.head(), &described.op_id, false, &Landings::default())
        .await
        .unwrap();
    assert!(plan.workspaces.contains(&"reef-2".to_owned()), "{plan:?}");
}

// R3.47 (S-348): an operation whose commit is on `trunk()`'s history, or a
// landing destination's, is never reverted; a review branch's is.
#[tokio::test]
async fn revert_never_moves_a_landed_history() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_never_moves_a_landed_history_on(backend).await;
    }
}

async fn revert_never_moves_a_landed_history_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    bookmark(&mut tx, "release", &base);
    fx.commit(tx, "setup").await;
    let make = async |fx: &mut Fixture, on: &Commit, name: &str| {
        let mut tx = fx.tx();
        let made = new_commit(&mut tx, &[on], &[("a", "1"), (name, "1")], name).await;
        let op = fx.commit(tx, name).await;
        (made, op)
    };
    let set = async |fx: &mut Fixture, name: &str, commit: &Commit| {
        let mut tx = fx.tx();
        bookmark(&mut tx, name, commit);
        fx.commit(tx, "bookmark set").await;
    };

    let (landed, landed_op) = make(&mut fx, &base, "landed").await;
    let (on_top, on_top_op) = make(&mut fx, &landed, "on_top").await;
    set(&mut fx, "main", &on_top).await;
    for op in [&landed_op, &on_top_op] {
        let error = undo::plan_revert(&fx.head(), op, false, &Landings::default())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, UndoError::Landed { bookmark, .. } if bookmark == "main"),
            "{error:?}"
        );
        let error = fx.revert(op).await.unwrap_err();
        assert!(matches!(error, UndoError::Landed { .. }), "{error:?}");
    }
    assert_eq!(
        fx.local_bookmark("main"),
        RefTarget::normal(on_top.id().clone())
    );

    // A destination in conflict, one side on the commit, counts too.
    let (fix, fix_op) = make(&mut fx, &base, "fix").await;
    let (other, _) = make(&mut fx, &base, "other").await;
    let mut tx = fx.tx();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("release"),
        RefTarget::from_legacy_form([base.id().clone()], [other.id().clone(), fix.id().clone()]),
    );
    fx.commit(tx, "conflicted release").await;
    let error = fx
        .repo
        .revert_operation(&fix_op, &meta(OpKind::Undo), &destinations(&["release"]))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { bookmark, .. } if bookmark == "release"),
        "{error:?}"
    );

    // With no destinations, the revert moves the side; a review branch's
    // commit is reverted.
    fx.revert(&fix_op).await.unwrap().unwrap();
    assert!(!fx.visible(fix.id()));
    let (next, next_op) = make(&mut fx, &on_top, "next").await;
    set(&mut fx, "review", &next).await;
    fx.revert(&next_op).await.unwrap().unwrap();
    assert!(!fx.visible(next.id()));
    assert_eq!(
        fx.local_bookmark("main"),
        RefTarget::normal(on_top.id().clone())
    );
}

// 20. `check_revert` (#480) refuses what `revert_operation` refuses, over
// the scenes of the `revert_*` tests, and writes no operation.
#[tokio::test]
async fn check_revert_refuses_what_revert_refuses() {
    for backend in TestBackend::ALL {
        backend.announce();
        check_revert_refuses_what_revert_refuses_on(backend).await;
    }
}

async fn check_revert_refuses_what_revert_refuses_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;

    // Each scene: the plan and the undo refuse the same kind, and the plan
    // writes nothing.
    let same = async |fx: &mut Fixture, op: &OperationIdHex, landings: &Landings| {
        let before = fx.op();
        let checked = undo::check_revert(&fx.head(), op, false, landings).await;
        assert_eq!(fx.op(), before, "check_revert wrote an operation");
        let reverted = fx
            .repo
            .revert_operation(op, &meta(OpKind::Undo), landings)
            .await;
        let kind = |error: &UndoError| error.kind();
        assert_eq!(
            checked.as_ref().err().map(kind),
            reverted.as_ref().err().map(kind),
            "{op}: the plan {checked:?}, the undo {reverted:?}"
        );
        assert!(
            reverted.is_err(),
            "{op} was reverted, not refused: {reverted:?}"
        );
    };

    // The root operation.
    let root: OperationIdHex = fx
        .head()
        .op_store()
        .root_operation_id()
        .hex()
        .parse()
        .unwrap();
    same(&mut fx, &root, &Landings::default()).await;

    // Written and never published.
    let mut tx = fx.tx();
    new_commit(&mut tx, &[], &[("u", "1")], "unpublished").await;
    let unpublished = tx.write("unpublished").await.unwrap();
    let unpublished: OperationIdHex = unpublished.operation().id().hex().parse().unwrap();
    same(&mut fx, &unpublished, &Landings::default()).await;

    // A commit it made is on `main` now.
    let mut tx = fx.tx();
    let landed = new_commit(&mut tx, &[&base], &[("a", "1"), ("l", "1")], "landed").await;
    let landed_op = fx.commit(tx, "make landed").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &landed);
    fx.commit(tx, "land it").await;
    same(&mut fx, &landed_op, &Landings::default()).await;

    // It moved a protected bookmark onto a commit not under where it was.
    let mut tx = fx.tx();
    let on = new_commit(&mut tx, &[&base], &[("a", "1"), ("b", "1")], "b").await;
    let on_op = fx.commit(tx, "make b").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &on);
    fx.commit(tx, "set main to b").await;
    same(&mut fx, &on_op, &Landings::default()).await;

    // Something it changed changed again since.
    let mut tx = fx.tx();
    let c = new_commit(&mut tx, &[&base], &[("c", "1")], "c").await;
    fx.commit(tx, "make c").await;
    let first = fx.describe(&c, "one").await.unwrap();
    let c1 = fx.get(&first.commit_id).await;
    fx.describe(&c1, "two").await.unwrap();
    same(&mut fx, &first.op_id, &Landings::default()).await;

    // A review branch's commit is undone, and its plan is quiet too.
    let mut tx = fx.tx();
    let review = new_commit(&mut tx, &[&base], &[("r", "1")], "review").await;
    let review_op = fx.commit(tx, "make review").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "review", &review);
    fx.commit(tx, "mark review").await;
    let before = fx.op();
    let plan = undo::check_revert(&fx.head(), &review_op, false, &Landings::default())
        .await
        .unwrap();
    assert!(plan.workspaces.is_empty(), "{plan:?}");
    assert_eq!(fx.op(), before, "check_revert wrote an operation");
}

// 21. #480: a landing a person took back by hand still blocks the undo, and
// the refusal says the bookmark no longer holds the commit.
#[tokio::test]
async fn a_landing_taken_back_by_hand_is_moved_off() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_landing_taken_back_by_hand_is_moved_off_on(backend).await;
    }
}

async fn a_landing_taken_back_by_hand_is_moved_off_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;
    let mut tx = fx.tx();
    let made = new_commit(&mut tx, &[&base], &[("a", "1"), ("l", "1")], "landed").await;
    let op = fx.commit(tx, "make it").await;
    let landings = Landings {
        destinations: Destinations::new(["main".to_owned()]),
        landed: vec![("main".to_owned(), hex(&made))],
    };

    // `main` still holds it: the landing is where it landed.
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &made);
    fx.commit(tx, "land it").await;
    let error = undo::check_revert(&fx.head(), &op, false, &landings)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            UndoError::Landed {
                moved_off: false,
                ..
            }
        ),
        "{error:?}"
    );

    // Moved back by hand: only the recorded landed head holds it.
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "move it back").await;
    for error in [
        undo::check_revert(&fx.head(), &op, false, &landings)
            .await
            .unwrap_err(),
        fx.repo
            .revert_operation(&op, &meta(OpKind::Undo), &landings)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(&error, UndoError::Landed { moved_off: true, bookmark, .. } if bookmark == "main"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "operation {op} cannot be undone: it would take back commit {}, which landed on main and was later taken off it by hand",
                hex(&made)
            )
        );
    }

    // The bookmark branch: an operation moved `main` onto a commit by hand,
    // and `main` was moved back after it. `moved_off` says so there too.
    let mut tx = fx.tx();
    let set = new_commit(&mut tx, &[&base], &[("a", "1"), ("b", "1")], "set by hand").await;
    bookmark(&mut tx, "main", &set);
    let set_op = fx.commit(tx, "jj bookmark set main").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "move it back again").await;
    let error = undo::check_revert(&fx.head(), &set_op, false, &landings)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { moved_off: true, bookmark, .. } if bookmark == "main"),
        "{error:?}"
    );
}

fn set_remote(tx: &mut Transaction, name: &str, remote: &str, target: RefTarget) {
    tx.repo_mut().set_remote_bookmark(
        RefName::new(name).to_remote_symbol(RemoteName::new(remote)),
        RemoteRef {
            target,
            state: RemoteRefState::Tracked,
        },
    );
}

/// A fixture whose `main` and `main@origin` were at `base`, then an
/// operation that made `c` on it, then a landing of `l` on local `main`:
/// local `main` is an ancestor of nothing `origin` gets next.
async fn diverged_trunk(backend: TestBackend) -> (Fixture, Commit, Commit, OperationIdHex) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    set_remote(
        &mut tx,
        "main",
        "origin",
        RefTarget::normal(base.id().clone()),
    );
    fx.commit(tx, "setup").await;
    let mut tx = fx.tx();
    let c = new_commit(&mut tx, &[&base], &[("a", "1"), ("c", "1")], "c").await;
    let c_op = fx.commit(tx, "agent makes c").await;
    let mut tx = fx.tx();
    let l = new_commit(&mut tx, &[&base], &[("a", "1"), ("l", "1")], "l").await;
    bookmark(&mut tx, "main", &l);
    fx.commit(tx, "local landing").await;
    (fx, base, c, c_op)
}

fn remote_target(fx: &Fixture, name: &str, remote: &str) -> RefTarget {
    fx.head()
        .view()
        .get_remote_bookmark(RefName::new(name).to_remote_symbol(RemoteName::new(remote)))
        .target
        .clone()
}

// R3.47 (S-348), review of #470 N1: trunk's remote-tracking bookmark
// protects its history whether or not local `main` is behind it, as when
// the forge fast-forwarded or merged a commit while `main` landed locally.
// Every remote counts, and every side of a conflicted one; a published
// review branch does not.
#[tokio::test]
async fn revert_keeps_trunks_remote_history() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_keeps_trunks_remote_history_on(backend).await;
    }
}

async fn revert_keeps_trunks_remote_history_on(backend: TestBackend) {
    // Trunk's remotes count with no landing recorded.
    let refused = async |fx: &mut Fixture, op: &OperationIdHex, bookmark: &str| {
        let plan = undo::plan_revert(&fx.head(), op, false, &Landings::default()).await;
        assert!(
            matches!(&plan, Err(UndoError::Landed { bookmark: b, .. }) if b == bookmark),
            "{plan:?}"
        );
        let error = fx
            .repo
            .revert_operation(op, &meta(OpKind::Undo), &Landings::default())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, UndoError::Landed { bookmark: b, .. } if b == bookmark),
            "{error:?}"
        );
    };

    // The forge fast-forwarded main to c.
    let (mut fx, _, c, c_op) = diverged_trunk(backend).await;
    let mut tx = fx.tx();
    set_remote(&mut tx, "main", "origin", RefTarget::normal(c.id().clone()));
    fx.commit(tx, "fetch").await;
    refused(&mut fx, &c_op, "main@origin").await;
    assert!(fx.visible(c.id()));
    assert_eq!(
        remote_target(&fx, "main", "origin"),
        RefTarget::normal(c.id().clone())
    );

    // The forge merged c.
    let (mut fx, base, c, c_op) = diverged_trunk(backend).await;
    let mut tx = fx.tx();
    let merged = new_commit(&mut tx, &[&base, &c], &[("a", "1"), ("c", "1")], "merge").await;
    set_remote(
        &mut tx,
        "main",
        "origin",
        RefTarget::normal(merged.id().clone()),
    );
    fx.commit(tx, "fetch").await;
    refused(&mut fx, &c_op, "main@origin").await;
    assert!(fx.visible(c.id()));

    // Another remote, conflicted, c on one side.
    let (mut fx, base, c, c_op) = diverged_trunk(backend).await;
    let mut tx = fx.tx();
    let other = new_commit(&mut tx, &[&base], &[("a", "1"), ("o", "1")], "other").await;
    set_remote(
        &mut tx,
        "main",
        "upstream",
        RefTarget::from_legacy_form([base.id().clone()], [other.id().clone(), c.id().clone()]),
    );
    fx.commit(tx, "fetch upstream").await;
    refused(&mut fx, &c_op, "main@upstream").await;

    // A review branch published to origin is not landed.
    let mut tx = fx.tx();
    let review = new_commit(&mut tx, &[&base], &[("a", "1"), ("r", "1")], "review").await;
    let review_op = fx.commit(tx, "agent makes review").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "reef/review", &review);
    set_remote(
        &mut tx,
        "reef/review",
        "origin",
        RefTarget::normal(review.id().clone()),
    );
    fx.commit(tx, "publish").await;
    fx.repo
        .revert_operation(&review_op, &meta(OpKind::Undo), &destinations(&["main"]))
        .await
        .unwrap()
        .unwrap();
    assert!(!fx.visible(review.id()));

    // So does a destination's remote, with no local bookmark.
    let (mut fx, _, c, c_op) = diverged_trunk(backend).await;
    let mut tx = fx.tx();
    set_remote(
        &mut tx,
        "release",
        "origin",
        RefTarget::normal(c.id().clone()),
    );
    fx.commit(tx, "fetch release").await;
    let error = fx
        .repo
        .revert_operation(&c_op, &meta(OpKind::Undo), &destinations(&["release"]))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { bookmark, .. } if bookmark == "release@origin"),
        "{error:?}"
    );
}

// R3.47 (S-348), review of #470 round 2 F1: an operation that only moved
// trunk forward, a landing made outside Reef, is never reverted; one that
// moved it back, or moved a review branch, is.
#[tokio::test]
async fn revert_keeps_a_bookmark_moved_onto_trunk() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_keeps_a_bookmark_moved_onto_trunk_on(backend).await;
    }
}

async fn revert_keeps_a_bookmark_moved_onto_trunk_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;
    let mut tx = fx.tx();
    let c = new_commit(&mut tx, &[&base], &[("a", "1"), ("c", "1")], "c").await;
    fx.commit(tx, "agent makes c").await;
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &c);
    let forward = fx.commit(tx, "jj bookmark set main -r c").await;
    let error = fx.revert(&forward).await.unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { bookmark, commit, .. }
            if bookmark == "main" && commit.as_str() == c.id().hex()),
        "{error:?}"
    );
    assert_eq!(fx.local_bookmark("main"), RefTarget::normal(c.id().clone()));

    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &base);
    let back = fx.commit(tx, "main moved back").await;
    fx.revert(&back).await.unwrap().unwrap();
    assert_eq!(fx.local_bookmark("main"), RefTarget::normal(c.id().clone()));

    let mut tx = fx.tx();
    bookmark(&mut tx, "review", &c);
    let review = fx.commit(tx, "review set").await;
    fx.revert(&review).await.unwrap().unwrap();
    assert_eq!(fx.local_bookmark("review"), RefTarget::absent());
}

// R3.47 (S-348), review of #470 N2: a landing's recorded head keeps its
// history after the destination is renamed or deleted.
#[tokio::test]
async fn revert_keeps_a_recorded_landing() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_keeps_a_recorded_landing_on(backend).await;
    }
}

async fn revert_keeps_a_recorded_landing_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "release", &base);
    fx.commit(tx, "setup").await;
    let mut tx = fx.tx();
    let fix = new_commit(&mut tx, &[&base], &[("a", "1"), ("f", "1")], "fix").await;
    let fix_op = fx.commit(tx, "agent makes fix").await;
    let mut tx = fx.tx();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("release"), RefTarget::absent());
    bookmark(&mut tx, "release-2", &fix);
    fx.commit(tx, "landed on release, renamed release-2").await;
    let landings = Landings {
        destinations: Destinations::new(["release".to_owned()]),
        landed: vec![("release".to_owned(), hex(&fix))],
    };
    let error = fx
        .repo
        .revert_operation(&fix_op, &meta(OpKind::Undo), &landings)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { bookmark, .. } if bookmark == "release"),
        "{error:?}"
    );

    let mut tx = fx.tx();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("release-2"), RefTarget::absent());
    fx.commit(tx, "release-2 deleted").await;
    let error = fx
        .repo
        .revert_operation(&fix_op, &meta(OpKind::Undo), &landings)
        .await
        .unwrap_err();
    assert!(matches!(&error, UndoError::Landed { .. }), "{error:?}");
    assert!(fx.visible(fix.id()));
}

// R3.47 (S-348), review of #470 N3: `trunk()` skips a conflicted `main`,
// yet every side of it is landed, with no landing recorded.
#[tokio::test]
async fn revert_keeps_a_conflicted_trunk() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_keeps_a_conflicted_trunk_on(backend).await;
    }
}

async fn revert_keeps_a_conflicted_trunk_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;
    let mut tx = fx.tx();
    let x = new_commit(&mut tx, &[&base], &[("a", "1"), ("x", "1")], "x").await;
    let x_op = fx.commit(tx, "agent makes x").await;
    let mut tx = fx.tx();
    let y = new_commit(&mut tx, &[&base], &[("a", "1"), ("y", "1")], "y").await;
    let conflicted =
        RefTarget::from_legacy_form([base.id().clone()], [x.id().clone(), y.id().clone()]);
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), conflicted.clone());
    fx.commit(tx, "main conflicted").await;
    let error = fx.revert(&x_op).await.unwrap_err();
    assert!(
        matches!(&error, UndoError::Landed { bookmark, .. } if bookmark == "main"),
        "{error:?}"
    );
    assert_eq!(fx.local_bookmark("main"), conflicted);
}

// 6, colocated: git refs and git's HEAD are never touched, and their
// import cannot be reverted.
#[tokio::test]
async fn revert_keeps_git_refs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("colocated");
    std::fs::create_dir(&root).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(root.join("f"), "1").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "one"]);
    let mut repo = Repo::init_in_git_repo(&root, &settings(), Some("registrar"))
        .await
        .unwrap();
    let head = repo.readonly();
    let entry = oplog::entry(head.operation());
    assert_eq!(entry.description, "import git head");
    assert_eq!(
        entry.attributes.get(ATTR_KIND).map(String::as_str),
        Some("other")
    );
    assert_eq!(
        entry.attributes.get(ATTR_AGENT).map(String::as_str),
        Some("registrar")
    );
    let init_op = repo.op_id();
    let error = repo
        .revert_operation(&init_op, &meta(OpKind::Undo), &Landings::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UndoError::NotUndoable { .. }), "{error:?}");

    git(&["branch", "side"]);
    let imported = repo
        .import_git_refs(&OpMeta::new(OpKind::ImportRefs, "reef: import git refs"))
        .await
        .unwrap();
    let import_op = imported.op_id.unwrap();
    let error = repo
        .revert_operation(&import_op, &meta(OpKind::Undo), &Landings::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UndoError::NotUndoable { .. }), "{error:?}");

    // A describe reverted leaves the git portion as it was.
    let wc = repo.wc_change().unwrap();
    let main = repo
        .readonly()
        .view()
        .get_local_bookmark(RefName::new("main"))
        .as_normal()
        .cloned()
        .unwrap();
    let described = repo
        .describe_commit(&wc.commit_id, "work", &meta(OpKind::Describe))
        .await
        .unwrap()
        .unwrap();
    let before = repo.readonly().view().store_view().clone();
    repo.revert_operation(&described.op_id, &meta(OpKind::Undo), &Landings::default())
        .await
        .unwrap()
        .unwrap();
    let after = repo.readonly().view().store_view().clone();
    assert_eq!(after.git_refs, before.git_refs);
    assert_eq!(after.git_heads, before.git_heads);
    assert_eq!(
        repo.readonly()
            .view()
            .get_local_bookmark(RefName::new("main"))
            .as_normal(),
        Some(&main)
    );
}

// R3.09 test 1: a transition is an operation with no view change whose
// `reef.lifecycle` attribute round-trips and survives GC's rewrite; the
// description classifies without it; `on_trunk` finds a change by id
// across a rewrite, and not one on a side branch; `find_transitions`
// finds the operation by transition id.
#[tokio::test]
async fn record_transitions_before_gc() {
    for backend in TestBackend::ALL {
        backend.announce();
        let _ = record_transitions_fixture(backend).await;
    }
}

#[tokio::test]
async fn record_transitions() {
    for backend in REPO_GC_BACKENDS {
        backend.announce();
        let (mut fx, record, meta) = record_transitions_fixture(backend).await;
        std::thread::sleep(std::time::Duration::from_millis(5));
        let cut = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let later = fx.repo.record_transitions(&meta).await.unwrap();
        let outcome = fx.repo.gc(cut).await.unwrap();
        assert!(outcome.operations_abandoned > 0);
        assert!(outcome.rewritten.iter().any(|(old, _)| *old == later));
        assert_ne!(fx.op(), later);
        assert_eq!(
            reef_lib::jj::lifecycle::transitions_of(&fx.attributes()),
            vec![record]
        );
    }
}

async fn record_transitions_fixture(
    backend: TestBackend,
) -> (Fixture, reef_lib::jj::lifecycle::TransitionRecord, OpMeta) {
    use reef_lib::jj::lifecycle::{
        self, LifecycleState, TransitionCause, TransitionRecord, on_trunk,
    };

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1")], "base").await;
    let landed = new_commit(&mut tx, &[&base], &[("a", "2")], "landed").await;
    let side = new_commit(&mut tx, &[&base], &[("b", "1")], "side").await;
    bookmark(&mut tx, "main", &landed);
    fx.commit(tx, "setup").await;
    let view_before = fx.head().view().store_view().clone();

    let record = TransitionRecord {
        id: "trn_0123456789abcdef".to_owned(),
        change: landed.change_id().hex(),
        commit: landed.id().hex(),
        from: LifecycleState::Draft,
        to: LifecycleState::Proposed,
        cause: TransitionCause::Request,
        round: 1,
        reason: "ready".to_owned(),
        superseded_by: String::new(),
        destination: "main".to_owned(),
        undoes: String::new(),
        dependency: String::new(),
        dependency_event: String::new(),
    };
    let mut meta = meta(OpKind::Transition);
    meta.description = oplog::transition_description("propose", &record.change);
    meta.transitions = vec![record.clone()];
    let op = fx.repo.record_transitions(&meta).await.unwrap();
    assert_eq!(op, fx.op());
    assert_eq!(*fx.head().view().store_view(), view_before);
    let attributes = fx.attributes();
    assert_eq!(
        attributes.get(ATTR_KIND).map(String::as_str),
        Some("transition")
    );
    assert_eq!(lifecycle::transitions_of(&attributes), vec![record.clone()]);
    let entry = oplog::entry(fx.head().operation());
    assert_eq!(oplog::classify(&entry).kind, Some(OpKind::Transition));
    // Stripped of its attributes, the description still classifies.
    let mut stripped = entry.clone();
    stripped.attributes.clear();
    assert_eq!(oplog::classify(&stripped).kind, Some(OpKind::Transition));

    // No transitions to record is an error, not an empty operation.
    assert!(
        fx.repo
            .record_transitions(&OpMeta::new(OpKind::Transition, "nothing"))
            .await
            .is_err()
    );

    // The operation is found by its transition's id.
    let ids = BTreeSet::from([record.id.clone()]);
    let found = lifecycle::find_transitions(&fx.head(), &ids, SystemTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert_eq!(found[&record.id].op_id, op);
    let none = lifecycle::find_transitions(&fx.head(), &ids, SystemTime::now())
        .await
        .unwrap();
    assert!(none.is_empty(), "the walk stops at not_before");

    // On trunk: the landed change (rewritten since), not the side branch.
    let mut tx = fx.tx();
    let rewritten = tx
        .repo_mut()
        .rewrite_commit(&landed)
        .set_description("landed, described")
        .write()
        .await
        .unwrap();
    bookmark(&mut tx, "main", &rewritten);
    fx.commit(tx, "rewrite").await;
    let changes = [hex_change(&landed), hex_change(&side), hex_change(&base)];
    let found = on_trunk(&fx.head(), &changes).await.unwrap();
    let found: Vec<(String, String)> = found
        .into_iter()
        .map(|(change, commit)| (change.to_string(), commit.to_string()))
        .collect();
    assert!(found.contains(&(landed.change_id().hex(), rewritten.id().hex())));
    assert!(found.contains(&(base.change_id().hex(), base.id().hex())));
    assert!(
        !found
            .iter()
            .any(|(change, _)| *change == side.change_id().hex())
    );
    assert!(lifecycle::local_bookmark_exists(&fx.head(), "main"));
    assert!(!lifecycle::local_bookmark_exists(&fx.head(), "nosuch"));

    (fx, record, meta)
}

fn hex_change(commit: &Commit) -> reef_lib::jj::ChangeIdHex {
    commit.change_id().hex().parse().unwrap()
}

// R3.13: previewing and landing a change on a bookmark.
#[tokio::test(flavor = "multi_thread")]
async fn preview_and_land() {
    for backend in TestBackend::ALL {
        backend.announce();
        preview_and_land_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture through each case")]
async fn preview_and_land_on(backend: TestBackend) {
    use reef_lib::jj::land::{self, LandError, LandTarget};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n2\n3\n")], "base").await;
    let ours = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("b", "b")], "ours").await;
    let theirs = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("c", "c")],
        "theirs",
    )
    .await;
    let clash = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\nX\n3\n"), ("c", "d")],
        "clash",
    )
    .await;
    let child = new_commit(
        &mut tx,
        &[&ours],
        &[("a", "1\n2\n3\n"), ("b", "b"), ("e", "e")],
        "child",
    )
    .await;
    bookmark(&mut tx, "main", &base);
    set_wc(&mut tx, "agent", &ours);
    fx.commit(tx, "setup").await;
    let target = |commit: &Commit| LandTarget {
        change: hex_change(commit),
        commit: hex(commit),
        bookmark: "main".to_owned(),
    };

    // A fast-forward: nothing rebased, no overlap.
    let preview = land::preview(&fx.head(), &target(&ours)).await.unwrap();
    assert!(!preview.rebased);
    assert_eq!(preview.destination, hex(&base));
    // A parent not on the destination.
    let unlanded = land::preview(&fx.head(), &target(&child))
        .await
        .unwrap_err();
    assert!(
        matches!(unlanded, LandError::UnlandedParents { .. }),
        "{unlanded:?}"
    );

    let landed = fx
        .repo
        .land(&target(&ours), &hex(&base), &meta(OpKind::Land))
        .await
        .unwrap();
    assert!(!landed.rebased);
    assert_eq!(landed.commit, hex(&ours));
    assert_eq!(
        fx.local_bookmark("main"),
        RefTarget::normal(ours.id().clone())
    );
    // The workspace on the landed commit has a new empty change on it.
    assert_eq!(landed.new_working_copies, ["agent"]);
    let wc = fx
        .get(&fx.wc("agent").unwrap().hex().parse().unwrap())
        .await;
    assert_eq!(wc.parent_ids(), [ours.id().clone()]);
    assert_eq!(wc.tree_ids(), ours.tree_ids());
    assert_eq!(
        fx.attributes().get(ATTR_KIND).map(String::as_str),
        Some("land")
    );

    // A rebase over a disjoint change: same change, new commit, no overlap.
    let preview = land::preview(&fx.head(), &target(&theirs)).await.unwrap();
    assert!(preview.rebased);
    assert_eq!(preview.overlap_total, 0);
    assert!(!preview.conflicted());
    let rebased = fx
        .repo
        .land(&target(&theirs), &hex(&ours), &meta(OpKind::Land))
        .await
        .unwrap();
    assert!(rebased.rebased);
    let landed_commit = fx.get(&rebased.commit).await;
    assert_eq!(landed_commit.change_id(), theirs.change_id());
    assert_eq!(landed_commit.parent_ids(), [ours.id().clone()]);

    // A conflicting rebase: listed, nothing written; a moved destination
    // is refused.
    let preview = land::preview(&fx.head(), &target(&clash)).await.unwrap();
    assert!(preview.conflicted());
    assert_eq!(preview.conflicts, ["c"]);
    assert_eq!(preview.overlap, ["c"]);
    let op = fx.op();
    let moved = fx
        .repo
        .land(&target(&clash), &hex(&ours), &meta(OpKind::Land))
        .await
        .unwrap_err();
    assert!(
        matches!(moved, LandError::DestinationMoved { .. }),
        "{moved:?}"
    );
    let conflicts = fx
        .repo
        .land(&target(&clash), &rebased.commit, &meta(OpKind::Land))
        .await
        .unwrap_err();
    assert!(
        matches!(conflicts, LandError::RebaseConflicts),
        "{conflicts:?}"
    );
    assert_eq!(fx.op(), op, "a refusal writes no operation");
}

// R3.15: two trees compared by path, the same tree with itself, and a tree
// that does not exist.
#[tokio::test(flavor = "multi_thread")]
async fn tree_changes_lists_what_differs() {
    for backend in TestBackend::ALL {
        backend.announce();
        tree_changes_lists_what_differs_on(backend).await;
    }
}

async fn tree_changes_lists_what_differs_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::land::{self, LandError};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n")], "base").await;
    let one = new_commit(&mut tx, &[&base], &[("a", "2\n")], "one").await;
    let two = new_commit(&mut tx, &[&base], &[("b", "b"), ("c", "c")], "two").await;
    fx.commit(tx, "setup").await;
    let tree = |commit: &Commit| commit.tree_ids().as_resolved().map(ObjectId::hex).unwrap();
    let repo = fx.head();
    let paths = land::tree_changes(&repo, &tree(&one), &tree(&two))
        .await
        .unwrap()
        .unwrap();
    let want: BTreeSet<String> = ["a", "b", "c"]
        .iter()
        .map(|path| (*path).to_owned())
        .collect();
    assert_eq!(paths, want);
    assert_eq!(
        land::tree_changes(&repo, &tree(&one), &tree(&one))
            .await
            .unwrap(),
        Some(BTreeSet::new())
    );
    assert!(matches!(
        land::tree_changes(
            &repo,
            &tree(&one),
            &"0".repeat(repo.store().commit_id_length() * 2)
        )
        .await
        .unwrap_err(),
        LandError::NoTree(_)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn version_diff_compares_the_changes_own_paths() {
    for backend in TestBackend::ALL {
        backend.announce();
        version_diff_compares_the_changes_own_paths_on(backend).await;
    }
}

async fn version_diff_compares_the_changes_own_paths_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::land;

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let f = "1\n2\n3\n4\n5\n";
    let f_first = "one\n2\n3\n4\n5\n";
    let f_third = "1\n2\n3\n4\nfive\n";
    let f_both = "one\n2\n3\n4\nfive\n";
    let base = new_commit(&mut tx, &[], &[("a", "1"), ("b", "1"), ("f", f)], "base").await;
    let b2 = new_commit(&mut tx, &[&base], &[("a", "1"), ("b", "2"), ("f", f)], "b2").await;
    let b3 = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1"), ("b", "1"), ("f", f_third)],
        "b3",
    )
    .await;
    let x = new_commit(
        &mut tx,
        &[&base],
        &[("a", "2"), ("b", "1"), ("f", f_first)],
        "x",
    )
    .await;
    let rebased = new_commit(
        &mut tx,
        &[&b2],
        &[("a", "2"), ("b", "2"), ("f", f_first)],
        "x",
    )
    .await;
    let amended = new_commit(
        &mut tx,
        &[&base],
        &[("a", "3"), ("b", "1"), ("f", f_first)],
        "x",
    )
    .await;
    let merged = new_commit(
        &mut tx,
        &[&b3],
        &[("a", "2"), ("b", "1"), ("f", f_both)],
        "x",
    )
    .await;
    let kept = new_commit(
        &mut tx,
        &[&b3],
        &[("a", "2"), ("b", "1"), ("f", f_first)],
        "x",
    )
    .await;
    let reverted = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1"), ("b", "1"), ("f", f_first)],
        "x",
    )
    .await;
    fx.commit(tx, "setup").await;
    let repo = fx.head();
    let paths =
        |list: &[&str]| -> BTreeSet<String> { list.iter().map(|p| (*p).to_owned()).collect() };
    let diff = |earlier: Commit, current: Commit, differing: bool| {
        let repo = repo.clone();
        async move {
            land::version_diff(&repo, &hex(&earlier), &hex(&current), differing)
                .await
                .unwrap()
                .unwrap()
        }
    };

    let unchanged = diff(x.clone(), rebased.clone(), true).await;
    assert_eq!(unchanged.edited, BTreeSet::new());
    assert_eq!(unchanged.differing, paths(&["b"]));
    assert_eq!(
        unchanged.tree,
        x.tree_ids().as_resolved().map(ObjectId::hex).unwrap()
    );
    assert_eq!(
        diff(x.clone(), rebased, false).await.differing,
        BTreeSet::new()
    );
    assert_eq!(diff(x.clone(), amended, false).await.edited, paths(&["a"]));
    assert_eq!(diff(x.clone(), merged, false).await.edited, paths(&["f"]));
    assert_eq!(diff(reverted, x.clone(), false).await.edited, paths(&["a"]));
    assert_eq!(diff(x.clone(), kept, false).await.edited, paths(&["f"]));
    let missing: CommitIdHex = "1"
        .repeat(repo.store().commit_id_length() * 2)
        .parse()
        .unwrap();
    assert!(
        land::version_diff(&repo, &missing, &hex(&x), false)
            .await
            .is_err()
    );
}

// Review of #471 (N1): past the cap on differing paths, the version is
// still compared, and only the differing list says it was cut.
#[tokio::test]
async fn version_diff_cuts_the_differing_paths_past_the_cap() {
    for backend in TestBackend::ALL {
        backend.announce();
        version_diff_cuts_the_differing_paths_past_the_cap_on(backend).await;
    }
}

async fn version_diff_cuts_the_differing_paths_past_the_cap_on(backend: TestBackend) {
    use reef_lib::jj::land;

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let names: Vec<String> = (0..=land::MAX_COMPARED_PATHS)
        .map(|n| format!("d{}/f{n}", n / 1000))
        .collect();
    let many: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "1")).collect();
    let big = new_commit(&mut tx, &[], &many, "big").await;
    let mut with_a = many.clone();
    with_a.push(("a", "x"));
    let old = new_commit(&mut tx, &[&big], &with_a, "x").await;
    let new = new_commit(&mut tx, &[], &[("a", "x")], "x").await;
    fx.commit(tx, "setup").await;
    let diff = land::version_diff(&fx.head(), &hex(&old), &hex(&new), true)
        .await
        .unwrap()
        .unwrap();
    assert!(diff.edited.is_empty(), "{:?}", diff.edited);
    assert!(diff.differing_cut);
    assert_eq!(diff.differing.len(), land::MAX_COMPARED_PATHS);
    let unasked = land::version_diff(&fx.head(), &hex(&old), &hex(&new), false)
        .await
        .unwrap()
        .unwrap();
    assert!(!unasked.differing_cut);
}

// R3.22: a behavioral diff's base is the commit's only parent and its tree.
#[tokio::test(flavor = "multi_thread")]
async fn single_parent_names_the_base() {
    for backend in TestBackend::ALL {
        backend.announce();
        single_parent_names_the_base_on(backend).await;
    }
}

async fn single_parent_names_the_base_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::files::single_parent;

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n")], "base").await;
    let one = new_commit(&mut tx, &[&base], &[("a", "2\n")], "one").await;
    let two = new_commit(&mut tx, &[&base], &[("b", "b")], "two").await;
    let merge = new_commit(&mut tx, &[&one, &two], &[("a", "2\n"), ("b", "b")], "merge").await;
    fx.commit(tx, "setup").await;
    let repo = fx.head();
    let base_tree = base.tree_ids().as_resolved().map(ObjectId::hex).unwrap();
    assert_eq!(
        single_parent(&repo, &hex(&one)).await.unwrap(),
        Some((hex(&base), base_tree))
    );
    assert_eq!(single_parent(&repo, &hex(&merge)).await.unwrap(), None);
    assert_eq!(single_parent(&repo, &hex(&base)).await.unwrap(), None);
}

// #477: a commit's own diff starts at its parents' merged tree, which a
// single parent, a merge, a commit on the root and a conflicted merge each
// name as the diff does.
#[tokio::test(flavor = "multi_thread")]
async fn parents_tree_id_names_the_merged_parents() {
    for backend in TestBackend::ALL {
        backend.announce();
        parents_tree_id_names_the_merged_parents_on(backend).await;
    }
}

async fn parents_tree_id_names_the_merged_parents_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::files::parents_tree_id;

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n")], "base").await;
    let one = new_commit(&mut tx, &[&base], &[("a", "2\n")], "one").await;
    let two = new_commit(&mut tx, &[&base], &[("a", "1\n"), ("b", "b")], "two").await;
    let clean = new_commit(
        &mut tx,
        &[&one, &two],
        &[("a", "2\n"), ("b", "b"), ("c", "c")],
        "clean merge",
    )
    .await;
    let parents_alone = new_commit(
        &mut tx,
        &[&one, &two],
        &[("a", "2\n"), ("b", "b")],
        "parents alone",
    )
    .await;
    let left = new_commit(&mut tx, &[&base], &[("a", "3\n")], "left").await;
    let right = new_commit(&mut tx, &[&base], &[("a", "4\n")], "right").await;
    let conflicted = new_commit(
        &mut tx,
        &[&left, &right],
        &[("a", "3\n")],
        "conflicted merge",
    )
    .await;
    fx.commit(tx, "setup").await;
    let repo = fx.head();
    let tree_of = |commit: &Commit| commit.tree_ids().as_resolved().map(ObjectId::hex).unwrap();
    assert_eq!(
        parents_tree_id(&repo, &hex(&one)).await.unwrap(),
        Some(tree_of(&base))
    );
    assert_eq!(
        parents_tree_id(&repo, &hex(&clean)).await.unwrap(),
        Some(tree_of(&parents_alone))
    );
    assert_eq!(
        parents_tree_id(&repo, &hex(&base)).await.unwrap(),
        Some(repo.store().empty_tree_id().hex())
    );
    assert_eq!(
        parents_tree_id(&repo, &hex(&conflicted)).await.unwrap(),
        None
    );
}

// R3.19: the files of a tree below a filter's directories that its `keep`
// accepts, and the cap.
#[tokio::test(flavor = "multi_thread")]
async fn tree_files_lists_what_the_filter_keeps() {
    for backend in TestBackend::ALL {
        backend.announce();
        tree_files_lists_what_the_filter_keeps_on(backend).await;
    }
}

async fn tree_files_lists_what_the_filter_keeps_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::land::{self, LandError, TreeFilter};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[
            ("Cargo.toml", "root"),
            ("crates/a/Cargo.toml", "a"),
            ("crates/b/Cargo.toml", "b"),
            ("crates/b/src/lib.rs", "lib"),
            ("docs/x.md", "docs"),
        ],
        "base",
    )
    .await;
    fx.commit(tx, "setup").await;
    let tree = base.tree_ids().as_resolved().map(ObjectId::hex).unwrap();
    let repo = fx.head();
    let keep = |path: &str| path.ends_with("Cargo.toml");

    let crates = ["crates".to_owned()];
    let filter = TreeFilter {
        dirs: &crates,
        keep: &keep,
    };
    assert_eq!(
        land::tree_files(&repo, &tree, &filter, 100).await.unwrap(),
        Some(vec![
            "crates/a/Cargo.toml".to_owned(),
            "crates/b/Cargo.toml".to_owned()
        ])
    );

    let all = [String::new()];
    let filter = TreeFilter {
        dirs: &all,
        keep: &keep,
    };
    assert_eq!(
        land::tree_files(&repo, &tree, &filter, 100).await.unwrap(),
        Some(vec![
            "Cargo.toml".to_owned(),
            "crates/a/Cargo.toml".to_owned(),
            "crates/b/Cargo.toml".to_owned()
        ])
    );
    assert_eq!(
        land::tree_files(&repo, &tree, &filter, 1).await.unwrap(),
        None
    );

    let missing = "0".repeat(repo.store().commit_id_length() * 2);
    assert!(matches!(
        land::tree_files(&repo, &missing, &filter, 100)
            .await
            .unwrap_err(),
        LandError::NoTree(_)
    ));
}

// R3.14: a chain of changes previewed, a trial commit, and the chain landed
// in one operation.
#[tokio::test(flavor = "multi_thread")]
async fn chains_trials_and_land_chain() {
    for backend in TestBackend::ALL {
        backend.announce();
        chains_trials_and_land_chain_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture through each case")]
async fn chains_trials_and_land_chain_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::land::{self, LandError, LandPlan, LandTarget, PlannedMember};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n2\n3\n")], "base").await;
    let one = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("b", "b")], "one").await;
    let two = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("c", "c")], "two").await;
    // Merges onto `base` alone, but conflicts with `two` on `c`.
    let clash = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("c", "x")],
        "clash",
    )
    .await;
    let three = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("b", "b"), ("d", "d")],
        "three",
    )
    .await;
    bookmark(&mut tx, "main", &base);
    set_wc(&mut tx, "first", &one);
    set_wc(&mut tx, "last", &three);
    fx.commit(tx, "setup").await;
    let target = |commit: &Commit| LandTarget {
        change: hex_change(commit),
        commit: hex(commit),
        bookmark: "main".to_owned(),
    };
    let targets = [target(&one), target(&two), target(&clash), target(&three)];

    let chain = land::preview_chain(&fx.head(), "main", &targets)
        .await
        .unwrap();
    assert_eq!(chain.destination, hex(&base));
    let included: Vec<bool> = chain.members.iter().map(|m| m.included).collect();
    assert_eq!(included, [true, true, false, true]);
    assert!(!chain.members[0].rebased, "the first is a fast-forward");
    assert!(chain.members[1].rebased);
    assert_eq!(chain.members[2].conflicts, ["c"]);
    assert!(chain.members[2].tree.is_none());
    // `three` touched `b`, which `one`, an earlier member, also did.
    assert_eq!(chain.members[3].overlap, ["b"]);
    assert_eq!(
        chain.members[0].tree,
        one.tree_ids().as_resolved().map(ObjectId::hex)
    );
    let head_tree = chain.members[3].tree.clone().unwrap();

    // A trial commit carries the head tree on the destination's head, as a
    // new change.
    let mut trial_meta = meta(OpKind::Batch);
    trial_meta.batch = Some("bat_0123456789abcdef".to_owned());
    let trial = fx
        .repo
        .write_trial(&hex(&base), &head_tree, "reef: batch trial", &trial_meta)
        .await
        .unwrap();
    let trial_commit = fx.get(&trial.commit).await;
    assert_eq!(trial_commit.parent_ids(), [base.id().clone()]);
    assert_eq!(
        trial_commit.tree_ids().as_resolved().map(ObjectId::hex),
        Some(head_tree.clone())
    );
    let attributes = fx.attributes();
    assert_eq!(attributes.get(ATTR_KIND).map(String::as_str), Some("batch"));
    assert_eq!(
        attributes.get(oplog::ATTR_BATCH).map(String::as_str),
        Some("bat_0123456789abcdef")
    );
    assert!(matches!(
        fx.repo
            .write_trial(
                &hex(&base),
                &"0".repeat(fx.head().store().commit_id_length() * 2),
                "x",
                &trial_meta
            )
            .await
            .unwrap_err(),
        LandError::NoTree(_)
    ));

    let planned = |commit: &Commit, tree: Option<String>| PlannedMember {
        target: target(commit),
        tree,
        summary: None,
    };
    let plan = LandPlan {
        bookmark: "main".to_owned(),
        destination: hex(&base),
        members: vec![
            planned(&one, chain.members[0].tree.clone()),
            planned(&two, chain.members[1].tree.clone()),
            planned(&three, Some(head_tree.clone())),
        ],
        trials: vec![trial.commit.clone()],
    };
    // A forged planned tree is refused, and nothing is written.
    let mut forged = plan.clone();
    forged.members[1].tree = Some(base.tree_ids().as_resolved().unwrap().hex());
    let op = fx.op();
    let refused = fx
        .repo
        .land_chain(&forged, &meta(OpKind::Land))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, LandError::PlanMismatch { .. }),
        "{refused:?}"
    );
    assert_eq!(fx.op(), op);

    let landed = fx
        .repo
        .land_chain(&plan, &meta(OpKind::Land))
        .await
        .unwrap();
    assert_eq!(landed.members.len(), 3);
    assert_eq!(landed.members[0].commit, hex(&one));
    let last = fx.get(&landed.members[2].commit).await;
    assert_eq!(last.change_id(), three.change_id());
    assert_eq!(
        last.tree_ids().as_resolved().map(ObjectId::hex),
        Some(head_tree)
    );
    assert_eq!(
        fx.local_bookmark("main"),
        RefTarget::normal(last.id().clone())
    );
    // Both workspaces on landed commits, the first and the last, have new
    // empty changes on them.
    let mut moved = landed.new_working_copies.clone();
    moved.sort();
    assert_eq!(moved, ["first", "last"]);
    let first_wc = fx
        .get(&fx.wc("first").unwrap().hex().parse().unwrap())
        .await;
    assert_eq!(first_wc.parent_ids(), [one.id().clone()]);
    // The trial commit is abandoned; abandoning it again writes nothing.
    assert_eq!(
        fx.repo
            .end_trials(std::slice::from_ref(&trial.commit), &trial_meta)
            .await
            .unwrap(),
        None
    );
}

// R3.16: the landed history projection summarizes descriptions in the land
// operation, keeping change ids and trees, and refuses a change that would
// land empty.
#[tokio::test(flavor = "multi_thread")]
async fn projects_summaries_and_refuses_empties() {
    for backend in TestBackend::ALL {
        backend.announce();
        projects_summaries_and_refuses_empties_on(backend).await;
    }
}

#[expect(clippy::too_many_lines, reason = "one fixture through each case")]
async fn projects_summaries_and_refuses_empties_on(backend: TestBackend) {
    use jj_lib::repo::Repo as _;
    use reef_lib::jj::land::{self, LandError, LandPlan, LandTarget, PlannedMember, Summary};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "a")], "base").await;
    let one = new_commit(
        &mut tx,
        &[&base],
        &[("a", "a"), ("b", "b")],
        "One\n\nSigned-off-by: A <a@x>\nReef-Landing: lnd_forged\n",
    )
    .await;
    let two = new_commit(&mut tx, &[&base], &[("a", "a"), ("c", "c")], "Two").await;
    // The same edit as `one`.
    let dup = new_commit(&mut tx, &[&base], &[("a", "a"), ("b", "b")], "Dup").await;
    let kid = new_commit(
        &mut tx,
        &[&one],
        &[("a", "a"), ("b", "b"), ("e", "e")],
        "Kid",
    )
    .await;
    bookmark(&mut tx, "main", &base);
    set_wc(&mut tx, "agent", &one);
    fx.commit(tx, "setup").await;
    let target = |commit: &Commit| LandTarget {
        change: hex_change(commit),
        commit: hex(commit),
        bookmark: "main".to_owned(),
    };
    let summary = |commit: &Commit| Summary {
        strip: Vec::new(),
        trailers: vec![
            ("Reef-Change".to_owned(), commit.change_id().hex()),
            ("Reef-Landing".to_owned(), "lnd_0000000000000001".to_owned()),
        ],
    };

    // A change an earlier member already holds the edits of is empty.
    let chain = land::preview_chain(&fx.head(), "main", &[target(&one), target(&dup)])
        .await
        .unwrap();
    assert!(chain.members[0].included && !chain.members[0].empty);
    assert!(!chain.members[1].included && chain.members[1].empty);
    assert!(
        !land::preview(&fx.head(), &target(&dup))
            .await
            .unwrap()
            .empty
    );

    let plan = LandPlan {
        bookmark: "main".to_owned(),
        destination: hex(&base),
        members: vec![
            PlannedMember {
                target: target(&one),
                tree: None,
                summary: Some(summary(&one)),
            },
            PlannedMember {
                target: target(&two),
                tree: None,
                summary: Some(summary(&two)),
            },
        ],
        trials: Vec::new(),
    };
    let landed = fx
        .repo
        .land_chain(&plan, &meta(OpKind::Land))
        .await
        .unwrap();
    // A summarized fast-forward is a new commit of the same change, tree and
    // parent, with the summary.
    let first = fx.get(&landed.members[0].commit).await;
    assert!(landed.members[0].summarized && !landed.members[0].rebased);
    assert_ne!(first.id(), one.id());
    assert_eq!(first.change_id(), one.change_id());
    assert_eq!(first.tree_ids(), one.tree_ids());
    assert_eq!(first.parent_ids(), [base.id().clone()]);
    assert_eq!(first.author().email, one.author().email);
    assert_eq!(
        first.description(),
        format!(
            "One\n\nSigned-off-by: A <a@x>\nReef-Change: {}\nReef-Landing: lnd_0000000000000001\n",
            one.change_id().hex()
        )
    );
    // A summarized rebase: one new commit, rebased and described.
    let second = fx.get(&landed.members[1].commit).await;
    assert!(landed.members[1].summarized && landed.members[1].rebased);
    assert_eq!(second.change_id(), two.change_id());
    assert_eq!(second.parent_ids(), [first.id().clone()]);
    assert_eq!(
        second.description(),
        format!(
            "Two\n\nReef-Change: {}\nReef-Landing: lnd_0000000000000001\n",
            two.change_id().hex()
        )
    );
    assert_eq!(
        fx.local_bookmark("main"),
        RefTarget::normal(second.id().clone())
    );
    // The workspace on the queued commit is on a new change on the
    // projected one; the descendant follows the projected commit with its
    // tree unchanged.
    assert_eq!(landed.new_working_copies, ["agent"]);
    let wc = fx
        .get(&fx.wc("agent").unwrap().hex().parse().unwrap())
        .await;
    assert_eq!(wc.parent_ids(), [first.id().clone()]);
    let head = fx.head();
    let kid_now: Vec<_> = head
        .resolve_change_id(kid.change_id())
        .await
        .unwrap()
        .unwrap()
        .visible_with_offsets()
        .map(|(_, id)| id.clone())
        .collect();
    let kid_now = head.store().get_commit(&kid_now[0]).unwrap();
    assert_eq!(kid_now.parent_ids(), [first.id().clone()]);
    assert_eq!(kid_now.tree_ids(), kid.tree_ids());

    // `dup` now previews empty, and landing it is refused with nothing
    // written.
    assert!(
        land::preview(&fx.head(), &target(&dup))
            .await
            .unwrap()
            .empty
    );
    let op = fx.op();
    let refused = fx
        .repo
        .land_chain(
            &LandPlan {
                bookmark: "main".to_owned(),
                destination: hex(&second),
                members: vec![PlannedMember {
                    target: target(&dup),
                    tree: None,
                    summary: None,
                }],
                trials: Vec::new(),
            },
            &meta(OpKind::Land),
        )
        .await
        .unwrap_err();
    assert!(matches!(refused, LandError::Empty(_)), "{refused:?}");
    assert_eq!(fx.op(), op);
}

// R3.10 tests 1 and 2: a stack is its head's ancestors not on the
// destination, parents first; a chain lands a member on the members below
// it, and leaves out a member whose parent it left out.
#[tokio::test]
async fn stacks_resolve_and_land_as_chains() {
    for backend in TestBackend::ALL {
        backend.announce();
        stacks_resolve_and_land_as_chains_on(backend).await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one stack through every read and its landing"
)]
async fn stacks_resolve_and_land_as_chains_on(backend: TestBackend) {
    use jj_lib::object_id::ObjectId;
    use reef_lib::jj::land::{self, LandError, LandPlan, LandTarget, PlannedMember};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n2\n3\n")], "base").await;
    let bottom = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("b", "b")],
        "bottom",
    )
    .await;
    let middle = new_commit(
        &mut tx,
        &[&bottom],
        &[("a", "1\n2\n3\n"), ("b", "b"), ("c", "c")],
        "middle",
    )
    .await;
    let top = new_commit(
        &mut tx,
        &[&middle],
        &[("a", "1\n2\n3\n"), ("b", "b"), ("c", "c"), ("d", "d")],
        "top",
    )
    .await;
    // A side branch merged at the top of a second stack.
    let side = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("s", "s")], "side").await;
    let merge = new_commit(
        &mut tx,
        &[&bottom, &side],
        &[("a", "1\n2\n3\n"), ("b", "b"), ("s", "s")],
        "merge",
    )
    .await;
    // The destination moves on, touching none of the stack's paths.
    let moved = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("e", "e")],
        "moved",
    )
    .await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;
    let target = |commit: &Commit| LandTarget {
        change: hex_change(commit),
        commit: hex(commit),
        bookmark: "main".to_owned(),
    };

    let stack = land::stack(&fx.head(), &hex(&top), &hex(&base))
        .await
        .unwrap();
    let commits: Vec<_> = stack.iter().map(|member| member.commit.clone()).collect();
    assert_eq!(commits, [hex(&bottom), hex(&middle), hex(&top)]);
    assert_eq!(stack[1].parents, [hex(&bottom)]);
    let merged = land::stack(&fx.head(), &hex(&merge), &hex(&base))
        .await
        .unwrap();
    assert_eq!(merged.len(), 3);
    assert_eq!(merged.last().unwrap().commit, hex(&merge), "parents first");
    assert!(
        land::stack(&fx.head(), &hex(&base), &hex(&base))
            .await
            .unwrap()
            .is_empty(),
        "nothing above the destination"
    );

    // Alone, a change above an unlanded parent is refused; above the
    // members below it, it previews.
    let alone = land::preview(&fx.head(), &target(&top)).await.unwrap_err();
    assert!(
        matches!(alone, LandError::UnlandedParents { .. }),
        "{alone:?}"
    );
    let above = land::preview_above(
        &fx.head(),
        &[target(&bottom), target(&middle)],
        &target(&top),
    )
    .await
    .unwrap();
    assert!(!above.rebased, "a fast-forward on the members below");
    assert_eq!(
        above.landed_tree,
        top.tree_ids().as_resolved().map(ObjectId::hex)
    );

    // A chain of the stack on the destination: every member a fast-forward.
    let targets = [target(&bottom), target(&middle), target(&top)];
    let chain = land::preview_chain(&fx.head(), "main", &targets)
        .await
        .unwrap();
    assert!(
        chain
            .members
            .iter()
            .all(|member| member.included && !member.rebased)
    );

    // On a moved destination, each member is rebased onto the one below.
    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &moved);
    fx.commit(tx, "main moved").await;
    let chain = land::preview_chain(&fx.head(), "main", &targets)
        .await
        .unwrap();
    assert!(
        chain
            .members
            .iter()
            .all(|member| member.included && member.rebased)
    );
    let plan = LandPlan {
        bookmark: "main".to_owned(),
        destination: hex(&moved),
        members: targets
            .iter()
            .zip(&chain.members)
            .map(|(target, member)| PlannedMember {
                target: target.clone(),
                tree: member.tree.clone(),
                summary: None,
            })
            .collect(),
        trials: Vec::new(),
    };
    let landed = fx
        .repo
        .land_chain(&plan, &meta(OpKind::Land))
        .await
        .unwrap();
    let head = fx.get(&landed.members[2].commit).await;
    assert_eq!(head.change_id(), top.change_id());
    let parent = fx.get(&landed.members[1].commit).await;
    assert_eq!(head.parent_ids(), [parent.id().clone()]);
    assert_eq!(parent.change_id(), middle.change_id());
}

// R3.10: a chain leaves out a member whose parent it left out.
#[tokio::test]
async fn a_chain_leaves_out_a_child_of_a_member_left_out() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_chain_leaves_out_a_child_of_a_member_left_out_on(backend).await;
    }
}

async fn a_chain_leaves_out_a_child_of_a_member_left_out_on(backend: TestBackend) {
    use reef_lib::jj::land::{self, LandTarget};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n2\n3\n")], "base").await;
    let first = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("c", "x")],
        "first",
    )
    .await;
    let clash = new_commit(
        &mut tx,
        &[&base],
        &[("a", "1\n2\n3\n"), ("c", "y")],
        "clash",
    )
    .await;
    let child = new_commit(
        &mut tx,
        &[&clash],
        &[("a", "1\n2\n3\n"), ("c", "y"), ("d", "d")],
        "child",
    )
    .await;
    bookmark(&mut tx, "main", &base);
    fx.commit(tx, "setup").await;
    let target = |commit: &Commit| LandTarget {
        change: hex_change(commit),
        commit: hex(commit),
        bookmark: "main".to_owned(),
    };
    let chain = land::preview_chain(
        &fx.head(),
        "main",
        &[target(&first), target(&clash), target(&child)],
    )
    .await
    .unwrap();
    let included: Vec<bool> = chain.members.iter().map(|member| member.included).collect();
    assert_eq!(included, [true, false, false]);
    assert_eq!(chain.members[1].conflicts, ["c"]);
    assert_eq!(chain.members[2].parent_excluded, Some(hex(&clash)));
}

// R3.11 test 1: a proposal follows its change only across a rebase onto new
// commits of the same parent changes, with its own diff unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn carry_check_follows_only_a_dependencys_rewrite() {
    for backend in TestBackend::ALL {
        backend.announce();
        carry_check_follows_only_a_dependencys_rewrite_on(backend).await;
    }
}

async fn carry_check_follows_only_a_dependencys_rewrite_on(backend: TestBackend) {
    use reef_lib::jj::lifecycle::{CarryCheck, NotCarried, carry_check};

    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a", "1\n2\n3\n")], "base").await;
    let x = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("x", "x")], "x").await;
    let y = new_commit(
        &mut tx,
        &[&x],
        &[("a", "Y\n2\n3\n"), ("x", "x"), ("y", "y")],
        "y",
    )
    .await;
    // X amended away from Y's line: Y rebases cleanly.
    let x2 = same_change(
        &mut tx,
        x.change_id(),
        &base,
        &[("a", "1\n2\n3\n"), ("x", "x2")],
        "x",
    )
    .await;
    let y2 = jj_lib::rewrite::rebase_commit(tx.repo_mut(), y.clone(), vec![x2.id().clone()])
        .await
        .unwrap();
    // Y's own edit on top of that.
    let y3 = same_change(
        &mut tx,
        y.change_id(),
        &x2,
        &[("a", "Y\n2\n3\n"), ("x", "x2"), ("y", "y"), ("z", "z")],
        "y",
    )
    .await;
    // X amended on Y's line: Y conflicts.
    let x3 = same_change(
        &mut tx,
        x.change_id(),
        &base,
        &[("a", "X\n2\n3\n"), ("x", "x")],
        "x",
    )
    .await;
    let y4 = jj_lib::rewrite::rebase_commit(tx.repo_mut(), y.clone(), vec![x3.id().clone()])
        .await
        .unwrap();
    // A successor S of X, another change: Y moved onto it.
    let s = new_commit(&mut tx, &[&base], &[("a", "1\n2\n3\n"), ("s", "s")], "s").await;
    let y5 = jj_lib::rewrite::rebase_commit(tx.repo_mut(), y.clone(), vec![s.id().clone()])
        .await
        .unwrap();
    fx.commit(tx, "setup").await;
    let head = fx.head();
    let check =
        |visible: &Commit, renamed: Vec<(reef_lib::jj::ChangeIdHex, reef_lib::jj::ChangeIdHex)>| {
            let head = Arc::clone(&head);
            let (recorded, visible) = (hex(&y), hex(visible));
            async move {
                carry_check(&head, &recorded, &visible, &renamed)
                    .await
                    .unwrap()
            }
        };

    assert_eq!(
        check(&y2, Vec::new()).await,
        CarryCheck::Carried {
            moved: vec![hex_change(&x)],
            renamed: false,
        }
    );
    assert_eq!(
        check(&y3, Vec::new()).await,
        CarryCheck::Not(NotCarried::OwnEdit)
    );
    assert!(y4.has_conflict());
    assert_eq!(
        check(&y4, Vec::new()).await,
        CarryCheck::Not(NotCarried::Conflicted {
            moved: vec![hex_change(&x)]
        })
    );
    assert_eq!(
        check(&y5, Vec::new()).await,
        CarryCheck::Not(NotCarried::Parents)
    );
    assert_eq!(
        check(&y5, vec![(hex_change(&x), hex_change(&s))]).await,
        CarryCheck::Carried {
            moved: vec![hex_change(&s)],
            renamed: true,
        }
    );
    // A recorded commit garbage collection took is a verdict, not an error
    // (R3.11 second review, finding 2).
    let collected: CommitIdHex = "ab"
        .repeat(head.store().commit_id_length())
        .parse()
        .unwrap();
    assert_eq!(
        carry_check(&head, &collected, &hex(&y2), &[])
            .await
            .unwrap(),
        CarryCheck::Not(NotCarried::Gone)
    );
}

// R3.47 test 40: a revert of a destination's commits, as jj's revert
// merges it.

async fn revert_plan(
    fx: &Fixture,
    head: &Commit,
    commits: &[&Commit],
) -> Result<reef_lib::jj::revert::RevertPlan, reef_lib::jj::revert::RevertError> {
    let commits: Vec<String> = commits.iter().map(|commit| commit.id().hex()).collect();
    reef_lib::jj::revert::plan(&fx.head(), "main", hex(head).as_str(), &commits, None).await
}

async fn tree_of(fx: &Fixture, files: &[(&str, &str)]) -> jj_lib::merged_tree::MergedTree {
    tree(&fx.tx(), files).await
}

#[tokio::test]
async fn one_commit_reverts_on_a_moved_head() {
    for backend in TestBackend::ALL {
        backend.announce();
        one_commit_reverts_on_a_moved_head_on(backend).await;
    }
}

async fn one_commit_reverts_on_a_moved_head_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(
        &mut tx,
        &[],
        &[("a.txt", "a0\n"), ("b.txt", "b0\n")],
        "base",
    )
    .await;
    let a = new_commit(
        &mut tx,
        &[&base],
        &[("a.txt", "a1\n"), ("b.txt", "b0\n")],
        "A",
    )
    .await;
    let b = new_commit(&mut tx, &[&a], &[("a.txt", "a1\n"), ("b.txt", "b1\n")], "B").await;
    bookmark(&mut tx, "main", &b);
    fx.commit(tx, "setup").await;

    let plan = revert_plan(&fx, &b, &[&a]).await.unwrap();
    let expected = tree_of(&fx, &[("a.txt", "a0\n"), ("b.txt", "b1\n")]).await;
    assert_eq!(plan.tree.tree_ids(), expected.tree_ids());
    assert_eq!(plan.head.id(), b.id());

    let mut meta = meta(OpKind::Revert);
    meta.transitions = vec![reef_lib::jj::lifecycle::TransitionRecord {
        id: "trn_0123456789abcdef".into(),
        change: plan.change_id.to_string(),
        commit: String::new(),
        from: reef_lib::jj::lifecycle::LifecycleState::Draft,
        to: reef_lib::jj::lifecycle::LifecycleState::Proposed,
        cause: reef_lib::jj::lifecycle::TransitionCause::Request,
        round: 1,
        reason: String::new(),
        superseded_by: String::new(),
        destination: "main".into(),
        undoes: String::new(),
        dependency: String::new(),
        dependency_event: String::new(),
    }];
    let reverted = fx
        .repo
        .revert_on(&plan, "Revert \"A\"\n\nThis reverts commit x.\n", &meta)
        .await
        .unwrap();
    let new = fx.get(&reverted.commit_id).await;
    assert_eq!(new.parent_ids(), [b.id().clone()]);
    assert_eq!(new.tree_ids(), expected.tree_ids());
    assert_eq!(new.change_id().hex(), plan.change_id.as_str());
    assert!(new.description().starts_with("Revert \"A\""));
    assert_eq!(fx.local_bookmark("main"), RefTarget::normal(b.id().clone()));
    assert_eq!(fx.attributes()[ATTR_KIND], "revert");
    let recorded = reef_lib::jj::lifecycle::transitions_of(&fx.attributes());
    assert_eq!(
        recorded[0].commit,
        reverted.commit_id.as_str(),
        "the transition names the new commit"
    );
}

#[tokio::test]
async fn commits_revert_newest_first() {
    for backend in TestBackend::ALL {
        backend.announce();
        commits_revert_newest_first_on(backend).await;
    }
}

async fn commits_revert_newest_first_on(backend: TestBackend) {
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "a0\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "a1\n")], "A").await;
    let b = new_commit(&mut tx, &[&a], &[("a.txt", "a2\n")], "B").await;
    bookmark(&mut tx, "main", &b);
    fx.commit(tx, "setup").await;

    let plan = revert_plan(&fx, &b, &[&a, &b]).await.unwrap();
    let order: Vec<&CommitId> = plan.commits.iter().map(Commit::id).collect();
    assert_eq!(order, [b.id(), a.id()], "newest first");
    let expected = tree_of(&fx, &[("a.txt", "a0\n")]).await;
    assert_eq!(plan.tree.tree_ids(), expected.tree_ids());
}

#[tokio::test]
async fn a_conflicting_revert_names_its_paths() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_conflicting_revert_names_its_paths_on(backend).await;
    }
}

async fn a_conflicting_revert_names_its_paths_on(backend: TestBackend) {
    use reef_lib::jj::revert::RevertError;
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "one\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "x\n")], "A").await;
    let b = new_commit(&mut tx, &[&a], &[("a.txt", "y\n")], "B").await;
    bookmark(&mut tx, "main", &b);
    fx.commit(tx, "setup").await;

    let error = revert_plan(&fx, &b, &[&a]).await.unwrap_err();
    assert!(
        matches!(&error, RevertError::Conflicted { paths, total: 1 } if paths == &["a.txt"]),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_empty_revert_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        an_empty_revert_is_refused_on(backend).await;
    }
}

async fn an_empty_revert_is_refused_on(backend: TestBackend) {
    use reef_lib::jj::revert::RevertError;
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "a0\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "a1\n")], "A").await;
    let by_hand = new_commit(&mut tx, &[&a], &[("a.txt", "a0\n")], "undo A by hand").await;
    bookmark(&mut tx, "main", &by_hand);
    fx.commit(tx, "setup").await;

    let error = revert_plan(&fx, &by_hand, &[&a]).await.unwrap_err();
    assert!(matches!(error, RevertError::Empty), "{error:?}");
}

#[tokio::test]
async fn a_commit_off_the_first_parent_path_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_commit_off_the_first_parent_path_is_refused_on(backend).await;
    }
}

async fn a_commit_off_the_first_parent_path_is_refused_on(backend: TestBackend) {
    use reef_lib::jj::revert::RevertError;
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "a0\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "a1\n")], "A").await;
    let side = new_commit(
        &mut tx,
        &[&base],
        &[("a.txt", "a0\n"), ("s.txt", "s\n")],
        "side",
    )
    .await;
    let merge = new_commit(
        &mut tx,
        &[&a, &side],
        &[("a.txt", "a1\n"), ("s.txt", "s\n")],
        "merge",
    )
    .await;
    bookmark(&mut tx, "main", &merge);
    fx.commit(tx, "setup").await;

    let error = revert_plan(&fx, &merge, &[&side]).await.unwrap_err();
    assert!(
        matches!(&error, RevertError::NotOnDestination { commit, walked_out: false } if *commit == hex(&side)),
        "{error:?}"
    );
    let error = revert_plan(&fx, &merge, &[&a, &side]).await.unwrap_err();
    assert!(
        matches!(&error, RevertError::NotOnDestination { commit, .. } if *commit == hex(&side)),
        "the first missing one: {error:?}"
    );
    assert!(revert_plan(&fx, &merge, &[&a]).await.is_ok());
}

#[tokio::test]
async fn a_merge_reverts_what_it_brought_onto_the_destination() {
    for backend in TestBackend::ALL {
        backend.announce();
        a_merge_reverts_what_it_brought_onto_the_destination_on(backend).await;
    }
}

async fn a_merge_reverts_what_it_brought_onto_the_destination_on(backend: TestBackend) {
    use reef_lib::jj::revert::RevertError;
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "a0\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "a1\n")], "A").await;
    let side = new_commit(
        &mut tx,
        &[&base],
        &[("a.txt", "a0\n"), ("s.txt", "s\n")],
        "side",
    )
    .await;
    let merge = new_commit(
        &mut tx,
        &[&a, &side],
        &[("a.txt", "a1\n"), ("s.txt", "s\n"), ("m.txt", "m\n")],
        "merge",
    )
    .await;
    let clean = new_commit(
        &mut tx,
        &[&merge, &side],
        &[("a.txt", "a1\n"), ("s.txt", "s\n"), ("m.txt", "m\n")],
        "a clean merge",
    )
    .await;
    bookmark(&mut tx, "main", &merge);
    fx.commit(tx, "setup").await;

    // Against its first parent, as `git revert -m 1`: the side branch's
    // s.txt goes with the merge's own m.txt.
    let plan = revert_plan(&fx, &merge, &[&merge]).await.unwrap();
    let expected = tree_of(&fx, &[("a.txt", "a1\n")]).await;
    assert_eq!(plan.tree.tree_ids(), expected.tree_ids());

    let mut tx = fx.tx();
    bookmark(&mut tx, "main", &clean);
    fx.commit(tx, "move main").await;
    let error = revert_plan(&fx, &clean, &[&clean]).await.unwrap_err();
    assert!(matches!(error, RevertError::Empty), "{error:?}");
}

#[tokio::test]
async fn revert_requests_are_checked_first() {
    for backend in TestBackend::ALL {
        backend.announce();
        revert_requests_are_checked_first_on(backend).await;
    }
}

async fn revert_requests_are_checked_first_on(backend: TestBackend) {
    use reef_lib::jj::revert::{RevertError, plan};
    let mut fx = Fixture::new(backend).await;
    let mut tx = fx.tx();
    let base = new_commit(&mut tx, &[], &[("a.txt", "a0\n")], "base").await;
    let a = new_commit(&mut tx, &[&base], &[("a.txt", "a1\n")], "A").await;
    bookmark(&mut tx, "main", &a);
    fx.commit(tx, "setup").await;
    let head = fx.head();
    let full = a.id().hex();

    let refused = |error: &RevertError| format!("{error:?}");
    for (commits, want) in [
        (vec![], "NoCommits"),
        (vec![full.clone(); 33], "TooMany(33)"),
        (vec![full[..12].to_owned()], "InvalidCommit"),
        (vec![full.to_uppercase()], "InvalidCommit"),
        (vec![full.clone(), full.clone()], "InvalidCommit"),
    ] {
        let error = plan(&head, "main", hex(&a).as_str(), &commits, None)
            .await
            .unwrap_err();
        assert!(refused(&error).starts_with(want), "{commits:?}: {error:?}");
    }
    let error = plan(
        &head,
        "main",
        hex(&base).as_str(),
        std::slice::from_ref(&full),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, RevertError::Moved { expected, head } if *expected == hex(&base) && *head == hex(&a)),
        "{error:?}"
    );
    for expected in ["", "abc", &full.to_uppercase()] {
        let error = plan(&head, "main", expected, std::slice::from_ref(&full), None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, RevertError::InvalidCommit(_)),
            "{expected:?}: {error:?}"
        );
    }
    let unknown = "ab".repeat(head.store().commit_id_length());
    let error = plan(
        &head,
        "main",
        hex(&a).as_str(),
        std::slice::from_ref(&unknown),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            &error,
            RevertError::NotOnDestination {
                walked_out: false,
                ..
            }
        ),
        "an id the repository lacks is refused without a walk: {error:?}"
    );
    assert_eq!(
        reef_lib::jj::revert::destination(&head, "").unwrap(),
        "main"
    );
    assert!(matches!(
        reef_lib::jj::revert::destination(&head, "main@origin"),
        Err(RevertError::Destination(_))
    ));
    for missing in ["release", "main@origin"] {
        let error = plan(
            &head,
            missing,
            hex(&a).as_str(),
            std::slice::from_ref(&full),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, RevertError::Destination(_)), "{error:?}");
    }
}
