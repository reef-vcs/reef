//! A Reef-backend repository's pushes to a store (R4.03 PR 10c), against `MemoryStore`. An
//! object marked `on_store` may later be removed here, so most of those about objects are about
//! when a mark is not set, or is cleared. The rest, at the end, are about the evidence and
//! provenance a push sends after the ref.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{TestBackend, TestDaemon, test_settings};
use jj_lib::backend::{CommitId, CopyId, TreeValue};
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{RefName, RemoteName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use reef_api::store::auth::{AuthError, Authorizer, Caller, Resource, Scope, ScopeAuthorizer};
use reef_api::store::v1 as store_v1;
use reef_api::v1::{
    Access, AddEvidenceRequest, CreateIdentityRequest, CreateWorkspaceRequest, GetChangeRequest,
    IdentityKind, IfNotJj, OidcMatchSpec,
};
use reef_client::remote::{RemoteUrl, Token};
use reef_daemon::client::keyless::KeylessOptions;
use reef_daemon::db::{
    AttestationKind, Db, DbError, Owing, SeenRows, StoreRemoteRow, StoreStop, TipsUpdate,
};
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::sync::{
    OmittedPart, Part, PushPoint, SentAttestations, StorePush, StorePushError, StorePushTarget,
    StorePushed, push,
};
use reef_error::{Classify as _, ErrorKind};
use reef_evidence::session::{Actor, Authority, IssuerKind, certify, check_certificate};
use reef_evidence::witness::{WitnessKind, WitnessStatement, sign_witness};
use reef_evidence::{Claim, KeyId, Outcome, SigningKey, TreeDigest, sha256_hex};
use reef_lib::jj::remote_view::Tip;
use reef_objects::ObjectId;
use reef_pack::ObjectCache;
use reef_store_testing::conformance::{Control as _, Snapshot};
use reef_store_testing::{MemoryStore, MemoryStoreBuilder};
use reef_sync::{
    AttestationQuery, Credential, MemoryPositions, NewAttestation, Position, PushError, PushId,
    RefKey, RefUpdate, Repository, Store, StoreRemote, StoredAttestation, SyncError,
};
use reef_testing::sigstore::San;
use reef_testing::sigstore::fake::FakeSigstore;
use tokio::sync::oneshot;

const TOKEN: &str = "reef_0123456789abcdef_a-secret-nobody-may-see";
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;
/// How long a test's push waits for its sender, unless the test is about the waiting: long
/// enough that a busy machine never has the push answer first.
const LONG_WAIT: Duration = Duration::from_secs(60);

/// A `MemoryStore` with one repository.
struct FakeStore {
    memory: Arc<MemoryStore>,
    id: String,
    /// The store before it had the repository.
    empty: Snapshot,
}

impl FakeStore {
    async fn start(builder: MemoryStoreBuilder) -> FakeStore {
        let memory = Arc::new(builder.token(TOKEN, Scope::Admin).start().await.unwrap());
        let mut store = FakeStore {
            empty: memory.snapshot(),
            memory,
            id: String::new(),
        };
        store.id = store
            .connect()
            .await
            .create_repository("sync", "main")
            .await
            .unwrap()
            .id;
        store
    }

    fn remote(&self) -> StoreRemote {
        let endpoint = self.memory.endpoint();
        StoreRemote {
            url: RemoteUrl::parse(&endpoint.url).unwrap(),
            pin: Some(endpoint.pin),
        }
    }

    fn credential(&self) -> Credential {
        Credential {
            remote: self.remote(),
            token: Token::new(TOKEN),
        }
    }

    async fn connect(&self) -> Store {
        Store::connect(&self.remote(), &self.credential())
            .await
            .unwrap()
    }

    /// Another writer: its own saved position, so a restore of the store does not stop it.
    async fn writer(&self) -> Repository {
        self.connect()
            .await
            .repository(&self.id, Arc::new(MemoryPositions::default()))
            .await
            .unwrap()
    }

    /// Every attestation the store holds, in the order it took them.
    async fn attestations(&self) -> Vec<StoredAttestation> {
        self.writer()
            .await
            .list_attestations(AttestationQuery::default())
            .await
            .unwrap()
    }

    /// Puts one attestation as another writer would, ahead of a push.
    async fn took(&self, attestation: store_v1::Attestation, change_ids: Vec<String>) {
        let row = NewAttestation {
            attestation,
            change_ids,
        };
        self.writer().await.put_attestations(&[row]).await.unwrap();
    }

    /// The store's bookmarks and where they are.
    async fn bookmarks(&self) -> Vec<(String, ObjectId)> {
        let listed = self.writer().await.list_refs(&[], &[]).await.unwrap();
        listed
            .refs
            .into_iter()
            .map(|r| (r.key.name().to_owned(), r.commit))
            .collect()
    }
}

async fn init_repository(daemon: &TestDaemon, name: &str, backend: TestBackend) -> PathBuf {
    let root = daemon.tmp.path().join(name);
    std::fs::create_dir(&root).unwrap();
    let init = root.clone();
    tokio::task::spawn_blocking(move || {
        backend.init(&init, &test_settings()).unwrap();
    })
    .await
    .unwrap();
    root
}

async fn register(daemon: &TestDaemon, root: &Path) -> RepoId {
    let registered = daemon
        .client
        .register_repository(root, IfNotJj::Fail)
        .await
        .unwrap();
    registered.repository.unwrap().id.parse().unwrap()
}

/// A daemon with one Reef-backend repository that has the store remote `origin`.
struct Fixture {
    daemon: TestDaemon,
    root: PathBuf,
    repo: RepoId,
}

impl Fixture {
    async fn new(store: &FakeStore) -> Fixture {
        let daemon = TestDaemon::start().await;
        let root = init_repository(&daemon, "repo", TestBackend::Reef).await;
        Fixture::register(daemon, root, store).await
    }

    /// A second daemon, with its own state directory, on `root`.
    async fn sharing(root: &Path, store: &FakeStore) -> Fixture {
        Fixture::register(TestDaemon::start().await, root.to_owned(), store).await
    }

    async fn register(daemon: TestDaemon, root: PathBuf, store: &FakeStore) -> Fixture {
        let repo = register(&daemon, &root).await;
        let fixture = Fixture { daemon, root, repo };
        fixture.add_remote(store, 0).unwrap();
        fixture.set_push_wait(LONG_WAIT);
        fixture
    }

    /// Records the store remote `origin`, as clone and migration do.
    fn add_remote(&self, store: &FakeStore, sequence: u64) -> Result<(), DbError> {
        let position = Position { epoch: 1, sequence };
        let cache = ObjectCache::open(&self.reef_dir()).unwrap();
        self.db().insert_store_remote(
            &cache,
            self.repo,
            "origin",
            &store.remote(),
            &store.id,
            position,
        )
    }

    /// The daemon again, on the same state directory.
    async fn restart(self) -> Fixture {
        let Fixture { daemon, root, repo } = self;
        let fixture = Fixture {
            daemon: daemon.restart().await,
            root,
            repo,
        };
        fixture.set_push_wait(LONG_WAIT);
        fixture
    }

    fn db(&self) -> &Db {
        &self.daemon.handle.state().db
    }

    fn reef_dir(&self) -> PathBuf {
        self.root.join(".jj/repo/store/reef")
    }

    fn database(&self) -> PathBuf {
        self.daemon.config.paths.state_dir.join("reef.sqlite3")
    }

    fn request(&self, store: &FakeStore, target: StorePushTarget) -> StorePush {
        StorePush {
            repo: self.repo,
            remote: "origin".to_owned(),
            credential: store.credential(),
            target,
            agent: "a-test".to_owned(),
        }
    }

    async fn push(&self, store: &FakeStore, name: &str) -> Result<StorePushed, StorePushError> {
        push(
            self.daemon.handle.state(),
            self.request(store, bookmark_target(name)),
        )
        .await
    }

    /// The same push on a task of its own, for a test to act while it runs.
    fn start_push(
        &self,
        store: &FakeStore,
        name: &str,
    ) -> tokio::task::JoinHandle<Result<StorePushed, StorePushError>> {
        let state = Arc::clone(self.daemon.handle.state());
        let request = self.request(store, bookmark_target(name));
        tokio::spawn(async move { push(&state, request).await })
    }

    /// Calls `act` at the first `point` a push reaches; `true` ends that push there.
    fn at(&self, point: PushPoint, act: impl Fn() -> bool + Send + Sync + 'static) {
        let done = AtomicBool::new(false);
        self.daemon
            .handle
            .state()
            .store_pushes
            .set_hook(move |reached| {
                reached == point && !done.swap(true, Ordering::SeqCst) && act()
            });
    }

    /// Commits `files` on `parent` as `jj` would, outside the daemon, and moves `name` there.
    async fn commit(
        &self,
        name: &str,
        parent: Option<ObjectId>,
        files: &[(&str, &str)],
    ) -> ObjectId {
        self.write(name, Change::On(parent), files).await
    }

    async fn write(&self, name: &str, change: Change, files: &[(&str, &str)]) -> ObjectId {
        let (root, name) = (self.root.clone(), name.to_owned());
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        tokio::task::spawn_blocking(move || write_commit(&root, &name, &change, &files))
            .await
            .unwrap()
    }

    /// Where the view has `origin`'s bookmark `name`.
    async fn tracked(&self, name: &str) -> Option<ObjectId> {
        let (root, name) = (self.root.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || {
            let repo = load(&root);
            let symbol = RefName::new(&name).to_remote_symbol(RemoteName::new("origin"));
            repo.view()
                .get_remote_bookmark(symbol)
                .target
                .as_normal()
                .map(|id| ObjectId::from_bytes(id.as_bytes()).unwrap())
        })
        .await
        .unwrap()
    }

    /// How many objects the cache marks as held by a store.
    fn marked(&self) -> i64 {
        let conn = rusqlite::Connection::open(self.reef_dir().join("index.sqlite3")).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        conn.query_row(
            "SELECT count(*) FROM objects WHERE on_store = 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn is_marked(&self, id: ObjectId) -> bool {
        let cache = ObjectCache::open(&self.reef_dir()).unwrap();
        cache.stat(&id).unwrap().unwrap().on_store
    }

    /// Runs SQL on the daemon's database, as another process or a later PR's command would.
    fn sql(&self, sql: &str) {
        let conn = rusqlite::Connection::open(self.database()).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn save_sent(&self, name: &str, commit: ObjectId) {
        let key = RefKey::Bookmark(name.to_owned());
        self.db()
            .save_sent_commit(self.repo, "origin", &key, None, commit)
            .unwrap();
    }

    fn made_at(&self, id: u64) -> i64 {
        let key = format!("push_staging:{}:{id:016x}", self.repo.as_hex());
        let value = self.db().meta(&key).unwrap().expect("the id is saved");
        let value: serde_json::Value = serde_json::from_str(&value).unwrap();
        value["made_at"].as_i64().unwrap()
    }

    /// The objects `tip` reaches that no mark covers.
    fn unmarked(&self, tip: ObjectId) -> Vec<ObjectId> {
        ObjectCache::open(&self.reef_dir())
            .unwrap()
            .local_only(&[tip])
            .unwrap()
    }

    fn stopped(&self) -> Option<StoreStop> {
        self.db()
            .store_remote(self.repo, "origin")
            .unwrap()
            .unwrap()
            .stopped
    }

    fn staging_ids(&self, name: &str) -> Vec<PushId> {
        self.db()
            .staging_ids(self.repo, "origin", &RefKey::Bookmark(name.to_owned()))
            .unwrap()
    }

    fn save_staging_id(&self, name: &str, id: u64, age_days: i64) {
        let key = RefKey::Bookmark(name.to_owned());
        let made = Timestamp(Timestamp::now().0 - age_days * DAY_MILLIS);
        self.db()
            .save_staging_id(self.repo, "origin", &key, PushId(id), made)
            .unwrap();
    }
}

enum Change {
    /// A new change on a commit, or on the root commit.
    On(Option<ObjectId>),
    /// A rewrite of a commit: the same change.
    Rewrite(ObjectId),
    /// The same change and tree, described again, as the number says.
    Describe(ObjectId, u8),
    /// The change of the first moved onto the second: its tree is the second's with the
    /// files, as a landing gives it.
    Onto(ObjectId, ObjectId),
}

fn bookmark_target(name: &str) -> StorePushTarget {
    StorePushTarget::Bookmark {
        name: name.to_owned(),
        force: false,
    }
}

fn load(root: &Path) -> Arc<ReadonlyRepo> {
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &reef_lib::jj::store_factories(Arc::new(reef_lib::jj::NoSources)),
            &jj_lib::default_backend_factories::default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

fn write_commit(root: &Path, name: &str, change: &Change, files: &[(String, String)]) -> ObjectId {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = Arc::clone(tx.repo().store());
    let id = |commit: ObjectId| CommitId::new(commit.as_bytes().to_vec());
    if let Change::Describe(old, n) = *change {
        let old = pollster::block_on(store.get_commit_async(&id(old))).unwrap();
        let described = tx.repo_mut().rewrite_commit(&old);
        let described = described.set_description(format!("described {n}"));
        let commit = pollster::block_on(described.write()).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
        pollster::block_on(tx.commit("outside")).unwrap();
        return ObjectId::from_bytes(commit.id().as_bytes()).unwrap();
    }
    let mut onto = None;
    let (base, rewritten) = match *change {
        Change::Describe(..) => unreachable!("written above"),
        Change::Onto(old, parent) => {
            let parent = pollster::block_on(store.get_commit_async(&id(parent))).unwrap();
            onto = Some((
                pollster::block_on(store.get_commit_async(&id(old))).unwrap(),
                parent.id().clone(),
            ));
            (parent, false)
        }
        Change::On(parent) => {
            let parent = parent.map_or_else(|| store.root_commit_id().clone(), id);
            (
                pollster::block_on(store.get_commit_async(&parent)).unwrap(),
                false,
            )
        }
        Change::Rewrite(old) => (
            pollster::block_on(store.get_commit_async(&id(old))).unwrap(),
            true,
        ),
    };
    let mut builder = MergedTreeBuilder::new(base.tree());
    for (path, text) in files {
        let path = RepoPathBuf::from_internal_string(path.clone()).unwrap();
        let file = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id: file,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let commit = if let Some((old, parent)) = onto {
        let moved = tx.repo_mut().rewrite_commit(&old);
        let moved = moved.set_parents(vec![parent]).set_tree(tree);
        let commit = pollster::block_on(moved.write()).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        commit
    } else if rewritten {
        let commit =
            pollster::block_on(tx.repo_mut().rewrite_commit(&base).set_tree(tree).write()).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        commit
    } else {
        let builder = tx.repo_mut().new_commit(vec![base.id().clone()], tree);
        pollster::block_on(builder.set_description("outside").write()).unwrap()
    };
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("outside")).unwrap();
    ObjectId::from_bytes(commit.id().as_bytes()).unwrap()
}

fn write_chain(root: &Path, name: &str, parent: Option<ObjectId>, count: usize) -> Vec<ObjectId> {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = Arc::clone(tx.repo().store());
    let mut last = parent.map_or_else(
        || store.root_commit_id().clone(),
        |id| CommitId::new(id.as_bytes().to_vec()),
    );
    let mut tree = pollster::block_on(store.get_commit_async(&last))
        .unwrap()
        .tree();
    let mut written = Vec::new();
    for _ in 0..count {
        // Holding its parent's id, so that no two commits have one tree, and no tree grows.
        let path = RepoPathBuf::from_internal_string(name.to_owned()).unwrap();
        let text = last.hex();
        let file = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        let mut builder = MergedTreeBuilder::new(tree);
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id: file,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        tree = pollster::block_on(builder.write_tree()).unwrap();
        let commit = tx.repo_mut().new_commit(vec![last], tree.clone());
        let commit = pollster::block_on(commit.write()).unwrap();
        last = commit.id().clone();
        written.push(ObjectId::from_bytes(last.as_bytes()).unwrap());
    }
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::normal(last));
    pollster::block_on(tx.commit("chain")).unwrap();
    written
}

/// Records `origin`'s bookmark `name` at `commit`, as an import of the store's refs would.
fn see_on_origin(root: &Path, name: &str, commit: ObjectId) {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let symbol = RefName::new(name).to_remote_symbol(RemoteName::new("origin"));
    tx.repo_mut().set_remote_bookmark(
        symbol,
        RemoteRef {
            target: RefTarget::normal(CommitId::new(commit.as_bytes().to_vec())),
            state: RemoteRefState::Tracked,
        },
    );
    pollster::block_on(tx.commit("seen")).unwrap();
}

/// A push held where the store has answered and nothing is recorded.
struct Held {
    push: tokio::task::JoinHandle<Result<StorePushed, StorePushError>>,
    go: mpsc::Sender<()>,
}

impl Held {
    async fn release(self) -> Result<StorePushed, StorePushError> {
        drop(self.go);
        self.push.await.unwrap()
    }
}

async fn hold_at_answered(fixture: &Fixture, store: &FakeStore, name: &str) -> Held {
    let (reached, answered) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    let release = Mutex::new(release);
    fixture.at(PushPoint::Answered, move || {
        reached.send(()).unwrap();
        let _ = release.lock().unwrap().recv();
        false
    });
    let push = fixture.start_push(store, name);
    tokio::task::spawn_blocking(move || answered.recv_timeout(Duration::from_secs(60)))
        .await
        .unwrap()
        .expect("an answer");
    Held { push, go }
}

/// Lets every call of a running push through until its first `UpdateRefs`, which it holds
/// until the sender is used.
async fn hold_update_refs(
    memory: &MemoryStore,
    mut gate: (oneshot::Receiver<()>, oneshot::Sender<()>),
) -> oneshot::Sender<()> {
    loop {
        let (held, release) = gate;
        tokio::time::timeout(Duration::from_secs(60), held)
            .await
            .expect("a call")
            .unwrap();
        if memory
            .calls()
            .last()
            .is_some_and(|call| call == "UpdateRefs")
        {
            return release;
        }
        gate = memory.hold_call(1);
        drop(release);
    }
}

fn update(name: &str, expected: Option<ObjectId>, new: Option<ObjectId>) -> RefUpdate {
    RefUpdate {
        key: RefKey::Bookmark(name.to_owned()),
        expected,
        new,
        visibility: reef_api::store::v1::Visibility::Unspecified,
    }
}

fn refused_as_moved(error: &StorePushError) -> bool {
    matches!(
        error,
        StorePushError::Push {
            source: PushError::Store(SyncError::RefMoved { .. }),
            ..
        }
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_sends_the_bookmark_records_it_and_marks_what_it_reached() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.commit, tip);
    assert!(pushed.recorded.is_some());
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
    assert_eq!(fixture.tracked("main").await, Some(tip));
    assert_eq!(fixture.unmarked(tip), []);

    let again = fixture.push(&store, "main").await.unwrap();

    assert_eq!(again.recorded, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bookmark_moves_as_a_git_push_would_let_it() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let base = fixture.commit("main", None, &[("a", "one")]).await;
    let first = fixture.commit("main", Some(base), &[("a", "two")]).await;
    fixture.push(&store, "main").await.unwrap();

    let rewritten = fixture
        .write("main", Change::Rewrite(first), &[("a", "three")])
        .await;
    fixture.push(&store, "main").await.unwrap();
    assert_eq!(store.bookmarks().await, [("main".to_owned(), rewritten)]);

    let sideways = fixture.commit("main", Some(base), &[("b", "other")]).await;
    let refused = fixture.push(&store, "main").await.unwrap_err();
    let StorePushError::Bookmark(why) = &refused else {
        panic!("{refused:?}");
    };
    assert!(why.to_string().contains("force"), "{why}");
    assert_eq!(store.bookmarks().await, [("main".to_owned(), rewritten)]);

    let forced = StorePushTarget::Bookmark {
        name: "main".to_owned(),
        force: true,
    };
    push(
        fixture.daemon.handle.state(),
        fixture.request(&store, forced),
    )
    .await
    .unwrap();
    assert_eq!(store.bookmarks().await, [("main".to_owned(), sideways)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_ref_is_pushed_and_leaves_the_view_alone() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let target = StorePushTarget::Change {
        commit: tip,
        expected: None,
        force: false,
    };

    let pushed = push(
        fixture.daemon.handle.state(),
        fixture.request(&store, target),
    )
    .await
    .unwrap();

    assert_eq!(pushed.recorded, None);
    let listed = store.writer().await.list_refs(&[], &[]).await.unwrap();
    assert_eq!(listed.refs.len(), 1, "{:?}", listed.refs);
    assert!(matches!(listed.refs[0].key, RefKey::ChangeId(_)));
    assert_eq!(listed.refs[0].commit, tip);
    assert_eq!(fixture.tracked("main").await, None);
    assert_eq!(fixture.unmarked(tip), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_going_back_stops_the_push() {
    for restored in [false, true] {
        let store = FakeStore::start(MemoryStore::builder()).await;
        let fixture = Fixture::new(&store).await;
        let empty = store.memory.snapshot();
        let tip = fixture.commit("main", None, &[("a", "one")]).await;
        fixture.push(&store, "main").await.unwrap();
        assert!(fixture.marked() > 0);
        if restored {
            store.memory.simulate_restore(empty);
        } else {
            store.memory.simulate_rollback(&empty);
        }
        fixture.commit("main", Some(tip), &[("a", "two")]).await;

        let error = fixture.push(&store, "main").await.unwrap_err();

        let expected = if restored {
            StoreStop::Restored
        } else {
            StoreStop::RolledBack
        };
        assert!(
            matches!(error, StorePushError::NowStopped { why, .. } if why == expected),
            "{error:?}"
        );
        assert_eq!(fixture.stopped(), Some(expected));
        assert_eq!(fixture.marked(), 0);
        assert_eq!(fixture.tips(), [], "{expected:?}");

        let calls = store.memory.calls().len();
        let refused = fixture.push(&store, "main").await.unwrap_err();

        assert!(
            matches!(refused, StorePushError::Stopped { why, .. } if why == expected),
            "{refused:?}"
        );
        assert_eq!(store.memory.calls().len(), calls, "nothing was sent");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_stopping_clears_again() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    store.memory.simulate_restore(empty);
    fixture.at(PushPoint::Cleared, || true);

    fixture.push(&store, "main").await.unwrap_err();

    assert_eq!(fixture.marked(), 0, "cleared before the stop is saved");
    assert_eq!(fixture.stopped(), None);
    let conn = rusqlite::Connection::open(fixture.reef_dir().join("index.sqlite3")).unwrap();
    conn.execute("UPDATE objects SET on_store = 1", []).unwrap();
    assert_eq!(fixture.unmarked(tip), []);

    let error = fixture.push(&store, "main").await.unwrap_err();

    assert!(
        matches!(error, StorePushError::NowStopped { .. }),
        "{error:?}"
    );
    assert_eq!(fixture.stopped(), Some(StoreStop::Restored));
    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_resumed_after_retention_uploads_again() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let writer = store.writer().await;
    // Another writer makes `main` under the first push, after its upload.
    let gate = store.memory.hold_call(1);
    let running = fixture.start_push(&store, "main");
    let release = hold_update_refs(&store.memory, gate).await;
    let other = fixture.commit("other", None, &[("b", "theirs")]).await;
    fixture.push(&store, "other").await.unwrap();
    writer
        .update_refs(&[update("main", None, Some(other))], "", "")
        .await
        .unwrap();
    drop(release);
    let error = running.await.unwrap().unwrap_err();
    assert!(refused_as_moved(&error), "{error:?}");
    assert_ne!(fixture.unmarked(tip), [], "nothing of it is marked");

    writer
        .update_refs(&[update("main", Some(other), None)], "", "")
        .await
        .unwrap();
    assert!(store.memory.advance_clock(Duration::from_hours(25)));
    assert!(store.memory.collect());
    fixture.push(&store, "main").await.unwrap();

    let held = writer.check_objects(&[tip]).await.unwrap();
    assert_eq!(held, [reef_sync::ObjectState::Complete]);
    assert_eq!(fixture.unmarked(tip), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_the_old_epoch_marks_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.commit("other", None, &[("b", "two")]).await;
    let (reached, answered) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    let release = Mutex::new(release);
    fixture.at(PushPoint::Answered, move || {
        reached.send(()).unwrap();
        let _ = release.lock().unwrap().recv();
        false
    });
    let first = fixture.start_push(&store, "main");
    tokio::task::spawn_blocking(move || answered.recv_timeout(Duration::from_secs(60)))
        .await
        .unwrap()
        .expect("the first answer");
    store.memory.simulate_restore(empty);
    let error = fixture.push(&store, "other").await.unwrap_err();
    assert!(
        matches!(error, StorePushError::NowStopped { .. }),
        "{error:?}"
    );

    drop(go);
    first.await.unwrap().unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clear_after_the_check_still_leaves_no_mark() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.commit("other", None, &[("b", "two")]).await;
    let (reached, checked) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    let release = Mutex::new(release);
    fixture.at(PushPoint::Checked, move || {
        reached.send(()).unwrap();
        let _ = release.lock().unwrap().recv();
        false
    });
    let first = fixture.start_push(&store, "main");
    tokio::task::spawn_blocking(move || checked.recv_timeout(Duration::from_secs(60)))
        .await
        .unwrap()
        .expect("the first mark");
    store.memory.simulate_restore(empty);
    // The clear and the stop do not wait for the held push, which has passed its checks.
    let error = fixture.push(&store, "other").await.unwrap_err();
    assert!(
        matches!(error, StorePushError::NowStopped { .. }),
        "{error:?}"
    );

    drop(go);
    first.await.unwrap().unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_between_the_answer_and_the_mark_marks_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    let database = fixture.database();
    // What `reset` leaves (PR 11): a newer epoch and no stop.
    fixture.at(PushPoint::Answered, move || {
        let conn = rusqlite::Connection::open(&database).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        conn.execute("UPDATE store_remotes SET epoch = 2", [])
            .unwrap();
        false
    });

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_position_never_moves_back_or_past_a_stop() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let at = |epoch, sequence| Position { epoch, sequence };
    let advance = |position| {
        fixture
            .db()
            .advance_store_position(fixture.repo, "origin", position)
            .unwrap()
    };
    let saved = || {
        let row = fixture.db().store_remote(fixture.repo, "origin").unwrap();
        row.unwrap().position
    };

    assert!(advance(at(1, 7)));
    assert!(advance(at(1, 3)));
    assert_eq!(saved(), at(1, 7));
    assert!(!advance(at(2, 9)));
    assert_eq!(saved(), at(1, 7));
    let conn = rusqlite::Connection::open(fixture.database()).unwrap();
    conn.execute("UPDATE store_remotes SET stopped = 'STORE_ROLLED_BACK'", [])
        .unwrap();
    assert!(!advance(at(1, 9)));
    assert_eq!(saved(), at(1, 7));
}

#[tokio::test(flavor = "multi_thread")]
async fn staging_marks_nothing() {
    let store = FakeStore::start(
        MemoryStore::builder()
            .unreferenced_object_quota(30)
            .max_batch_entries(10),
    )
    .await;
    let fixture = Fixture::new(&store).await;
    let mut tip = None;
    for n in 0..20 {
        let text = n.to_string();
        tip = Some(fixture.commit("main", tip, &[("a", &text)]).await);
    }
    let mut gate = store.memory.hold_call(1);
    let mut running = fixture.start_push(&store, "main");
    let mut updates = 0;
    // Each call of the push waits while the marks are counted.
    loop {
        let (held, release) = gate;
        tokio::select! {
            pushed = &mut running => {
                pushed.unwrap().unwrap();
                break;
            }
            _ = held => {}
        }
        assert_eq!(fixture.marked(), 0, "{:?}", store.memory.calls());
        updates += usize::from(
            store
                .memory
                .calls()
                .last()
                .is_some_and(|call| call == "UpdateRefs"),
        );
        gate = store.memory.hold_call(1);
        drop(release);
    }

    assert!(updates > 1, "it staged: {:?}", store.memory.calls());
    assert_eq!(fixture.unmarked(tip.unwrap()), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_pushes_from_one_daemon_take_turns() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let gate = store.memory.hold_call(1);
    let first = fixture.start_push(&store, "main");
    let release = hold_update_refs(&store.memory, gate).await;
    let calls = store.memory.calls().len();

    let second = fixture.start_push(&store, "main");
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(store.memory.calls().len(), calls, "the second waits");
    drop(release);
    assert!(first.await.unwrap().unwrap().recorded.is_some());
    // It starts from the first's result: the view already has the bookmark.
    assert_eq!(second.await.unwrap().unwrap().recorded, None);
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_daemons_racing_one_bookmark_lose_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let (ours, theirs) = (Fixture::new(&store).await, Fixture::new(&store).await);
    let mine = ours.commit("main", None, &[("a", "mine")]).await;
    let other = theirs.commit("main", None, &[("a", "theirs")]).await;
    let gate = store.memory.hold_call(1);
    let running = ours.start_push(&store, "main");
    let release = hold_update_refs(&store.memory, gate).await;
    theirs.push(&store, "main").await.unwrap();
    drop(release);

    let error = running.await.unwrap().unwrap_err();

    assert!(refused_as_moved(&error), "{error:?}");
    assert_eq!(store.bookmarks().await, [("main".to_owned(), other)]);
    assert_eq!(ours.marked(), 0);
    assert_eq!(ours.tracked("main").await, None);
    assert_ne!(ours.unmarked(mine), []);

    // Nor does a later push overwrite it: what is expected is the view's, not the store's.
    let again = ours.push(&store, "main").await.unwrap_err();

    assert!(refused_as_moved(&again), "{again:?}");
    assert_eq!(store.bookmarks().await, [("main".to_owned(), other)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_answer_is_recorded_by_the_next_push() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.at(PushPoint::Answered, || true);
    fixture.push(&store, "main").await.unwrap_err();
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
    assert_eq!(fixture.tracked("main").await, None);
    assert_eq!(fixture.marked(), 0);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert!(pushed.recorded.is_some());
    assert_eq!(fixture.tracked("main").await, Some(tip));
    assert_eq!(fixture.unmarked(tip), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_record_marks_nothing_and_the_next_push_works() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.at(PushPoint::Recorded, || true);
    fixture.push(&store, "main").await.unwrap_err();
    assert_eq!(fixture.tracked("main").await, Some(tip));
    assert_eq!(fixture.marked(), 0);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.recorded, None);
    assert_eq!(fixture.unmarked(tip), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_store_with_the_same_repository_id_is_sent_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    let other = FakeStore::start(MemoryStore::builder()).await;
    // A copy of the first store: the same repository under the same id, at another URL.
    other.memory.simulate_rollback(&store.memory.snapshot());
    let calls = other.memory.calls().len();
    let request = StorePush {
        credential: other.credential(),
        ..fixture.request(&store, bookmark_target("main"))
    };

    let error = push(fixture.daemon.handle.state(), request)
        .await
        .unwrap_err();

    assert!(
        matches!(error, StorePushError::OtherEndpoint(_)),
        "{error:?}"
    );
    assert!(!format!("{error:?} {error}").contains(TOKEN));
    assert_eq!(other.memory.calls().len(), calls);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staging_id_is_forgotten_after_eight_days() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.save_staging_id("main", 1, 9);
    fixture.save_staging_id("main", 2, 1);
    fixture.save_staging_id("other", 3, 9);

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(fixture.staging_ids("main"), [PushId(2)]);
    assert_eq!(
        fixture.staging_ids("other"),
        [PushId(3)],
        "only the pushed ref's are looked at"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_repository_removes_its_staging_ids() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.save_staging_id("main", 1, 0);
    fixture.save_sent("main", ObjectId::of(b"sent"));

    fixture
        .daemon
        .client
        .forget_repository(&fixture.repo.to_string())
        .await
        .unwrap();

    assert_eq!(fixture.staging_ids("main"), []);
    let conn = rusqlite::Connection::open(fixture.database()).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'push_staging:%' OR key LIKE 'push_sent:%'
               OR key LIKE 'store_endpoint:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_state_directory_shares_no_staging_id() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.save_staging_id("main", 1, 0);
    fixture.save_sent("main", ObjectId::of(b"sent"));
    fixture.owe_one();
    let backup = fixture.daemon.tmp.path().join("backup");
    let mut stream = fixture.daemon.client.backup(&backup, "").await.unwrap();
    while stream.message().await.unwrap().is_some() {}
    let Fixture { daemon, repo, .. } = fixture;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let options = RestoreOptions {
        into: state_dir.clone(),
        repo: None,
        root: None,
        force: true,
        lease: stopped.config.file.lease.clone(),
        settings: test_settings(),
    };

    tokio::task::spawn_blocking(move || restore(&backup, &options))
        .await
        .unwrap()
        .unwrap();

    let db = Db::open(&state_dir.join("reef.sqlite3")).unwrap();
    let key = RefKey::Bookmark("main".to_owned());
    assert_eq!(db.staging_ids(repo, "origin", &key).unwrap(), []);
    assert_eq!(db.sent_commits(repo, "origin", &key, None).unwrap(), []);
    // What the backup knew was owed and given stays so: tips older than the store's only
    // owe more.
    assert_eq!(db.count_owed_attestations(repo, "origin").unwrap(), 1);
    assert_eq!(db.attestation_tips(repo, "origin").unwrap().len(), 1);
    let row = db.store_remote(repo, "origin").unwrap().unwrap();
    assert!(row.endpoint.is_some(), "the remote itself stays");
}

fn last_call(store: &FakeStore) -> String {
    store.memory.calls().pop().unwrap_or_default()
}

/// Starts a push of `name` and lets every call through until the one before its `UpdateRefs`
/// is held, then calls `arm` for the `UpdateRefs`.
async fn push_faulting_update_refs<T>(
    fixture: &Fixture,
    store: &FakeStore,
    name: &str,
    arm: impl FnOnce(&MemoryStore) -> T,
) -> (
    tokio::task::JoinHandle<Result<StorePushed, StorePushError>>,
    T,
) {
    let mut gate = store.memory.hold_call(1);
    let running = fixture.start_push(store, name);
    loop {
        let (held, release) = gate;
        tokio::time::timeout(Duration::from_secs(60), held)
            .await
            .expect("a call")
            .unwrap();
        // After its uploads the push reads the position once more, then updates the ref.
        if store
            .memory
            .calls()
            .ends_with(&["PutObjects".to_owned(), "GetRepository".to_owned()])
        {
            let armed = arm(&store.memory);
            drop(release);
            return (running, armed);
        }
        gate = store.memory.hold_call(1);
        drop(release);
    }
}

/// How a push can fail around its `UpdateRefs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// The store applied the update, and the daemon never learned it.
    LostAnswer,
    /// The store applied the update, and the daemon shut down before the answer.
    Shutdown,
    /// The daemon shut down, and the update never ran.
    NeverArrived,
}

/// Fails a push of `name` that way. The store has its commit unless the update never ran.
async fn fail_a_push(fixture: Fixture, store: &FakeStore, name: &str, failure: Failure) -> Fixture {
    if failure == Failure::LostAnswer {
        let (running, ()) = push_faulting_update_refs(&fixture, store, name, |memory| {
            memory.lose_answer(1);
            // The position of the answer that would show the update cannot be saved.
            fixture.sql(
                "CREATE TRIGGER deaf BEFORE UPDATE OF seen_sequence ON store_remotes
                 WHEN NEW.seen_sequence > OLD.seen_sequence
                 BEGIN SELECT RAISE(ABORT, 'full'); END",
            );
        })
        .await;
        running.await.unwrap().unwrap_err();
        assert!(store.memory.calls().iter().any(|call| call == "UpdateRefs"));
        fixture.sql("DROP TRIGGER deaf");
        return fixture;
    }
    let (running, stalled) = push_faulting_update_refs(&fixture, store, name, |memory| {
        memory.stall_call(1, failure == Failure::Shutdown)
    })
    .await;
    tokio::time::timeout(Duration::from_secs(60), stalled)
        .await
        .expect("the update")
        .unwrap();
    assert_eq!(last_call(store), "UpdateRefs", "{:?}", store.memory.calls());
    let fixture = fixture.restart().await;
    running.await.unwrap().unwrap_err();
    fixture
}

const FAILURES: [Failure; 3] = [
    Failure::LostAnswer,
    Failure::Shutdown,
    Failure::NeverArrived,
];

fn bookmark_at(bookmarks: &[(String, ObjectId)], name: &str) -> Option<ObjectId> {
    bookmarks
        .iter()
        .find(|(n, _)| n == name)
        .map(|&(_, commit)| commit)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_amend_after_a_push_that_failed_goes_through() {
    for failure in FAILURES {
        for pushed_before in [false, true] {
            let what = format!("{failure:?}, pushed before: {pushed_before}");
            let store = FakeStore::start(MemoryStore::builder()).await;
            let fixture = Fixture::new(&store).await;
            let base = fixture.commit("main", None, &[("a", "one")]).await;
            if pushed_before {
                fixture.push(&store, "main").await.unwrap();
            }
            let tip = fixture.commit("main", Some(base), &[("a", "two")]).await;
            let fixture = Box::pin(fail_a_push(fixture, &store, "main", failure)).await;
            let there = bookmark_at(&store.bookmarks().await, "main");
            let expected = match failure {
                Failure::NeverArrived => pushed_before.then_some(base),
                _ => Some(tip),
            };
            assert_eq!(there, expected, "{what}");

            let amended = fixture
                .write("main", Change::Rewrite(tip), &[("a", "three")])
                .await;
            let pushed = fixture.push(&store, "main").await;

            assert_eq!(pushed.expect(&what).commit, amended, "{what}");
            assert_eq!(
                bookmark_at(&store.bookmarks().await, "main"),
                Some(amended),
                "{what}"
            );
            assert_eq!(fixture.tracked("main").await, Some(amended), "{what}");
            assert_eq!(fixture.unmarked(amended), [], "{what}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ref_another_writer_moved_after_a_failed_push_is_still_ref_moved() {
    for failure in FAILURES {
        let store = FakeStore::start(MemoryStore::builder()).await;
        let fixture = Fixture::new(&store).await;
        let base = fixture.commit("main", None, &[("a", "one")]).await;
        fixture.push(&store, "main").await.unwrap();
        let theirs = fixture
            .commit("theirs", Some(base), &[("b", "theirs")])
            .await;
        fixture.push(&store, "theirs").await.unwrap();
        let tip = fixture.commit("main", Some(base), &[("a", "two")]).await;
        let fixture = Box::pin(fail_a_push(fixture, &store, "main", failure)).await;
        let there = bookmark_at(&store.bookmarks().await, "main");
        store
            .writer()
            .await
            .update_refs(&[update("main", there, Some(theirs))], "", "")
            .await
            .unwrap();
        fixture
            .write("main", Change::Rewrite(tip), &[("a", "three")])
            .await;

        for force in [false, true] {
            let target = StorePushTarget::Bookmark {
                name: "main".to_owned(),
                force,
            };
            let request = fixture.request(&store, target);
            let error = push(fixture.daemon.handle.state(), request)
                .await
                .unwrap_err();

            assert!(refused_as_moved(&error), "{failure:?} {force}: {error:?}");
            assert_eq!(
                bookmark_at(&store.bookmarks().await, "main"),
                Some(theirs),
                "{failure:?} {force}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_sent_commit_is_kept_until_one_is_recorded() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let mut tip = fixture.commit("main", None, &[("a", "one")]).await;
    // The store has the first, never the second, and then the third.
    let mut fixture = Box::pin(fail_a_push(fixture, &store, "main", Failure::Shutdown)).await;
    for (failure, text) in [(Failure::NeverArrived, "two"), (Failure::Shutdown, "three")] {
        tip = fixture
            .write("main", Change::Rewrite(tip), &[("a", text)])
            .await;
        fixture = Box::pin(fail_a_push(fixture, &store, "main", failure)).await;
    }
    assert_eq!(bookmark_at(&store.bookmarks().await, "main"), Some(tip));
    let last = fixture
        .write("main", Change::Rewrite(tip), &[("a", "four")])
        .await;

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(bookmark_at(&store.bookmarks().await, "main"), Some(last));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_ref_is_rewritten_after_a_failed_push() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let change = |commit| StorePushTarget::Change {
        commit,
        expected: None,
        force: false,
    };
    fixture.at(PushPoint::Answered, || true);
    push(
        fixture.daemon.handle.state(),
        fixture.request(&store, change(tip)),
    )
    .await
    .unwrap_err();
    let amended = fixture
        .write("main", Change::Rewrite(tip), &[("a", "two")])
        .await;

    push(
        fixture.daemon.handle.state(),
        fixture.request(&store, change(amended)),
    )
    .await
    .unwrap();

    let listed = store.writer().await.list_refs(&[], &[]).await.unwrap();
    assert_eq!(listed.refs.len(), 1, "{:?}", listed.refs);
    assert_eq!(listed.refs[0].commit, amended);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_and_a_reset_after_an_answer_leave_it_marking_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.commit("other", None, &[("b", "two")]).await;
    let held = hold_at_answered(&fixture, &store, "main").await;
    store.memory.simulate_rollback(&empty);
    let error = fixture.push(&store, "other").await.unwrap_err();
    assert_eq!(fixture.stopped(), Some(StoreStop::RolledBack), "{error:?}");
    // What `reset` leaves (PR 11) after a rollback: the same epoch and no stop.
    fixture.sql("UPDATE store_remotes SET stopped = NULL, seen_sequence = 0");

    held.release().await.unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_that_cannot_be_saved_still_lets_no_held_push_mark() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.commit("other", None, &[("b", "two")]).await;
    let held = hold_at_answered(&fixture, &store, "main").await;
    store.memory.simulate_restore(empty);
    fixture.sql(
        "CREATE TRIGGER full BEFORE UPDATE OF stopped ON store_remotes
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    );
    let error = fixture.push(&store, "other").await.unwrap_err();
    assert!(matches!(error, StorePushError::Db(_)), "{error:?}");

    held.release().await.unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_daemon_s_clear_leaves_a_held_push_marking_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let ours = Fixture::new(&store).await;
    let theirs = Fixture::sharing(&ours.root, &store).await;
    let empty = store.memory.snapshot();
    ours.commit("main", None, &[("a", "one")]).await;
    ours.commit("other", None, &[("b", "two")]).await;
    let held = hold_at_answered(&ours, &store, "main").await;
    store.memory.simulate_restore(empty);
    theirs.push(&store, "other").await.unwrap_err();
    assert_eq!(theirs.stopped(), Some(StoreStop::Restored));

    held.release().await.unwrap();

    assert_eq!(ours.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_without_the_repository_clears_the_marks_and_does_not_stop() {
    for restored in [false, true] {
        let store = FakeStore::start(MemoryStore::builder()).await;
        let fixture = Fixture::new(&store).await;
        fixture.commit("main", None, &[("a", "one")]).await;
        fixture.push(&store, "main").await.unwrap();
        assert!(fixture.marked() > 0);
        if restored {
            store.memory.simulate_restore(store.empty.clone());
        } else {
            store.memory.simulate_rollback(&store.empty);
        }

        let error = fixture.push(&store, "main").await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::NotFound, "{error:?}");
        assert_eq!(fixture.marked(), 0, "restored: {restored}");
        assert_eq!(fixture.stopped(), None);
        assert_eq!(fixture.tips(), []);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_answering_for_another_repository_clears_the_marks_and_stops() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // The store takes a name for a repository too, and answers with its id.
    fixture.sql("UPDATE store_remotes SET store_repository_id = 'sync'");
    assert_ne!(fixture.tips(), []);

    fixture.push(&store, "main").await.unwrap_err();

    assert_eq!(fixture.marked(), 0);
    assert_eq!(fixture.tips(), []);
    let calls = store.memory.calls().len();
    let refused = fixture.push(&store, "main").await.unwrap_err();
    assert!(
        matches!(refused, StorePushError::Stopped { .. }),
        "{refused:?}"
    );
    assert_eq!(store.memory.calls().len(), calls, "nothing was sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_remote_row_starts_with_no_marks() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let empty = store.memory.snapshot();
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    fixture
        .daemon
        .client
        .forget_repository(&fixture.repo.to_string())
        .await
        .unwrap();
    store.memory.simulate_restore(empty);
    let repo = register(&fixture.daemon, &fixture.root).await;
    let fixture = Fixture { repo, ..fixture };
    assert!(
        fixture.marked() > 0,
        "forgetting leaves the cache as it was"
    );
    fixture.sql(
        "CREATE TRIGGER full BEFORE INSERT ON store_remotes
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    );

    fixture.add_remote(&store, 0).unwrap_err();

    assert_eq!(fixture.marked(), 0, "cleared before the row");
    assert_eq!(
        fixture.db().store_remote(fixture.repo, "origin").unwrap(),
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staging_id_a_push_stages_under_starts_its_eight_days_again() {
    let store = FakeStore::start(
        MemoryStore::builder()
            .unreferenced_object_quota(30)
            .max_batch_entries(10),
    )
    .await;
    let fixture = Fixture::new(&store).await;
    let mut tip = None;
    for n in 0..20 {
        let text = n.to_string();
        tip = Some(fixture.commit("main", tip, &[("a", &text)]).await);
    }
    fixture.save_staging_id("main", 7, 7);
    let started = Timestamp::now().0;

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(
        fixture.staging_ids("main"),
        [PushId(7)],
        "its earlier create may still land"
    );
    assert!(fixture.made_at(7) >= started);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_without_a_readable_endpoint_is_its_own_error() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    let calls = store.memory.calls().len();
    for damage in [
        "UPDATE meta SET value = 'not json' WHERE key LIKE 'store_endpoint:%'",
        r#"UPDATE meta SET value = '{"url":"nowhere"}' WHERE key LIKE 'store_endpoint:%'"#,
        "DELETE FROM meta WHERE key LIKE 'store_endpoint:%'",
    ] {
        fixture.sql(damage);

        let error = fixture.push(&store, "main").await.unwrap_err();

        assert!(
            error.to_string().contains("missing or damaged"),
            "{damage}: {error}"
        );
        assert!(
            error.to_string().contains("no command repairs this yet"),
            "{damage}: {error}"
        );
        assert_eq!(error.kind(), ErrorKind::Internal);
    }
    assert_eq!(store.memory.calls().len(), calls, "nothing was sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_the_repository_lacks_is_not_found() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let target = StorePushTarget::Change {
        commit: ObjectId::of(b"no such commit"),
        expected: None,
        force: false,
    };

    let request = fixture.request(&store, target);
    let error = push(fixture.daemon.handle.state(), request)
        .await
        .unwrap_err();

    assert_eq!(error.kind(), ErrorKind::NotFound, "{error:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_the_store_disproves_clears_every_mark() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let base = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.evidence_for(base, 1).await;
    fixture.push(&store, "main").await.unwrap();
    let puts = calls_of(&store, "PutAttestations");
    let unrelated = fixture.commit("other", None, &[("b", "two")]).await;
    let tip = fixture.commit("main", Some(base), &[("a", "three")]).await;
    // Two wrong marks: the push asks about the first, and never reaches the second.
    let cache = ObjectCache::open(&fixture.reef_dir()).unwrap();
    for id in [tip, unrelated] {
        let conn = rusqlite::Connection::open(fixture.reef_dir().join("index.sqlite3")).unwrap();
        conn.execute(
            "UPDATE objects SET on_store = 1 WHERE id = ?1",
            [id.as_bytes().as_slice()],
        )
        .unwrap();
        assert!(cache.stat(&id).unwrap().unwrap().on_store);
    }

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations, SentAttestations::default());
    assert_eq!(calls_of(&store, "PutAttestations"), puts);
    assert!(!fixture.is_marked(unrelated));
    assert_eq!(
        fixture.unmarked(tip),
        [],
        "and the push marks after its own clear"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_pin_is_sent_nothing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    let calls = store.memory.calls().len();
    let mut request = fixture.request(&store, bookmark_target("main"));
    request.credential.remote.pin = Some(format!("sha256:{}", "0".repeat(64)));

    let error = push(fixture.daemon.handle.state(), request)
        .await
        .unwrap_err();

    assert!(
        matches!(error, StorePushError::OtherEndpoint(_)),
        "{error:?}"
    );
    assert_eq!(store.memory.calls().len(), calls);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_leaves_a_bookmark_that_moved_since_alone() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let base = fixture.commit("main", None, &[("a", "one")]).await;
    let tip = fixture.commit("main", Some(base), &[("a", "two")]).await;
    let root = fixture.root.clone();
    // Something newer is recorded between the answer and the record.
    fixture.at(PushPoint::Answered, move || {
        let root = root.clone();
        std::thread::spawn(move || see_on_origin(&root, "main", base))
            .join()
            .unwrap();
        false
    });

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.commit, tip);
    assert_eq!(pushed.recorded, None);
    assert_eq!(fixture.tracked("main").await, Some(base));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newest_sixteen_sent_commits_are_kept() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let ids: Vec<ObjectId> = (0..20_u8).map(|n| ObjectId::of(&[n])).collect();
    for &id in &ids {
        fixture.save_sent("main", id);
    }
    // Saved again, it is the newest and takes no second place.
    fixture.save_sent("main", ids[4]);
    let key = RefKey::Bookmark("main".to_owned());
    let sent = |from| {
        let db = fixture.db();
        db.sent_commits(fixture.repo, "origin", &key, from).unwrap()
    };

    let mut kept = ids[5..].to_vec();
    kept.push(ids[4]);
    assert_eq!(sent(None), kept);
    assert_eq!(sent(Some(ids[0])), [], "sent from elsewhere");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_clears_the_marks_of_the_repositories_it_leaves() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // A second repository with marks, a third whose cache will not open, and a git one.
    let daemon = &fixture.daemon;
    let mut others = Vec::new();
    for name in ["second", "broken"] {
        let root = init_repository(daemon, name, TestBackend::Reef).await;
        let repo = register(daemon, &root).await;
        others.push((root, repo));
    }
    let git = init_repository(daemon, "git", TestBackend::Git).await;
    let git = register(daemon, &git).await;
    let [second, broken] = others.try_into().ok().unwrap();
    let cache = ObjectCache::open(&second.0.join(".jj/repo/store/reef")).unwrap();
    let (id, encoding) = (ObjectId::of(b"\x01kept"), b"\x01kept".to_vec());
    cache.insert(&encoding, true).unwrap();
    cache.flush().unwrap();
    assert!(cache.stat(&id).unwrap().unwrap().on_store);
    drop(cache);
    let backup = fixture.daemon.tmp.path().join("backup");
    let mut stream = fixture.daemon.client.backup(&backup, "").await.unwrap();
    while stream.message().await.unwrap().is_some() {}
    let Fixture { daemon, repo, .. } = fixture;
    let stopped = daemon.stop_keeping().await;
    std::fs::write(broken.0.join(".jj/repo/store/reef/format"), "9\n").unwrap();
    let options = RestoreOptions {
        into: stopped.config.paths.state_dir.clone(),
        repo: Some(repo),
        root: None,
        force: true,
        lease: stopped.config.file.lease.clone(),
        settings: test_settings(),
    };

    let report = tokio::task::spawn_blocking(move || restore(&backup, &options))
        .await
        .unwrap()
        .unwrap();

    let cache = ObjectCache::open(&second.0.join(".jj/repo/store/reef")).unwrap();
    assert!(!cache.stat(&id).unwrap().unwrap().on_store);
    let warnings = report.warnings.join("\n");
    assert!(warnings.contains(&broken.1.to_string()), "{warnings}");
    assert!(!warnings.contains(&second.1.to_string()), "{warnings}");
    assert!(!warnings.contains(&git.to_string()), "{warnings}");
}

/// A passing claim about `tree`, signed by the key of `seed`: its envelope and that key.
fn signed_claim(tree: &str, seed: u8) -> (Vec<u8>, Vec<u8>) {
    let key = SigningKey::from_seed(&[seed; 32]).unwrap();
    claim_of(tree, &format!("unit-{seed}"), &key, serde_json::Map::new())
}

/// A passing claim about `tree`: its envelope, the same for the same arguments, and its key.
fn claim_of(
    tree: &str,
    target: &str,
    key: &SigningKey,
    annotations: serde_json::Map<String, serde_json::Value>,
) -> (Vec<u8>, Vec<u8>) {
    let at = std::time::UNIX_EPOCH + Duration::from_hours(498_298);
    let claim = Claim {
        kind: "test".to_owned(),
        result: Outcome::Pass,
        target: Some(target.to_owned()),
        started_on: at,
        finished_on: at,
        artifacts: Vec::new(),
        annotations,
    };
    let envelope = claim.sign(&TreeDigest::reef(tree).unwrap(), key).unwrap();
    (envelope.to_bytes(), key.public_key().spki().to_vec())
}

/// The change id and root tree of `commit`, as hex.
fn change_and_tree(root: &Path, commit: ObjectId) -> (String, String) {
    let repo = load(root);
    let id = CommitId::new(commit.as_bytes().to_vec());
    let commit = pollster::block_on(repo.store().get_commit_async(&id)).unwrap();
    (
        commit.change_id().hex(),
        commit.tree_ids().as_resolved().unwrap().hex(),
    )
}

impl Fixture {
    async fn change_and_tree(&self, commit: ObjectId) -> (String, String) {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || change_and_tree(&root, commit))
            .await
            .unwrap()
    }

    /// Adds evidence about `tree` through `AddEvidence`, linked to `revision` unless it is
    /// empty; the evidence's id.
    async fn add_evidence(&self, tree: &str, seed: u8, revision: &str) -> String {
        let (envelope, public_key) = signed_claim(tree, seed);
        let added = self
            .daemon
            .client
            .add_evidence(AddEvidenceRequest {
                repo: self.repo.as_hex(),
                envelope,
                public_key,
                revision: revision.to_owned(),
                ..AddEvidenceRequest::default()
            })
            .await
            .unwrap();
        added.evidence.unwrap().evidence_id
    }

    /// Evidence about `commit`'s tree, added for that revision.
    async fn evidence_for(&self, commit: ObjectId, seed: u8) -> String {
        let (_, tree) = self.change_and_tree(commit).await;
        self.add_evidence(&tree, seed, &commit.hex()).await
    }

    /// A commit the daemon records from a workspace, so that it has a provenance record.
    async fn recorded_commit(&self, path: &str) -> ObjectId {
        let client = &self.daemon.client;
        let workspace = client
            .create_workspace(CreateWorkspaceRequest {
                repo: self.repo.as_hex(),
                owner: "a-test".to_owned(),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        std::fs::write(Path::new(&workspace.path).join(path), "recorded").unwrap();
        client
            .snapshot_workspace("", &workspace.id, "")
            .await
            .unwrap();
        let change = client
            .get_change(GetChangeRequest {
                workspace: workspace.id.clone(),
                revision: "@".to_owned(),
                skip_snapshot: true,
                ..GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap();
        let id = CommitId::try_from_hex(&change.commit_id).unwrap();
        ObjectId::from_bytes(id.as_bytes()).unwrap()
    }

    /// The ids of the provenance records of `commit`.
    fn provenance_of(&self, commit: ObjectId) -> Vec<String> {
        self.db()
            .provenance_by_commit(self.repo, &commit.hex())
            .unwrap()
            .into_iter()
            .map(|stored| stored.row.id)
            .collect()
    }

    /// The key id of the daemon's current authority, which signs its witnesses.
    fn authority(&self) -> String {
        let authorities = self.db().authorities().unwrap();
        let current = authorities.iter().find(|row| row.retired_at.is_none());
        current.unwrap().id.clone()
    }
}

fn ids_of(attestations: &[StoredAttestation]) -> Vec<&str> {
    let mut ids: Vec<&str> = attestations.iter().map(|a| a.id.as_str()).collect();
    ids.sort_unstable();
    ids
}

fn sorted(mut ids: Vec<&str>) -> Vec<&str> {
    ids.sort_unstable();
    ids
}

/// The key ids a stored attestation's witnesses are signed by.
fn witnesses_of(stored: &StoredAttestation) -> Vec<String> {
    stored
        .attestation
        .witnesses
        .iter()
        .map(|witness| {
            let key = reef_evidence::PublicKey::from_spki(&witness.public_key).unwrap();
            key.id().to_string()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_sends_witnesses() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let recorded = fixture.recorded_commit("a").await;
    let tip = fixture
        .commit("main", Some(recorded), &[("b", "two")])
        .await;
    let evidence = fixture.evidence_for(tip, 1).await;
    let provenance = fixture.provenance_of(recorded);
    assert_eq!(provenance.len(), 1);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(
        pushed.attestations,
        SentAttestations {
            sent: 2,
            ..SentAttestations::default()
        }
    );
    // After the ref, and one call for both changes' rows.
    let calls = store.memory.calls();
    let moved = calls.iter().rposition(|call| call == "UpdateRefs").unwrap();
    let put = calls
        .iter()
        .position(|call| call == "PutAttestations")
        .unwrap();
    assert!(moved < put, "{calls:?}");
    assert_eq!(calls_of(&store, "PutAttestations"), 1);
    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), sorted(vec![&evidence, &provenance[0]]));
    let (change, _) = fixture.change_and_tree(tip).await;
    let (first, _) = fixture.change_and_tree(recorded).await;
    for attestation in &stored {
        assert_eq!(witnesses_of(attestation), [fixture.authority()]);
        let linked = if attestation.id == evidence {
            &change
        } else {
            &first
        };
        assert_eq!(&attestation.change_ids, std::slice::from_ref(linked));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_refused_attestation_does_not_block_the_rest() {
    // The daemon trusts the fake's Sigstore root and the store does not, so it refuses the
    // certificate of a keyless key.
    let sigstore = fake_sigstore();
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::with_sigstore(&store, &sigstore).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (change, tree) = fixture.change_and_tree(tip).await;
    let refused = fixture.keyless_evidence(&sigstore, &tree, tip).await;
    let kept = fixture.evidence_for(tip, 2).await;

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.commit, tip);
    let sent = pushed.attestations;
    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(sent.refused.len(), 1);
    assert_eq!(sent.refused[0].id, refused.id);
    assert!(sent.refused[0].why.starts_with("certificate: "), "{sent:?}");
    assert_eq!(sent.problem, None);
    assert_eq!(fixture.owed(), 0);
    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), [kept.as_str()]);
    assert_eq!(stored[0].change_ids, [change]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_cut_before_its_attestations_sends_them_later() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let first = fixture.commit("main", None, &[("a", "one")]).await;
    let sent = fixture.evidence_for(first, 1).await;
    fixture.push(&store, "main").await.unwrap();
    // Tested an hour before its push, so the read of new rows does not find it.
    let tip = fixture.commit("main", Some(first), &[("b", "two")]).await;
    let old = fixture.evidence_for(tip, 2).await;
    fixture.set_added_at(&old, fixture.seen().since - DAY_MILLIS / 24);
    // The marks are written, so no later walk finds the commit either: only the owed list does.
    fixture.at(PushPoint::Marked, || true);
    fixture.push(&store, "main").await.unwrap_err();
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
    assert_eq!(ids_of(&store.attestations().await), [sent.as_str()]);
    assert_eq!(fixture.unmarked(tip), []);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.sent, 1, "{:?}", pushed.attestations);
    assert_eq!(
        ids_of(&store.attestations().await),
        sorted(vec![&sent, &old])
    );
}

fn signing_key() -> SigningKey {
    let (pem, _) = SigningKey::generate().unwrap();
    SigningKey::from_pkcs8_pem(&pem).unwrap()
}

/// A witness of the attestation `id` under `key`, claiming `millis`.
fn witness(id: &str, key: &SigningKey, millis: i64) -> store_v1::Witness {
    let statement = WitnessStatement {
        attestation: id.to_owned(),
        witnessed_on: reef_evidence::witness::Timestamp::from_millis(millis),
        kind: WitnessKind::ReefDaemon,
    };
    store_v1::Witness {
        envelope: sign_witness(&statement, key).unwrap().to_bytes(),
        public_key: key.public_key().spki().to_vec(),
    }
}

/// Evidence signed by a key the daemon certified.
struct Certified {
    id: String,
    key_id: String,
    envelope: Vec<u8>,
    public_key: Vec<u8>,
}

impl Certified {
    /// A passing claim about `tree` signed by `key`, not yet added: no id.
    fn claim(tree: &str, target: &str, key: &SigningKey) -> Certified {
        let (envelope, public_key) = claim_of(tree, target, key, serde_json::Map::new());
        Certified {
            id: String::new(),
            key_id: key.public_key().id().to_string(),
            envelope,
            public_key,
        }
    }
}

/// `signed_claim` with about `padding` more bytes.
fn padded_claim(tree: &str, seed: u8, padding: usize) -> (Vec<u8>, Vec<u8>) {
    let key = SigningKey::from_seed(&[seed; 32]).unwrap();
    let mut annotations = serde_json::Map::new();
    annotations.insert("note".to_owned(), "x".repeat(padding).into());
    claim_of(tree, &format!("unit-{seed}"), &key, annotations)
}

impl Fixture {
    /// Evidence that passes about `tree`, added for `commit`, signed by a session key the
    /// daemon certified for an `actor`.
    async fn certified_evidence(
        &self,
        tree: &str,
        commit: ObjectId,
        target: &str,
        actor: Actor,
    ) -> Certified {
        let key = self
            .daemon
            .client
            .issue_session_key("", actor, None, "")
            .await
            .unwrap();
        let added = Certified::claim(tree, target, &key.signing_key);
        let id = self.add_again(&added, commit).await;
        Certified { id, ..added }
    }

    /// Adds `added`'s envelope for `commit`: the first time stores it, and a later one links
    /// it to that commit's change.
    async fn add_again(&self, added: &Certified, commit: ObjectId) -> String {
        let response = self
            .daemon
            .client
            .add_evidence(AddEvidenceRequest {
                repo: self.repo.as_hex(),
                envelope: added.envelope.clone(),
                public_key: added.public_key.clone(),
                revision: commit.hex(),
                ..AddEvidenceRequest::default()
            })
            .await
            .unwrap();
        response.evidence.unwrap().evidence_id
    }

    /// Waits until no task sends what `origin` is owed.
    async fn idle(&self) {
        let pushes = &self.daemon.handle.state().store_pushes;
        tokio::time::timeout(Duration::from_secs(60), async {
            while pushes.sending(self.repo, "origin") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the sender ends");
    }

    /// Holds the first call the sender of the next push makes. The first receiver gives the
    /// one that says the call got there.
    fn hold_sender(
        &self,
        store: &FakeStore,
    ) -> (
        oneshot::Receiver<oneshot::Receiver<()>>,
        oneshot::Sender<()>,
    ) {
        let (armed, reached) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let armed = Mutex::new(Some((armed, released)));
        let memory = Arc::clone(&store.memory);
        self.at(PushPoint::Marked, move || {
            if let Some((armed, released)) = armed.lock().unwrap().take() {
                let (held, go) = memory.hold_call(1);
                let _ = armed.send(held);
                std::thread::spawn(move || {
                    if released.blocking_recv().is_ok() {
                        let _ = go.send(());
                    } else {
                        // Never released: the call stays held.
                        std::mem::forget(go);
                    }
                });
            }
            false
        });
        (reached, release)
    }

    /// `count` commits on `parent`, each adding a file, written in one transaction, with
    /// `name` at the last.
    async fn chain(&self, name: &str, parent: Option<ObjectId>, count: usize) -> Vec<ObjectId> {
        let (root, name) = (self.root.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || write_chain(&root, &name, parent, count))
            .await
            .unwrap()
    }

    /// Records a second store remote, `other`.
    fn add_other_remote(&self, store: &FakeStore) {
        let cache = ObjectCache::open(&self.reef_dir()).unwrap();
        let position = Position {
            epoch: 1,
            sequence: 0,
        };
        self.db()
            .insert_store_remote(
                &cache,
                self.repo,
                "other",
                &store.remote(),
                &store.id,
                position,
            )
            .unwrap();
    }

    fn set_push_wait(&self, wait: Duration) {
        self.daemon.handle.state().store_pushes.set_push_wait(wait);
    }

    fn set_call_budget(&self, budget: Duration) {
        self.daemon
            .handle
            .state()
            .store_pushes
            .set_call_budget(budget);
    }

    /// A new row for `origin`, at `store`: it starts with no tips.
    fn replace_origin(&self, store: &FakeStore) {
        self.sql("DELETE FROM store_remotes WHERE name = 'origin'");
        self.add_remote(store, 0).unwrap();
    }

    async fn push_other(&self, store: &FakeStore, name: &str) -> SentAttestations {
        let mut request = self.request(store, bookmark_target(name));
        "other".clone_into(&mut request.remote);
        push(self.daemon.handle.state(), request)
            .await
            .unwrap()
            .attestations
    }

    /// Adds `count` pieces of evidence about `commit`'s tree, each added for it.
    async fn add_many(&self, commit: ObjectId, count: u8) {
        let (_, tree) = self.change_and_tree(commit).await;
        for seed in 1..=count {
            self.add_evidence(&tree, seed, &commit.hex()).await;
        }
    }

    /// The commits `origin`'s store is known to have been given, as tips.
    fn tips(&self) -> Vec<ObjectId> {
        let tips = self.db().attestation_tips(self.repo, "origin").unwrap();
        let mut tips: Vec<ObjectId> = tips.into_iter().map(|tip| tip.commit).collect();
        tips.sort_unstable();
        tips
    }

    fn row(&self) -> StoreRemoteRow {
        let row = self.db().store_remote(self.repo, "origin").unwrap();
        row.unwrap()
    }

    async fn push_change(
        &self,
        store: &FakeStore,
        commit: ObjectId,
        expected: Option<ObjectId>,
    ) -> SentAttestations {
        let target = StorePushTarget::Change {
            commit,
            expected,
            force: false,
        };
        push(self.daemon.handle.state(), self.request(store, target))
            .await
            .unwrap()
            .attestations
    }

    /// `added`'s certificate as `authority` would issue it, for another agent, and the
    /// authority's public key.
    fn reissued(&self, added: &Certified, authority: &SigningKey) -> (Vec<u8>, Vec<u8>) {
        let row = self.db().session_keys_by_id(&[&added.key_id]).unwrap();
        let current = self.authority();
        let authorities = self.db().authorities().unwrap();
        let ours = authorities.iter().find(|row| row.id == current).unwrap();
        let ours = Authority {
            key: reef_evidence::PublicKey::from_spki(&ours.public_key).unwrap(),
            kind: IssuerKind::ReefDaemon,
            revocation: None,
        };
        let lookup = |id: &KeyId| (id == ours.key.id()).then(|| ours.clone());
        let mut binding = check_certificate(&row[0].certificate, &lookup)
            .unwrap()
            .binding;
        binding.issuer.key_id = authority.public_key().id().clone();
        binding.agent = Some("another".to_owned());
        (
            certify(authority, &binding).unwrap().to_bytes(),
            authority.public_key().spki().to_vec(),
        )
    }

    /// Evidence about `tree` whose envelope is a little over `padding` bytes.
    async fn add_padded_evidence(&self, tree: &str, seed: u8, padding: usize) -> String {
        let (envelope, public_key) = padded_claim(tree, seed, padding);
        let added = self
            .daemon
            .client
            .add_evidence(AddEvidenceRequest {
                repo: self.repo.as_hex(),
                envelope,
                public_key,
                ..AddEvidenceRequest::default()
            })
            .await
            .unwrap();
        added.evidence.unwrap().evidence_id
    }

    /// Stores a witness of `id` as an import would; its key's id.
    fn add_witness(&self, id: &str, key: &SigningKey, millis: i64) -> String {
        let witness = witness(id, key, millis);
        let key_id = key.public_key().id().to_string();
        let conn = rusqlite::Connection::open(self.database()).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        conn.execute(
            "INSERT INTO attestation_witnesses(repo_id, attestation_id, key_id, witnessed_on,
                                               envelope, public_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                self.repo.as_hex(),
                id,
                key_id,
                millis,
                witness.envelope,
                witness.public_key
            ],
        )
        .unwrap();
        key_id
    }

    fn owed(&self) -> usize {
        let db = self.db();
        db.count_owed_attestations(self.repo, "origin").unwrap()
    }

    /// Saves an owed row, a tip and a saved time, as a push would.
    fn owe_one(&self) {
        let update = TipsUpdate {
            add: vec![Tip {
                commit: ObjectId::of(b"a tip"),
                parents: Vec::new(),
            }],
            ..TipsUpdate::default()
        };
        let row = Owing {
            kind: AttestationKind::Evidence,
            id: "a".repeat(64),
            links: BTreeMap::new(),
        };
        let seen = SeenRows::default();
        self.db()
            .owe_attestations(
                self.repo,
                "origin",
                &self.row(),
                &[row],
                Some(&update),
                Some(&seen),
            )
            .unwrap();
    }

    fn seen(&self) -> SeenRows {
        self.db().attestations_seen(self.repo, "origin").unwrap()
    }

    /// How many `meta` rows are about attestations.
    fn attestation_meta(&self) -> i64 {
        let conn = rusqlite::Connection::open(self.database()).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        conn.query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'attest\\_%' ESCAPE '\\'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn set_added_at(&self, evidence: &str, millis: i64) {
        self.sql(&format!(
            "UPDATE evidence SET added_at = {millis} WHERE id = '{evidence}';
             UPDATE evidence_links SET linked_at = {millis} WHERE evidence_id = '{evidence}';"
        ));
    }
}

/// How many calls of `method` the store has seen.
fn calls_of(store: &FakeStore, method: &str) -> usize {
    let calls = store.memory.calls();
    calls.iter().filter(|call| *call == method).count()
}

/// What a test sets to change how the store answers `PutAttestations`.
#[derive(Default)]
struct Switches {
    /// Refuse it, with an answer no client retries.
    closed: AtomicBool,
    /// How long the store takes over each call, in milliseconds.
    delay: AtomicU64,
    /// How many of the next calls take six seconds, whatever `delay` says.
    slow_calls: AtomicU64,
    /// Refuse the token of the next call, then and from then on.
    deny_next_token: AtomicBool,
    denied: Mutex<Option<String>>,
}

struct Gate(Arc<Switches>);

impl Authorizer for Gate {
    fn allow(
        &self,
        caller: &Caller,
        resource: Resource<'_>,
        access: Access,
        method: &str,
    ) -> Result<(), AuthError> {
        if method.ends_with("/PutAttestations") {
            // Asked twice a call: the first, before the request is read.
            if matches!(resource, Resource::Unread) {
                let slow = self
                    .0
                    .slow_calls
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                let millis = match slow {
                    Ok(_) => 6_000,
                    Err(_) => self.0.delay.load(Ordering::SeqCst),
                };
                let delay = Duration::from_millis(millis);
                // Out of the way of the server's other tasks, which a sleeping worker stalls.
                tokio::task::block_in_place(|| std::thread::sleep(delay));
            }
            if self.0.deny_next_token.swap(false, Ordering::SeqCst) {
                *self.0.denied.lock().unwrap() = Some(caller.token_id.clone());
            }
            let denied = self.0.denied.lock().unwrap().as_ref() == Some(&caller.token_id);
            if denied || self.0.closed.load(Ordering::SeqCst) {
                return Err(AuthError::Denied {
                    method: method.to_owned(),
                    access,
                    scope: Scope::Read,
                });
            }
        }
        ScopeAuthorizer.allow(caller, resource, access, method)
    }
}

/// A store and the switches of its `PutAttestations`.
async fn switched_store() -> (FakeStore, Arc<Switches>) {
    let switches = Arc::<Switches>::default();
    let gate = Gate(Arc::clone(&switches));
    let store = FakeStore::start(MemoryStore::builder().authorizer(Arc::new(gate))).await;
    (store, switches)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_to_send_leaves_the_push_successful() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    switches.closed.store(true, Ordering::SeqCst);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.commit, tip);
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
    assert_eq!(fixture.tracked("main").await, Some(tip));
    assert_eq!(fixture.unmarked(tip), []);
    assert_eq!(pushed.attestations.sent, 0);
    assert_eq!(pushed.attestations.owed, 1);
    let problem = pushed.attestations.problem.expect("why it stopped");
    assert!(!problem.contains(TOKEN), "{problem}");

    switches.closed.store(false, Ordering::SeqCst);
    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.sent, 1);
    assert_eq!(pushed.attestations.owed, 0);
    assert_eq!(pushed.attestations.problem, None);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_cut_before_the_owed_list_is_saved_sends_them_later() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    fixture.at(PushPoint::Answered, || true);
    fixture.push(&store, "main").await.unwrap_err();
    // No tip is saved and the view records nothing: the next push finds the same commits.
    assert_eq!(fixture.tips(), []);
    assert_eq!(fixture.owed(), 0);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.sent, 1);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_added_after_a_push_goes_with_the_next_and_then_nothing_is_sent() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let recorded = fixture.recorded_commit("a").await;
    let tip = fixture
        .commit("main", Some(recorded), &[("b", "two")])
        .await;
    let first = fixture.push(&store, "main").await.unwrap();
    assert_eq!(first.attestations.sent, 1, "{:?}", first.attestations);

    // Evidence for an old commit, and evidence that names only a tree.
    let linked = fixture.evidence_for(recorded, 1).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let tree_only = fixture.add_evidence(&tree, 2, "").await;
    let second = fixture.push(&store, "main").await.unwrap();

    assert_eq!(second.attestations.sent, 1, "{:?}", second.attestations);
    let stored = store.attestations().await;
    let of = |id: &str| stored.iter().find(|a| a.id == id).unwrap();
    let (change, _) = fixture.change_and_tree(recorded).await;
    assert_eq!(of(&linked).change_ids, [change]);

    let before = calls_of(&store, "PutAttestations");
    let third = fixture.push(&store, "main").await.unwrap();
    assert_eq!(third.attestations, SentAttestations::default());
    assert_eq!(calls_of(&store, "PutAttestations"), before);

    // A row that names only a tree goes with a commit that has the tree.
    fixture.write("main", Change::Rewrite(tip), &[]).await;
    let fourth = fixture.push(&store, "main").await.unwrap();
    assert_eq!(fourth.attestations.sent, 1, "{:?}", fourth.attestations);
    let stored = store.attestations().await;
    assert!(stored.iter().any(|a| a.id == tree_only));
}

#[tokio::test(flavor = "multi_thread")]
async fn evidence_takes_no_change_id_from_having_the_same_tree() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    // An empty change on top has the same tree; the evidence is added for it alone.
    let unpushed = fixture.commit("wip", Some(tip), &[]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let before = fixture.add_evidence(&tree, 1, &unpushed.hex()).await;

    fixture.push(&store, "main").await.unwrap();
    let after = fixture.add_evidence(&tree, 2, &unpushed.hex()).await;
    fixture.push(&store, "main").await.unwrap();

    // The first goes by its tree, linked to nothing. The second is about a commit the
    // remote was not given, and waits for it.
    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), [before.as_str()]);
    assert_eq!(stored[0].change_ids, Vec::<String>::new());
    fixture.push(&store, "wip").await.unwrap();
    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), sorted(vec![&before, &after]));
    let (change, _) = fixture.change_and_tree(unpushed).await;
    for attestation in &stored {
        assert_eq!(attestation.change_ids, std::slice::from_ref(&change));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_off_is_not_relabelled_onto_the_same_tree_on_another_base() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let base = fixture.commit("base", None, &[("fix", "old")]).await;
    let reviewed = fixture.commit("reviewed", Some(base), &[("f", "a")]).await;
    // The same tree on a newer base: its own diff takes the fix back, and nobody read it.
    let newer = fixture.commit("base", Some(base), &[("fix", "new")]).await;
    let reverting = fixture
        .commit("main", Some(newer), &[("fix", "old"), ("f", "a")])
        .await;
    let (_, tree) = fixture.change_and_tree(reviewed).await;
    assert_eq!(fixture.change_and_tree(reverting).await.1, tree);
    let sign_off = fixture
        .certified_evidence(&tree, reviewed, "review", Actor::Human)
        .await;

    fixture.push(&store, "main").await.unwrap();

    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), [sign_off.id.as_str()]);
    assert_eq!(stored[0].change_ids, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_of_a_key_not_known_here_takes_its_first_add_s_change_alone() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let reviewed = fixture.commit("main", None, &[("a", "one")]).await;
    // An empty change on top of the reviewed one.
    let empty = fixture.commit("main", Some(reviewed), &[]).await;
    let (first, tree) = fixture.change_and_tree(reviewed).await;
    // No session here made the key, so it may be a person's.
    fixture.add_evidence(&tree, 1, &reviewed.hex()).await;
    fixture.add_evidence(&tree, 1, &empty.hex()).await;

    fixture.push(&store, "main").await.unwrap();

    let stored = store.attestations().await;
    assert_eq!(stored[0].change_ids, [first]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_id_decided_when_a_row_is_owed_survives_an_amend() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (change, _) = fixture.change_and_tree(tip).await;
    fixture.evidence_for(tip, 1).await;
    store.memory.reject_call("PutAttestations", 1);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (0, 1), "{sent:?}");
    // The commit the evidence was added for is no longer under the bookmark.
    fixture
        .write("main", Change::Rewrite(tip), &[("b", "two")])
        .await;

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(store.attestations().await[0].change_ids, [change]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persons_pass_keeps_to_the_change_its_first_add_named() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let reviewed = fixture.commit("main", None, &[("a", "one")]).await;
    // An empty change on top of the reviewed one.
    let empty = fixture.commit("main", Some(reviewed), &[]).await;
    let (first, tree) = fixture.change_and_tree(reviewed).await;
    let (second, _) = fixture.change_and_tree(empty).await;
    let persons = fixture
        .certified_evidence(&tree, reviewed, "review", Actor::Human)
        .await;
    let agents = fixture
        .certified_evidence(&tree, reviewed, "checks", Actor::Agent)
        .await;
    // Each is then added for the empty change too.
    fixture.add_again(&persons, empty).await;
    fixture.add_again(&agents, empty).await;

    fixture.push(&store, "main").await.unwrap();

    let stored = store.attestations().await;
    let of = |added: &Certified| stored.iter().find(|a| a.id == added.id).unwrap();
    assert_eq!(of(&persons).change_ids, std::slice::from_ref(&first));
    let mut both = vec![first, second];
    both.sort_unstable();
    let mut linked = of(&agents).change_ids.clone();
    linked.sort_unstable();
    assert_eq!(linked, both);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_remote_is_sent_nothing_about_what_it_does_not_hold() {
    let first = FakeStore::start(MemoryStore::builder()).await;
    let second = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&first).await;
    fixture.add_other_remote(&second);
    let private = fixture.commit("main", None, &[("a", "one")]).await;
    let public = fixture.commit("public", None, &[("b", "two")]).await;
    let secret = fixture.evidence_for(private, 1).await;
    let shared = fixture.evidence_for(public, 2).await;
    fixture.push(&first, "main").await.unwrap();

    fixture.push_other(&second, "public").await;

    assert_eq!(ids_of(&first.attestations().await), [secret.as_str()]);
    assert_eq!(ids_of(&second.attestations().await), [shared.as_str()]);

    // Given the commit the first already had marked, it gets all that goes with it.
    fixture.push_other(&second, "main").await;
    assert_eq!(
        ids_of(&second.attestations().await),
        sorted(vec![&secret, &shared])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_certificate_is_kept_and_ours_left_off() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    // Two rows of one change, each signed by a key this daemon certified.
    let foreign = fixture
        .certified_evidence(&tree, tip, "foreign", Actor::Agent)
        .await;
    let trusted = fixture
        .certified_evidence(&tree, tip, "trusted", Actor::Agent)
        .await;
    // Another writer sent each first, with another certificate for the same key.
    let stranger = signing_key();
    let ours = std::fs::read_to_string(
        fixture
            .daemon
            .config
            .paths
            .state_dir
            .join("identity/authority.pem"),
    )
    .unwrap();
    let ours = SigningKey::from_pkcs8_pem(&ours).unwrap();
    let mut held = Vec::new();
    for (added, authority) in [(&foreign, &stranger), (&trusted, &ours)] {
        let (certificate, issuer_public_key) = fixture.reissued(added, authority);
        held.push((added.id.clone(), certificate.clone()));
        let attestation = store_v1::Attestation {
            envelope: added.envelope.clone(),
            public_key: added.public_key.clone(),
            certificate,
            issuer_public_key,
            witnesses: Vec::new(),
        };
        store.took(attestation, Vec::new()).await;
    }
    let before = store.memory.calls().len();

    let pushed = fixture.push(&store, "main").await.unwrap();

    let sent = pushed.attestations;
    assert_eq!((sent.sent, sent.owed), (2, 0), "{sent:?}");
    assert_eq!(sent.refused, []);
    assert_eq!(sent.problem, None);
    let mut omitted = sent.omitted;
    omitted.sort_by_key(|left| left.id != foreign.id);
    assert_eq!(
        omitted,
        [
            OmittedPart {
                id: foreign.id.clone(),
                part: Part::HeldCertificate { trusted: false }
            },
            OmittedPart {
                id: trusted.id.clone(),
                part: Part::HeldCertificate { trusted: true }
            },
        ]
    );
    // Three calls for the batch, not one for each row.
    let calls: Vec<String> = store.memory.calls().split_off(before);
    let calls: Vec<&str> = calls
        .iter()
        .map(String::as_str)
        .filter(|call| call.ends_with("Attestations"))
        .collect();
    assert_eq!(
        calls,
        ["PutAttestations", "ListAttestations", "PutAttestations"]
    );
    let (change, _) = fixture.change_and_tree(tip).await;
    for (id, certificate) in held {
        let stored = store.attestations().await;
        let stored = stored.iter().find(|a| a.id == id).unwrap();
        assert_eq!(stored.attestation.certificate, certificate);
        assert_eq!(stored.change_ids, std::slice::from_ref(&change));
        assert_eq!(witnesses_of(stored), [fixture.authority()]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_go_in_calls_by_change_and_within_the_stores_limits() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 51).await;

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.sent, 51);
    assert_eq!(calls_of(&store, "PutAttestations"), 2, "50 rows a call");
    assert_eq!(store.attestations().await.len(), 51);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_over_the_stores_bytes_a_call_is_left_out_and_reported() {
    let store = FakeStore::start(MemoryStore::builder().max_batch_bytes(4096)).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let large = fixture.add_padded_evidence(&tree, 1, 4000).await;
    // Two that each fit a call and do not fit one together.
    let first = fixture.add_padded_evidence(&tree, 2, 1500).await;
    let second = fixture.add_padded_evidence(&tree, 3, 1500).await;

    let pushed = fixture.push(&store, "main").await.unwrap();

    let sent = pushed.attestations;
    assert_eq!((sent.sent, sent.owed), (2, 0), "{sent:?}");
    assert_eq!(sent.refused.len(), 1);
    assert_eq!(sent.refused[0].id, large);
    assert!(sent.refused[0].why.contains("4096"), "{sent:?}");
    assert_eq!(calls_of(&store, "PutAttestations"), 2);
    assert_eq!(
        ids_of(&store.attestations().await),
        sorted(vec![&first, &second])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sixteen_witnesses_go_this_daemons_own_among_them() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let id = fixture.evidence_for(tip, 1).await;
    // 17 others, each older than this daemon's own.
    let others: Vec<String> = (0..17)
        .map(|n| fixture.add_witness(&id, &signing_key(), 1_000 + n))
        .collect();

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.sent, 1);
    assert_eq!(
        pushed.attestations.omitted,
        [OmittedPart {
            id: id.clone(),
            part: Part::Witnesses { count: 2 }
        }]
    );
    // A listing answers at most 4 witnesses, the ones asked for first.
    let held = async |keys: Vec<String>| {
        let query = AttestationQuery {
            witness_key_ids: keys.clone(),
            ..AttestationQuery::default()
        };
        let stored = store.writer().await.list_attestations(query).await.unwrap();
        let answered = witnesses_of(&stored[0]);
        keys.iter().filter(|key| answered.contains(key)).count()
    };
    assert_eq!(held(vec![fixture.authority()]).await, 1);
    assert_eq!(held(others[11..15].to_vec()).await, 4);
    assert_eq!(held(others[15..].to_vec()).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_witness_list_takes_the_rest_of_the_row() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (change, tree) = fixture.change_and_tree(tip).await;
    let id = fixture.evidence_for(tip, 1).await;
    let (envelope, public_key) = signed_claim(&tree, 1);
    let witnesses = (0..16)
        .map(|n| witness(&id, &signing_key(), 1_000 + n))
        .collect();
    let attestation = store_v1::Attestation {
        envelope,
        public_key,
        witnesses,
        ..store_v1::Attestation::default()
    };
    store.took(attestation, Vec::new()).await;

    let pushed = fixture.push(&store, "main").await.unwrap();

    let sent = pushed.attestations;
    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(sent.refused, []);
    assert_eq!(
        sent.omitted,
        [OmittedPart {
            id,
            part: Part::Witnesses { count: 1 }
        }]
    );
    assert_eq!(store.attestations().await[0].change_ids, [change]);
}

#[tokio::test(flavor = "multi_thread")]
async fn evidence_for_a_commit_whose_files_are_not_here_is_sent() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // The same tree under a new commit: the walk stops at the marked tree, and the evidence is
    // found by the tree's id.
    let amended = fixture.write("main", Change::Rewrite(tip), &[]).await;
    let (_, tree) = fixture.change_and_tree(amended).await;
    let evidence = fixture.add_evidence(&tree, 1, &amended.hex()).await;
    let conn = rusqlite::Connection::open(fixture.reef_dir().join("index.sqlite3")).unwrap();
    let removed = conn
        .execute("DELETE FROM objects WHERE kind = 1", [])
        .unwrap();
    assert!(removed > 0);
    drop(conn);

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert_eq!(pushed.attestations.problem, None);
    assert_eq!(pushed.attestations.sent, 1);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_during_the_attestations_leaves_the_push_successful() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    let (reached, _release) = fixture.hold_sender(&store);
    let push = fixture.start_push(&store, "main");
    reached.await.unwrap().await.unwrap();

    let state = Arc::clone(fixture.daemon.handle.state());
    let cancelled = Instant::now();
    state.shutdown.cancel();
    let pushed = tokio::time::timeout(Duration::from_secs(5), push)
        .await
        .expect("shutdown does not wait for the call")
        .unwrap()
        .unwrap();
    // Well inside the two seconds a push waits for its sender.
    assert!(cancelled.elapsed() < Duration::from_millis(1_500));

    assert_eq!(pushed.commit, tip);
    let sent = pushed.attestations;
    assert_eq!(
        (sent.sent, sent.owed, sent.sending),
        (0, 1, false),
        "{sent:?}"
    );
    assert_eq!(sent.problem.as_deref(), Some("the daemon is shutting down"));
    drop(state);
    let fixture = fixture.restart().await;
    let pushed = fixture.push(&store, "main").await.unwrap();
    assert_eq!(pushed.attestations.sent, 1);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_does_not_wait_for_a_call_that_hangs_and_holds_no_lock() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    let (reached, release) = fixture.hold_sender(&store);
    let push = fixture.start_push(&store, "main");
    reached.await.unwrap().await.unwrap();

    let sent = push.await.unwrap().unwrap().attestations;
    assert_eq!(
        (sent.sent, sent.owed, sent.sending),
        (0, 1, true),
        "{sent:?}"
    );
    assert_eq!(sent.problem, None);
    // No lock of the repository or the database is held across the call: a collection takes
    // the repository's lock alone, and writes to the database.
    let id = fixture.repo.to_string();
    let collect = fixture.daemon.client.collect_garbage(&id, false);
    tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .expect("a collection beside a held call")
        .unwrap();
    fixture.db().set_meta("a-test", "written").unwrap();

    release.send(()).unwrap();
    fixture.idle().await;
    assert_eq!(fixture.owed(), 0);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cleared_marks_and_a_removed_repository_drop_what_was_owed() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.evidence_for(tip, 1).await;
    switches.closed.store(true, Ordering::SeqCst);
    fixture.push(&store, "main").await.unwrap();
    assert_eq!(fixture.owed(), 1);
    assert_ne!(fixture.attestation_meta(), 0);

    // The store loses the repository: the marks are cleared, and with them what was owed.
    let with_repository = store.memory.snapshot();
    store.memory.simulate_restore(store.empty.clone());
    fixture.push(&store, "main").await.unwrap_err();
    assert_eq!(fixture.marked(), 0);
    assert_eq!(fixture.attestation_meta(), 0);

    // A new remote row of one name starts with nothing owed and no tip, and a removed
    // repository takes them with it.
    store.memory.simulate_restore(with_repository);
    fixture.owe_one();
    assert_eq!(fixture.attestation_meta(), 3);
    fixture.sql("DELETE FROM store_remotes; DELETE FROM meta WHERE key LIKE 'store_endpoint:%'");
    fixture.add_remote(&store, 0).unwrap();
    assert_eq!(fixture.attestation_meta(), 0);
    fixture.owe_one();
    fixture
        .daemon
        .client
        .forget_repository(&fixture.repo.to_string())
        .await
        .unwrap();
    assert_eq!(fixture.attestation_meta(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_committed_late_or_under_a_clock_set_back_is_still_sent() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let sent = async || {
        let pushed = fixture.push(&store, "main").await.unwrap();
        pushed.attestations.sent
    };
    fixture.evidence_for(tip, 1).await;
    assert_eq!(sent().await, 1);
    fixture.evidence_for(tip, 2).await;
    assert_eq!(sent().await, 1);
    let since = fixture.seen().since;

    // Stamped a minute before the newest row read, and committed after that read.
    let late = fixture.evidence_for(tip, 3).await;
    fixture.set_added_at(&late, since - 60_000);
    assert_eq!(sent().await, 1);

    // The clock was a day ahead at the last push, and has since been set right: rows
    // stamped now bear times long before the saved one.
    let day_ahead = |saved_time_too: bool| {
        let mut seen = fixture.seen();
        seen.clock += DAY_MILLIS;
        seen.since += if saved_time_too { DAY_MILLIS } else { 0 };
        fixture
            .db()
            .owe_attestations(
                fixture.repo,
                "origin",
                &fixture.row(),
                &[],
                None,
                Some(&seen),
            )
            .unwrap();
    };
    day_ahead(true);
    fixture.evidence_for(tip, 4).await;
    assert_eq!(sent().await, 1);
    assert!(fixture.seen().since <= Timestamp::now().0);

    // Only the clock at the last push was ahead: the saved time is not.
    day_ahead(false);
    let older = fixture.evidence_for(tip, 5).await;
    fixture.set_added_at(&older, fixture.seen().since - 30 * 60 * 1000);
    assert_eq!(sent().await, 1);

    // A step of a moment is within the window: nothing is read again.
    let mut seen = fixture.seen();
    seen.clock += 2_000;
    seen.since += 2_000;
    fixture
        .db()
        .owe_attestations(
            fixture.repo,
            "origin",
            &fixture.row(),
            &[],
            None,
            Some(&seen),
        )
        .unwrap();
    let before = calls_of(&store, "PutAttestations");
    assert_eq!(sent().await, 0);
    assert_eq!(calls_of(&store, "PutAttestations"), before);

    // A row ahead of the clock makes one full read, and is sent once. That read finds the old
    // row again too, which the window had dropped: sending it twice is harmless.
    let ahead = fixture.evidence_for(tip, 6).await;
    fixture.set_added_at(&ahead, Timestamp::now().0 + DAY_MILLIS);
    assert_eq!(sent().await, 2);
    let before = calls_of(&store, "PutAttestations");
    assert_eq!(sent().await, 0);
    assert_eq!(calls_of(&store, "PutAttestations"), before);
    assert_eq!(ids_of(&store.attestations().await).len(), 6);
}

fn fake_sigstore() -> FakeSigstore {
    FakeSigstore::start(
        "https://token.actions.githubusercontent.com",
        San::Uri(
            "https://github.com/reef-vcs/reef/.github/workflows/checks.yml@refs/heads/main"
                .to_owned(),
        ),
    )
}

impl Fixture {
    /// A daemon that trusts `sigstore`'s root, with a `ci` identity its keys are bound to.
    async fn with_sigstore(store: &FakeStore, sigstore: &FakeSigstore) -> Fixture {
        let daemon = TestDaemon::start_with(|config| {
            let root = config.paths.state_dir.with_file_name("trusted_root.json");
            std::fs::write(&root, sigstore.trusted_root()).unwrap();
            config.file.sigstore.trusted_root = root.display().to_string();
        })
        .await;
        daemon
            .client
            .create_identity(CreateIdentityRequest {
                name: "ci-main".to_owned(),
                kind: IdentityKind::Ci.into(),
                oidc: vec![OidcMatchSpec {
                    issuer: "https://token.actions.githubusercontent.com".to_owned(),
                    subject: "https://github.com/reef-vcs/reef/.github/workflows/checks.yml@refs/heads/main"
                        .to_owned(),
                }],
                ..CreateIdentityRequest::default()
            })
            .await
            .unwrap();
        let root = init_repository(&daemon, "repo", TestBackend::Reef).await;
        Fixture::register(daemon, root, store).await
    }

    /// Evidence about `tree`, added for `commit`, signed by a keyless session key.
    async fn keyless_evidence(
        &self,
        sigstore: &FakeSigstore,
        tree: &str,
        commit: ObjectId,
    ) -> Certified {
        let token = sigstore.token();
        let env = move |name: &str| (name == "SIGSTORE_ID_TOKEN").then(|| token.clone());
        let options = KeylessOptions {
            fulcio_url: sigstore.url().to_owned(),
            rekor_url: sigstore.url().to_owned(),
            ..KeylessOptions::default()
        };
        let key = self
            .daemon
            .client
            .issue_keyless_session_key(Actor::Executor, "", &options, &env)
            .await
            .unwrap();
        let added = Certified::claim(tree, "keyless", &key.signing_key);
        let id = self.add_again(&added, commit).await;
        Certified { id, ..added }
    }

    /// The daemon again, with its configuration changed.
    async fn reconfigured(
        self,
        configure: impl FnOnce(&mut reef_daemon::config::Config),
    ) -> Fixture {
        let Fixture { daemon, root, repo } = self;
        let mut stopped = daemon.stop_keeping().await;
        configure(&mut stopped.config);
        Fixture {
            daemon: stopped.start().await,
            root,
            repo,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sigstore_certificate_waits_for_keyless_keys() {
    let sigstore = fake_sigstore();
    let builder = MemoryStore::builder().sigstore_trusted_root(sigstore.trusted_root());
    let store = FakeStore::start(builder).await;
    let fixture = Fixture::with_sigstore(&store, &sigstore).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let added = fixture.keyless_evidence(&sigstore, &tree, tip).await;
    let fixture = fixture
        .reconfigured(|config| config.file.sigstore.enabled = false)
        .await;

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (1, 1), "{sent:?}");
    assert_eq!(
        sent.omitted,
        [OmittedPart {
            id: added.id.clone(),
            part: Part::UnverifiedCertificate
        }]
    );
    assert_eq!(
        store.attestations().await[0].attestation.certificate,
        Vec::<u8>::new()
    );
    let fixture = fixture
        .reconfigured(|config| config.file.sigstore.enabled = true)
        .await;
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(sent.omitted, []);
    assert_ne!(
        store.attestations().await[0].attestation.certificate,
        Vec::<u8>::new()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn this_daemons_witness_stays_when_the_store_has_room_for_one() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let id = fixture.evidence_for(tip, 1).await;
    // Older than this daemon's own, as an import would leave one.
    fixture.add_witness(&id, &signing_key(), 1_000);
    let (envelope, public_key) = signed_claim(&tree, 1);
    let witnesses = (0..15)
        .map(|n| witness(&id, &signing_key(), 2_000 + n))
        .collect();
    let attestation = store_v1::Attestation {
        envelope,
        public_key,
        witnesses,
        ..store_v1::Attestation::default()
    };
    store.took(attestation, Vec::new()).await;

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(
        sent.omitted,
        [OmittedPart {
            id,
            part: Part::Witnesses { count: 1 }
        }]
    );
    let query = AttestationQuery {
        witness_key_ids: vec![fixture.authority()],
        ..AttestationQuery::default()
    };
    let stored = store.writer().await.list_attestations(query).await.unwrap();
    assert_eq!(witnesses_of(&stored[0])[0], fixture.authority());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attestation_with_no_room_for_a_change_id_goes_without_it() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let added = fixture
        .certified_evidence(&tree, tip, "full", Actor::Agent)
        .await;
    // Another writer has filled its change ids, with neither certificate nor witness.
    let attestation = store_v1::Attestation {
        envelope: added.envelope.clone(),
        public_key: added.public_key.clone(),
        ..store_v1::Attestation::default()
    };
    let full = (0..64).map(|n| format!("{n:032x}")).collect();
    store.took(attestation, full).await;

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(sent.refused, []);
    assert_eq!(
        sent.omitted,
        [OmittedPart {
            id: added.id,
            part: Part::ChangeIds { count: 1 }
        }]
    );
    let stored = store.attestations().await;
    assert_eq!(stored[0].change_ids.len(), 64);
    assert_ne!(stored[0].attestation.certificate, Vec::<u8>::new());
    assert_eq!(witnesses_of(&stored[0]), [fixture.authority()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_another_daemon_pushed_is_owed_once_this_one_pushes_above_it() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let first = Fixture::new(&store).await;
    let second = Fixture::sharing(&first.root, &store).await;
    let tip = first.commit("main", None, &[("a", "one")]).await;
    let evidence = second.evidence_for(tip, 1).await;
    // Far older than any window of new rows.
    second.set_added_at(&evidence, Timestamp::now().0 - DAY_MILLIS / 24);
    // A newer row of the second's own, so that its read of new rows has moved past the first.
    let other = second.commit("other", None, &[("b", "two")]).await;
    let own = second.evidence_for(other, 2).await;
    second.push(&store, "other").await.unwrap();
    first.push(&store, "main").await.unwrap();

    // The second has pushed nothing that holds the commit, whatever the view says.
    let sent = second.push(&store, "other").await.unwrap().attestations;
    assert_eq!(sent.sent, 0, "{sent:?}");
    assert_eq!(ids_of(&store.attestations().await), [own.as_str()]);

    second.commit("above", Some(tip), &[("c", "three")]).await;
    let sent = second.push(&store, "above").await.unwrap().attestations;

    assert_eq!(sent.sent, 1, "{sent:?}");
    assert_eq!(
        ids_of(&store.attestations().await),
        sorted(vec![&own, &evidence])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_row_for_another_store_is_sent_nothing_the_first_was_given() {
    let first = FakeStore::start(MemoryStore::builder()).await;
    let second = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&first).await;
    let private = fixture.commit("main", None, &[("a", "one")]).await;
    let public = fixture.commit("public", None, &[("b", "two")]).await;
    let secret = fixture.evidence_for(private, 1).await;
    let shared = fixture.evidence_for(public, 2).await;
    fixture.push(&first, "main").await.unwrap();
    fixture.replace_origin(&second);

    // The view still has `main` under `origin`, which is now another store.
    fixture.push(&second, "public").await.unwrap();

    assert_eq!(ids_of(&first.attestations().await), [secret.as_str()]);
    assert_eq!(ids_of(&second.attestations().await), [shared.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_whose_origin_is_another_store_sends_it_nothing_of_the_first_one_s() {
    let first_store = FakeStore::start(MemoryStore::builder()).await;
    let second_store = FakeStore::start(MemoryStore::builder()).await;
    let first = Fixture::new(&first_store).await;
    let second = Fixture::sharing(&first.root, &second_store).await;
    let private = first.commit("main", None, &[("a", "one")]).await;
    let public = first.commit("public", None, &[("b", "two")]).await;
    let secret = second.evidence_for(private, 1).await;
    let shared = second.evidence_for(public, 2).await;
    first.push(&first_store, "main").await.unwrap();

    second.push(&second_store, "public").await.unwrap();
    assert_eq!(
        ids_of(&second_store.attestations().await),
        [shared.as_str()]
    );
    // Nor does what is added later.
    let late = second.evidence_for(private, 3).await;
    second.push(&second_store, "public").await.unwrap();
    assert_eq!(
        ids_of(&second_store.attestations().await),
        [shared.as_str()]
    );

    // Given the commit, the second store gets all three.
    second
        .commit("above", Some(private), &[("c", "three")])
        .await;
    second.push(&second_store, "above").await.unwrap();
    assert_eq!(
        ids_of(&second_store.attestations().await),
        sorted(vec![&shared, &secret, &late])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_row_owes_all_that_a_ref_reaches_again_when_it_is_already_there() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let commits = fixture.chain("main", None, 3).await;
    for (seed, &commit) in (1..).zip(&commits) {
        fixture.evidence_for(commit, seed).await;
    }
    assert_eq!(
        fixture
            .push(&store, "main")
            .await
            .unwrap()
            .attestations
            .sent,
        3
    );
    assert_eq!(
        fixture
            .push(&store, "main")
            .await
            .unwrap()
            .attestations
            .sent,
        0
    );
    fixture.replace_origin(&store);
    assert_eq!(fixture.tips(), []);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    // Sent again, and the store keeps one of each.
    assert_eq!(sent.sent, 3, "{sent:?}");
    assert_eq!(store.attestations().await.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_said_of_a_version_goes_after_an_amend_or_a_landing() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let base = fixture.commit("main", None, &[("a", "one")]).await;
    // Pushed, judged, then amended before the next push.
    let first = fixture.commit("feature", Some(base), &[("b", "1")]).await;
    fixture.push(&store, "feature").await.unwrap();
    let verdict = fixture.evidence_for(first, 1).await;
    fixture
        .write("feature", Change::Rewrite(first), &[("b", "2")])
        .await;
    fixture.push(&store, "feature").await.unwrap();
    assert_eq!(ids_of(&store.attestations().await), [verdict.as_str()]);

    // Pushed, tested and signed off, then landed as a rewrite with another tree.
    let x = fixture.commit("x", Some(base), &[("x", "1")]).await;
    fixture.push(&store, "x").await.unwrap();
    let test = fixture.evidence_for(x, 2).await;
    let (_, tree) = fixture.change_and_tree(x).await;
    let sign_off = fixture
        .certified_evidence(&tree, x, "review", Actor::Human)
        .await;
    let onto = fixture.commit("main", Some(base), &[("c", "3")]).await;
    let landed = fixture
        .write("main", Change::Onto(x, onto), &[("x", "1")])
        .await;
    assert_ne!(fixture.change_and_tree(landed).await.1, tree);
    fixture.push(&store, "main").await.unwrap();
    fixture.push(&store, "main").await.unwrap();

    assert_eq!(
        ids_of(&store.attestations().await),
        sorted(vec![&verdict, &test, &sign_off.id])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_describe_keeps_the_evidence_and_its_change() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tested = fixture.commit("main", None, &[("a", "one")]).await;
    let (change, _) = fixture.change_and_tree(tested).await;
    let before = fixture.evidence_for(tested, 1).await;
    let described = fixture
        .write("main", Change::Describe(tested, 1), &[])
        .await;
    assert_ne!(described, tested);

    fixture.push(&store, "main").await.unwrap();
    // Added for the hidden commit after the push of the one that replaced it.
    let after = fixture.evidence_for(tested, 2).await;
    fixture.push(&store, "main").await.unwrap();

    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), sorted(vec![&before, &after]));
    for attestation in &stored {
        assert_eq!(attestation.change_ids, std::slice::from_ref(&change));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_refused_after_a_push_has_answered_is_told_to_the_next_once() {
    // As in `one_refused_attestation_does_not_block_the_rest`, with a store slow to answer.
    let sigstore = fake_sigstore();
    let (store, switches) = switched_store().await;
    let fixture = Fixture::with_sigstore(&store, &sigstore).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let refused = fixture.keyless_evidence(&sigstore, &tree, tip).await;
    fixture.set_push_wait(Duration::from_secs(1));
    switches.delay.store(3_000, Ordering::SeqCst);

    let first = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(first.sending && first.refused.is_empty(), "{first:?}");
    fixture.idle().await;
    switches.delay.store(0, Ordering::SeqCst);
    let second = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!(second.refused.len(), 1, "{second:?}");
    assert_eq!(second.refused[0].id, refused.id);
    let third = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!(third.refused, Vec::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn one_row_that_runs_out_of_time_is_held_back_and_the_rest_go() {
    // The first two calls are slow: all three rows, then the first alone.
    for (slow, sent_now, owed_after) in [(2, 2, 1), (4, 0, 3)] {
        let (store, switches) = switched_store().await;
        let fixture = Fixture::new(&store).await;
        let tip = fixture.commit("main", None, &[("a", "one")]).await;
        fixture.add_many(tip, 3).await;
        fixture.set_call_budget(Duration::from_secs(3));
        switches.slow_calls.store(slow, Ordering::SeqCst);

        let sent = fixture.push(&store, "main").await.unwrap().attestations;

        assert_eq!((sent.sent, sent.owed), (sent_now, owed_after), "{sent:?}");
        // Four slow calls are two rows alone in a row, which says it is the store.
        assert_eq!(sent.problem.is_some(), slow == 4, "{sent:?}");
        let sent = fixture.push(&store, "main").await.unwrap().attestations;
        assert_eq!((sent.owed, sent.problem), (0, None));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_failure_is_not_told_once_the_store_has_answered() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.evidence_for(tip, 1).await;
    fixture.set_call_budget(Duration::from_secs(12));
    store.memory.set_down("PutAttestations", true);
    let first = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(first.problem.is_some(), "{first:?}");
    store.memory.set_down("PutAttestations", false);
    // The store answers about the rows, and takes none.
    store.memory.reject_call("PutAttestations", 1);

    let second = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!(second.held_back.len(), 1, "{second:?}");
    assert_eq!(second.problem, None);
}

/// Removes the index's files, and not its directories or the file that says what kind it is:
/// jj writes into it again, and reads the commits anew.
fn remove_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            remove_files(&path);
        } else if path.file_name().is_some_and(|name| name != "type") {
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_collection_under_the_walk_never_shortens_what_is_owed() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let first = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // The index's files go after the repository was loaded, and before the walk.
    let tip = fixture.chain("main", Some(first), 100).await[99];
    let evidence = fixture.evidence_for(tip, 1).await;
    let index = fixture.root.join(".jj/repo/index");
    fixture.at(PushPoint::Answered, move || {
        remove_files(&index);
        false
    });
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!(sent.sent, 1, "{sent:?}");
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);

    // The commits themselves go: the walk fails, and nothing is taken as given.
    let tips = fixture.tips();
    fixture.chain("main", Some(tip), 300).await;
    let reef = fixture.reef_dir();
    fixture.at(PushPoint::Answered, move || {
        ObjectCache::open(&reef).unwrap().gc(&[], i64::MAX).unwrap();
        false
    });

    let answer = fixture.push(&store, "main").await;

    if let Ok(pushed) = answer {
        assert!(pushed.attestations.problem.is_some(), "{pushed:?}");
    }
    assert_eq!((fixture.tips(), fixture.owed()), (tips, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_accepted_after_its_commit_was_described_still_sends() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tested = fixture.commit("main", None, &[("a", "one")]).await;
    let (change, tree) = fixture.change_and_tree(tested).await;
    fixture
        .write("main", Change::Describe(tested, 1), &[])
        .await;
    fixture.push(&store, "main").await.unwrap();
    let result = fixture.add_evidence(&tree, 1, "").await;
    // A finished job of the commit the describe hid, as accepting its result records it.
    fixture.sql(&format!(
        "INSERT INTO jobs(repo_id, id, protocol, tree_id, commit_id, change_id, kinds, targets,
             requirements, spec_digest, wall_time_ms, priority, state, max_attempts,
             submitted_at, queue_expires_at)
           VALUES ('{repo}', 'job_0000000000000001', 1, '{tree}', '{commit}', '{change}', '[]',
             '[]', '[]', 'x', 1, 0, 'completed', 1, 0, 0);
         INSERT INTO job_evidence(repo_id, job_id, evidence_id, seq, attempt, kind, created,
             fresh, accepted_at)
           VALUES ('{repo}', 'job_0000000000000001', '{result}', 1, 1, 'test', 1, 1, {now})",
        repo = fixture.repo.as_hex(),
        commit = tested.hex(),
        now = Timestamp::now().0
    ));

    fixture.push(&store, "main").await.unwrap();

    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), [result.as_str()]);
    assert_eq!(stored[0].change_ids, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_the_store_took_without_answering_counts_once_it_is_found_there() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let first = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(first, 1).await;
    // The store has the ref; the push ends before anything of it is saved here.
    fixture.at(PushPoint::Answered, || true);
    assert!(fixture.push(&store, "main").await.is_err());
    fixture
        .write("main", Change::Rewrite(first), &[("a", "two")])
        .await;

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_answers_lost_in_a_row_lose_nothing_of_the_first_version() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let first = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(first, 1).await;
    // Each time the store has the ref, and the push ends before anything is saved of it.
    fixture.at(PushPoint::Answered, || true);
    assert!(fixture.push(&store, "main").await.is_err());
    let second = fixture
        .write("main", Change::Rewrite(first), &[("a", "two")])
        .await;
    fixture.at(PushPoint::Answered, || true);
    assert!(fixture.push(&store, "main").await.is_err());
    fixture
        .write("main", Change::Rewrite(second), &[("a", "three")])
        .await;

    fixture.push(&store, "main").await.unwrap();

    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_always_slow_does_not_stop_the_one_behind_it_at_the_next_push() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    let slow = fixture.add_evidence(&tree, 1, &tip.hex()).await;
    fixture.set_call_budget(Duration::from_secs(3));
    switches.slow_calls.store(1, Ordering::SeqCst);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (0, 1), "{sent:?}");
    // One that is sent after it: rows go in the order of their ids.
    let behind = (2..=u8::MAX)
        .find(|&seed| sha256_hex(&signed_claim(&tree, seed).0) > slow)
        .unwrap();
    fixture.add_evidence(&tree, behind, &tip.hex()).await;
    switches.slow_calls.store(1, Ordering::SeqCst);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (1, 1), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_one_store_refused_is_not_told_to_a_push_to_another() {
    let sigstore = fake_sigstore();
    let (first, switches) = switched_store().await;
    let trusting = MemoryStore::builder().sigstore_trusted_root(sigstore.trusted_root());
    let second = FakeStore::start(trusting).await;
    let fixture = Fixture::with_sigstore(&first, &sigstore).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let (_, tree) = fixture.change_and_tree(tip).await;
    fixture.keyless_evidence(&sigstore, &tree, tip).await;
    fixture.set_push_wait(Duration::from_secs(1));
    switches.delay.store(3_000, Ordering::SeqCst);
    let sent = fixture.push(&first, "main").await.unwrap().attestations;
    assert!(sent.sending, "{sent:?}");
    fixture.idle().await;
    fixture.set_push_wait(LONG_WAIT);
    fixture.replace_origin(&second);
    // The view still names the first store's `main`, so the second gets a ref above it.
    fixture.commit("moved", Some(tip), &[("b", "two")]).await;

    let sent = fixture.push(&second, "moved").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.refused), (1, Vec::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_to_a_commit_with_another_tree_sends_nothing_about_it() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let pushed = fixture.commit("main", None, &[("a", "one")]).await;
    let private = fixture.commit("wip", None, &[("b", "two")]).await;
    let (change, _) = fixture.change_and_tree(pushed).await;
    let (_, tree) = fixture.change_and_tree(private).await;
    let unpushed = fixture.add_evidence(&tree, 1, "").await;
    fixture.push(&store, "main").await.unwrap();
    // As a landing links what it pinned to the commit it landed.
    let link = || {
        fixture.sql(&format!(
            "INSERT INTO evidence_links(repo_id, change_id, evidence_id, commit_id, linked_at)
             VALUES ('{}', '{change}', '{unpushed}', '{}', {})",
            fixture.repo.as_hex(),
            pushed.hex(),
            Timestamp::now().0
        ));
    };
    link();

    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (0, 0), "{sent:?}");

    // Given the commit with its tree, the store gets it, without that link.
    fixture.push(&store, "wip").await.unwrap();
    let stored = store.attestations().await;
    assert_eq!(ids_of(&stored), [unpushed.as_str()]);
    assert_eq!(stored[0].change_ids, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_slower_than_ten_seconds_gets_everything() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    switches.delay.store(12_000, Ordering::SeqCst);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(sent.sending && sent.problem.is_none(), "{sent:?}");
    fixture.idle().await;

    assert_eq!(fixture.owed(), 0);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_runs_out_of_time_is_tried_again_with_half_the_rows() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 4).await;
    fixture.set_call_budget(Duration::from_secs(4));
    switches.delay.store(8_000, Ordering::SeqCst);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(sent.sending, "{sent:?}");
    // The call under way runs out of time; those after it find the store quick again.
    switches.delay.store(0, Ordering::SeqCst);
    fixture.idle().await;

    assert_eq!(fixture.owed(), 0);
    assert_eq!(store.attestations().await.len(), 4);
    // The store counts no call its client gave up: the four rows then went two at a time.
    assert_eq!(calls_of(&store, "PutAttestations"), 2);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!(sent.problem, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_failure_is_told_until_a_call_succeeds() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.evidence_for(tip, 1).await;
    // Retried for five seconds, longer than a push waits.
    fixture.set_call_budget(Duration::from_secs(12));
    store.memory.set_down("PutAttestations", true);

    let first = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(first.sending && first.problem.is_none(), "{first:?}");
    fixture.idle().await;
    let second = fixture.push(&store, "main").await.unwrap().attestations;

    let problem = second.problem.unwrap_or_default();
    assert!(problem.contains("unavailable"), "{problem}");
    fixture.idle().await;
    store.memory.set_down("PutAttestations", false);
    let third = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((third.sent, third.problem), (1, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_with_another_token_gets_a_pass_of_its_own() {
    const OTHER: &str = "reef_fedcba9876543210_another-secret";
    let switches = Arc::<Switches>::default();
    let gate = Gate(Arc::clone(&switches));
    let builder = MemoryStore::builder()
        .token(OTHER, Scope::Admin)
        .authorizer(Arc::new(gate));
    let store = FakeStore::start(builder).await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    // The first token is revoked while its call is under way.
    switches.delay.store(5_000, Ordering::SeqCst);
    switches.deny_next_token.store(true, Ordering::SeqCst);
    let first = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(first.sending, "{first:?}");
    switches.delay.store(0, Ordering::SeqCst);
    // This one waits until its own pass is over.
    fixture.set_push_wait(LONG_WAIT);
    let mut request = fixture.request(&store, bookmark_target("main"));
    request.credential.token = Token::new(OTHER);

    let second = push(fixture.daemon.handle.state(), request)
        .await
        .unwrap()
        .attestations;

    assert_eq!((second.sent, second.owed), (1, 0), "{second:?}");
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sender_that_ends_early_does_not_say_it_is_sending() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.evidence_for(tip, 1).await;
    fixture.at(PushPoint::Sending, || true);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sending, sent.owed), (false, 1), "{sent:?}");
    let problem = sent.problem.unwrap_or_default();
    assert!(problem.contains("ended early"), "{problem}");
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.problem), (1, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_row_stops_the_old_connection() {
    let (first, switches) = switched_store().await;
    let second = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&first).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 150).await;
    // Long enough for the row to be replaced while the first call is under way.
    switches.delay.store(6_000, Ordering::SeqCst);
    let sent = fixture.push(&first, "main").await.unwrap().attestations;
    assert!(sent.sending, "{sent:?}");

    fixture.replace_origin(&second);
    // The view still names the first store's `main`, so the second gets a ref above it.
    fixture.commit("moved", Some(tip), &[("b", "two")]).await;
    fixture.push(&second, "moved").await.unwrap();
    fixture.idle().await;

    // The old store got the call under way and no more; the new one all there is.
    assert_eq!(first.attestations().await.len(), 50);
    assert_eq!(second.attestations().await.len(), 150);
    assert_eq!(fixture.owed(), 0);
}

/// What the test of random work knows of a piece of evidence: who added it, and the commit it
/// was added for.
#[derive(Debug)]
struct About {
    daemon: usize,
    /// The change of the add that stored it; `None` for evidence that names only its tree.
    first: Option<String>,
    /// The changes it is linked to, that one among them.
    linked: BTreeSet<String>,
    tree: String,
}

/// `commit` and all its ancestors, each with its change and its tree.
fn lineage(root: &Path, commit: ObjectId) -> Vec<(ObjectId, String, String)> {
    let repo = load(root);
    let mut next = vec![CommitId::new(commit.as_bytes().to_vec())];
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    while let Some(id) = next.pop() {
        if id == *repo.store().root_commit_id() || !seen.insert(id.clone()) {
            continue;
        }
        let commit = pollster::block_on(repo.store().get_commit_async(&id)).unwrap();
        next.extend(commit.parent_ids().iter().cloned());
        found.push((
            ObjectId::from_bytes(id.as_bytes()).unwrap(),
            commit.change_id().hex(),
            commit.tree_ids().as_resolved().unwrap().hex(),
        ));
    }
    found
}

/// The local bookmarks of the repository at `root`, each with its commit.
fn local_bookmarks(root: &Path) -> BTreeMap<String, ObjectId> {
    load(root)
        .view()
        .local_bookmarks()
        .filter_map(|(name, target)| {
            let commit = target.as_normal()?;
            let commit = ObjectId::from_bytes(commit.as_bytes()).unwrap();
            Some((name.as_str().to_owned(), commit))
        })
        .collect()
}

fn delete_bookmark(root: &Path, name: &str) {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), RefTarget::absent());
    pollster::block_on(tx.commit("outside")).unwrap();
}

/// The commits each daemon's pushes gave each store, as the changes and trees they have.
type Given = [[HashSet<(String, String)>; 2]; 2];

impl Fixture {
    /// Daemon `own`'s push of `target` to store `store`: its `origin` is the store of its
    /// own number, and `other` the other.
    async fn push_to(
        &self,
        own: usize,
        store: usize,
        stores: &[FakeStore; 2],
        target: StorePushTarget,
    ) -> Result<StorePushed, StorePushError> {
        let mut request = self.request(&stores[store], target);
        if store != own {
            "other".clone_into(&mut request.remote);
        }
        push(self.daemon.handle.state(), request).await
    }

    /// Links evidence to the commit a landing landed, as the landing writes it.
    fn link_as_a_landing(&self, evidence: &str, change: &str, landed: ObjectId) {
        self.sql(&format!(
            "INSERT INTO evidence_links(repo_id, change_id, evidence_id, commit_id, linked_at)
             VALUES ('{}', '{change}', '{evidence}', '{}', {}) ON CONFLICT DO NOTHING",
            self.repo.as_hex(),
            landed.hex(),
            Timestamp::now().0
        ));
    }

    /// One random change to the repository under the bookmark `name`, with `any` a commit to
    /// build on; the commit it writes.
    async fn work(&self, action: u8, step: u8, name: &str, any: ObjectId) -> Option<ObjectId> {
        let path = format!("f{step}");
        let files = [(path.as_str(), path.as_str())];
        let tip = local_bookmarks(&self.root).get(name).copied();
        match (action, tip) {
            (0..=2, _) => Some(self.commit(name, Some(any), &files).await),
            (3, Some(tip)) => Some(self.write(name, Change::Rewrite(tip), &files).await),
            (4, Some(tip)) => Some(self.write(name, Change::Describe(tip, step), &[]).await),
            // A landing: the change moves onto another commit, its tree with it or not.
            (5, Some(tip)) if lineage(&self.root, any).iter().all(|(id, ..)| *id != tip) => {
                Some(self.write(name, Change::Onto(tip, any), &files).await)
            }
            (6, Some(_)) => {
                delete_bookmark(&self.root, name);
                None
            }
            _ => None,
        }
    }

    /// A new row for the remote at `store`, at the position the store has now.
    async fn renew(&self, remote: &str, store: &FakeStore) {
        let position = store.writer().await.info().await.unwrap().position;
        self.sql(&format!(
            "DELETE FROM store_remotes WHERE name = '{remote}'"
        ));
        let cache = ObjectCache::open(&self.reef_dir()).unwrap();
        self.db()
            .insert_store_remote(
                &cache,
                self.repo,
                remote,
                &store.remote(),
                &store.id,
                position,
            )
            .unwrap();
    }
}

/// A landing links what was pinned for it, some evidence here, to the commit it landed, with
/// its tree or not.
async fn land(
    rng: &mut StdRng,
    daemons: &[Fixture; 2],
    evidence: &mut HashMap<String, About>,
    landed: ObjectId,
) {
    let mut ids: Vec<&String> = evidence.keys().collect();
    // A map's order is not the same from run to run.
    ids.sort_unstable();
    if ids.is_empty() {
        return;
    }
    let pinned = ids[rng.random_range(0..ids.len())].clone();
    let about = evidence.get_mut(&pinned).unwrap();
    let (change, _) = daemons[about.daemon].change_and_tree(landed).await;
    daemons[about.daemon].link_as_a_landing(&pinned, &change, landed);
    about.linked.insert(change);
}

/// Each attestation each store holds is about a tree that store was given, and linked only to
/// a change the store was given with that tree.
async fn nothing_unknown(
    step: u8,
    stores: &[FakeStore; 2],
    given: &Given,
    evidence: &HashMap<String, About>,
) {
    for (store, fake) in stores.iter().enumerate() {
        let had: Vec<&(String, String)> = given.iter().flat_map(|own| &own[store]).collect();
        for stored in fake.attestations().await {
            let about = &evidence[&stored.id];
            assert!(
                had.iter().any(|(_, tree)| *tree == about.tree),
                "step {step}: {about:?} went to a store without its tree"
            );
            for change in &stored.change_ids {
                // A pass of a key nobody knows takes its first add's change alone.
                assert_eq!(Some(change), about.first.as_ref(), "step {step}");
                assert!(
                    had.iter()
                        .any(|(c, tree)| c == change && *tree == about.tree),
                    "step {step}: {about:?} went with a change the store was not given"
                );
            }
        }
    }
}

/// One more push of each daemon to each store, of a ref nobody else moves, after which all that
/// is due there has arrived; how much that is.
async fn everything_due(
    daemons: &[Fixture; 2],
    stores: &[FakeStore; 2],
    given: &Given,
    evidence: &HashMap<String, About>,
) -> usize {
    let mut arrived = 0;
    for own in 0..2 {
        for store in 0..2 {
            let name = format!("last-{own}-{store}");
            daemons[own].commit(&name, None, &[(&name, &name)]).await;
            let target = StorePushTarget::Bookmark { name, force: false };
            let answer = daemons[own].push_to(own, store, stores, target).await;
            let sent = answer.unwrap().attestations;
            assert_eq!((sent.sending, sent.owed), (false, 0), "{sent:?}");
            let held = stores[store].attestations().await;
            for (id, about) in evidence {
                let due = about.daemon == own
                    && about.linked.iter().any(|change| {
                        given[own][store].contains(&(change.clone(), about.tree.clone()))
                    });
                if due {
                    arrived += 1;
                    assert!(
                        held.iter().any(|a| &a.id == id),
                        "{about:?} never reached store {store}"
                    );
                }
            }
        }
    }
    arrived
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_to_a_store_that_was_not_given_its_commit_and_what_is_due_arrives() {
    const NAMES: [&str; 3] = ["a", "b", "c"];
    let stores = [
        FakeStore::start(MemoryStore::builder()).await,
        FakeStore::start(MemoryStore::builder()).await,
    ];
    // What each store is restored to.
    let snapshots = [stores[0].memory.snapshot(), stores[1].memory.snapshot()];
    // Two daemons on one repository: `origin` is the first store to one and the second to the
    // other, and both write the one view.
    let first = Fixture::new(&stores[0]).await;
    first.add_other_remote(&stores[1]);
    let second = Fixture::sharing(&first.root, &stores[1]).await;
    second.add_other_remote(&stores[0]);
    let daemons = [first, second];
    let root = daemons[0].root.clone();

    let mut rng = StdRng::seed_from_u64(0x0403);
    let mut commits: Vec<ObjectId> = Vec::new();
    let mut evidence: HashMap<String, About> = HashMap::new();
    let mut given = Given::default();
    let mut pushed = 0;
    for name in NAMES {
        commits.push(daemons[0].commit(name, None, &[(name, name)]).await);
    }
    for step in 0..120_u8 {
        let name = NAMES[rng.random_range(0..NAMES.len())];
        let any = commits[rng.random_range(0..commits.len())];
        let action = rng.random_range(0..12);
        let written = daemons[0].work(action, step, name, any).await;
        commits.extend(written);
        if action == 5
            && let Some(landed) = written
        {
            land(&mut rng, &daemons, &mut evidence, landed).await;
        }
        // A store restored from a backup: each daemon finds out, and is given a new row.
        if action == 7 && step % 3 == 0 {
            let store = rng.random_range(0..2);
            stores[store]
                .memory
                .simulate_restore(snapshots[store].clone());
            for (own, daemon) in daemons.iter().enumerate() {
                let remote = if store == own { "origin" } else { "other" };
                daemon.renew(remote, &stores[store]).await;
                given[own][store].clear();
            }
        }

        if rng.random_bool(0.6) {
            let daemon = rng.random_range(0..2);
            let commit = commits[rng.random_range(0..commits.len())];
            let (change, tree) = daemons[daemon].change_and_tree(commit).await;
            // Some name only their tree, as `reef evidence add` with no revision does.
            let named = rng.random_bool(0.8);
            let id = if named {
                daemons[daemon].evidence_for(commit, step).await
            } else {
                daemons[daemon].add_evidence(&tree, step, "").await
            };
            let first = named.then_some(change);
            let linked = first.iter().cloned().collect();
            evidence.insert(
                id,
                About {
                    daemon,
                    first,
                    linked,
                    tree,
                },
            );
        }

        let (own, store) = (rng.random_range(0..2), rng.random_range(0..2));
        let target = if rng.random_bool(0.2) {
            StorePushTarget::Change {
                commit: any,
                expected: None,
                force: true,
            }
        } else {
            StorePushTarget::Bookmark {
                name: name.to_owned(),
                force: true,
            }
        };
        // A push can fail: the view two daemons write names another store's position, or
        // the bookmark is deleted.
        if let Ok(answer) = daemons[own].push_to(own, store, &stores, target).await {
            assert_eq!(
                (answer.attestations.sending, &answer.attestations.problem),
                (false, &None),
                "step {step}"
            );
            pushed += 1;
            given[own][store].extend(
                lineage(&root, answer.commit)
                    .into_iter()
                    .map(|(_, change, tree)| (change, tree)),
            );
        }

        nothing_unknown(step, &stores, &given, &evidence).await;
    }
    assert!(pushed >= 40, "only {pushed} pushes of 120 went");

    let arrived = everything_due(&daemons, &stores, &given, &evidence).await;
    assert!(arrived >= 30, "only {arrived} were due");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stack_pushed_five_times_sends_each_row_once() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let first = fixture.commit("one", None, &[("a", "1")]).await;
    let second = fixture.commit("two", Some(first), &[("b", "2")]).await;
    let mut top = fixture.commit("stack", Some(second), &[("c", "3")]).await;
    for (commit, seed) in [(first, 1), (second, 2), (top, 3)] {
        fixture.evidence_for(commit, seed).await;
    }
    assert_eq!(fixture.push_change(&store, top, None).await.sent, 3);

    // The top is amended and pushed four more times: the commits below are sent no more.
    for round in 0..4 {
        let text = round.to_string();
        let next = fixture
            .write("stack", Change::Rewrite(top), &[("n", &text)])
            .await;
        let sent = fixture.push_change(&store, next, Some(top)).await;
        assert_eq!(sent, SentAttestations::default(), "round {round}");
        top = next;
    }

    // A row added after the push of a change goes with the next.
    fixture.evidence_for(first, 4).await;
    assert_eq!(fixture.push_change(&store, top, Some(top)).await.sent, 1);
    // One tip for each version of the top that was pushed: no one of them reaches another.
    assert_eq!(fixture.tips().len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_cannot_save_what_it_owes_succeeds_and_the_next_finds_it() {
    // Neither of the two is saved without the other.
    for refused in ["attest_tip:%", "attest_owed:%"] {
        let store = FakeStore::start(MemoryStore::builder()).await;
        let fixture = Fixture::new(&store).await;
        let first = fixture.commit("main", None, &[("a", "one")]).await;
        let sent = fixture.evidence_for(first, 1).await;
        fixture.push(&store, "main").await.unwrap();
        // Tested an hour before its push, so only the commits the push adds find it.
        let tip = fixture.commit("main", Some(first), &[("b", "two")]).await;
        let old = fixture.evidence_for(tip, 2).await;
        fixture.set_added_at(&old, fixture.seen().since - DAY_MILLIS / 24);
        let tips = fixture.tips();
        fixture.sql(&format!(
            "CREATE TRIGGER refuse BEFORE INSERT ON meta WHEN NEW.key LIKE '{refused}'
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
        ));

        let pushed = fixture.push(&store, "main").await.unwrap();

        assert_eq!(pushed.commit, tip);
        assert_eq!(fixture.tracked("main").await, Some(tip));
        assert_eq!(pushed.attestations.sent, 0);
        assert!(pushed.attestations.problem.is_some(), "{pushed:?}");
        assert_eq!((fixture.owed(), fixture.tips()), (0, tips), "{refused}");

        fixture.sql("DROP TRIGGER refuse");
        let pushed = fixture.push(&store, "main").await.unwrap();
        assert_eq!(pushed.attestations.sent, 1, "{pushed:?}");
        assert_eq!(
            ids_of(&store.attestations().await),
            sorted(vec![&sent, &old])
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_collected_tip_leaves_its_parents_given() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // As after a collection: the tip's commit is no longer here, and its parent is.
    let collected = Tip {
        commit: ObjectId::of(b"collected"),
        parents: vec![tip],
    };
    let update = TipsUpdate {
        from_saved: true,
        add: vec![collected],
        remove: vec![tip],
    };
    fixture
        .db()
        .owe_attestations(
            fixture.repo,
            "origin",
            &fixture.row(),
            &[],
            Some(&update),
            None,
        )
        .unwrap();
    let other = fixture.commit("other", None, &[("b", "two")]).await;

    fixture.push(&store, "other").await.unwrap();

    let mut expected = vec![tip, other];
    expected.sort_unstable();
    assert_eq!(fixture.tips(), expected);
    let late = fixture.evidence_for(tip, 1).await;
    fixture.push(&store, "other").await.unwrap();
    assert_eq!(ids_of(&store.attestations().await), [late.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backlog_is_sent_after_the_push_has_answered() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 150).await;
    switches.delay.store(1_500, Ordering::SeqCst);
    let started = Instant::now();

    let first = fixture.push(&store, "main").await.unwrap().attestations;

    assert!(first.sending, "{first:?}");
    assert!(first.sent < 150 && first.owed > 0, "{first:?}");
    // Meanwhile a push of another ref starts no second sender, and waits no longer. What it
    // owes is sent by the one running.
    let other = fixture.commit("other", Some(tip), &[("b", "two")]).await;
    fixture.evidence_for(other, 200).await;
    let second = fixture.push(&store, "other").await.unwrap().attestations;
    assert!(
        second.refused.is_empty() && second.problem.is_none(),
        "{second:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));

    fixture.idle().await;
    assert_eq!(fixture.owed(), 0);
    assert_eq!(store.attestations().await.len(), 151);
    // Three calls of fifty and one more for the row that came meanwhile, at most: nothing was
    // sent twice.
    assert!(calls_of(&store, "PutAttestations") <= 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_stops_answering_ends_the_sender_and_keeps_the_rows() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    let evidence = fixture.evidence_for(tip, 1).await;
    store.memory.set_down("PutAttestations", true);
    fixture.set_call_budget(Duration::from_secs(12));
    let started = Instant::now();

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        (sent.sent, sent.owed, sent.sending),
        (0, 1, true),
        "{sent:?}"
    );
    // The sender's own budget, not the push's 120 seconds.
    fixture.idle().await;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(fixture.owed(), 1);

    store.memory.set_down("PutAttestations", false);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (1, 0), "{sent:?}");
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_refused_for_itself_is_held_back_and_the_rest_go() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 120).await;
    // The second call of three, refused with no row named.
    store.memory.reject_call("PutAttestations", 2);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (70, 50), "{sent:?}");
    assert_eq!(sent.held_back.len(), 50);
    assert!(
        sent.held_back[0].why.contains("rejected by the test"),
        "{sent:?}"
    );
    assert_eq!((sent.refused, sent.problem), (Vec::new(), None));
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (50, 0), "{sent:?}");
    assert_eq!(store.attestations().await.len(), 120);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_too_old_for_change_ids_stays_owed_the_rows() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 3).await;
    store.memory.ignore_change_id_lists(true);

    let sent = fixture.push(&store, "main").await.unwrap().attestations;

    assert_eq!((sent.sent, sent.owed), (0, 3), "{sent:?}");
    let problem = sent.problem.unwrap_or_default();
    assert!(problem.contains("too old"), "{problem}");
    assert_eq!(store.bookmarks().await, [("main".to_owned(), tip)]);
    // A store that reads them gets the links.
    store.memory.ignore_change_id_lists(false);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert_eq!((sent.sent, sent.owed), (3, 0), "{sent:?}");
    let (change, _) = fixture.change_and_tree(tip).await;
    for stored in store.attestations().await {
        assert_eq!(stored.change_ids, std::slice::from_ref(&change));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_repository_stops_its_sender() {
    let (store, switches) = switched_store().await;
    let fixture = Fixture::new(&store).await;
    fixture.set_push_wait(Duration::from_secs(2));
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.add_many(tip, 250).await;
    switches.delay.store(1_000, Ordering::SeqCst);
    let sent = fixture.push(&store, "main").await.unwrap().attestations;
    assert!(sent.sending, "{sent:?}");

    fixture
        .daemon
        .client
        .forget_repository(&fixture.repo.to_string())
        .await
        .unwrap();

    fixture.idle().await;
    // Five calls in all, and it stops at the next one it would have made.
    assert!(calls_of(&store, "PutAttestations") < 5);
    assert_eq!(fixture.attestation_meta(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_time_that_cannot_be_saved_leaves_the_rows_to_be_read_again() {
    let store = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&store).await;
    let tip = fixture.commit("main", None, &[("a", "one")]).await;
    fixture.push(&store, "main").await.unwrap();
    // Added after the push, so only the read of new rows finds it.
    let evidence = fixture.evidence_for(tip, 1).await;
    let seen = fixture.seen();
    fixture.sql(
        "CREATE TRIGGER refuse BEFORE INSERT ON meta WHEN NEW.key LIKE 'attest_seen:%'
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    );

    let pushed = fixture.push(&store, "main").await.unwrap();

    assert!(pushed.attestations.problem.is_some(), "{pushed:?}");
    assert_eq!(fixture.seen(), seen);
    fixture.sql("DROP TRIGGER refuse");
    let pushed = fixture.push(&store, "main").await.unwrap();
    assert_eq!(pushed.attestations.problem, None);
    assert_ne!(fixture.seen(), seen);
    assert_eq!(ids_of(&store.attestations().await), [evidence.as_str()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_remotes_in_turn_are_each_sent_only_what_is_new_to_them() {
    let first = FakeStore::start(MemoryStore::builder()).await;
    let second = FakeStore::start(MemoryStore::builder()).await;
    let fixture = Fixture::new(&first).await;
    fixture.add_other_remote(&second);
    let mut commits = fixture.chain("main", None, 199).await;
    for (n, &commit) in commits.iter().enumerate() {
        fixture
            .evidence_for(commit, u8::try_from(n % 250).unwrap())
            .await;
    }

    let mut sent = Vec::new();
    for turn in 0..6 {
        let tip = fixture.chain("main", commits.last().copied(), 1).await[0];
        fixture.evidence_for(tip, 250).await;
        commits.push(tip);
        let attestations = if turn % 2 == 0 {
            fixture.push(&first, "main").await.unwrap().attestations
        } else {
            fixture.push_other(&second, "main").await
        };
        sent.push(attestations.sent);
    }

    // The first push to each sends all it has; then each gets the two it has not seen.
    assert_eq!(sent, [200, 201, 2, 2, 2, 2]);
}
