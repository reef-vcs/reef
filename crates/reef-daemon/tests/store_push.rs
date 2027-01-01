//! A Reef-backend repository's pushes to a store (R4.03 PR 10c-1), against `MemoryStore`. An
//! object marked `on_store` may later be removed here, so most of these are about when a mark
//! is not set, or is cleared.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use common::{TestBackend, TestDaemon, test_settings};
use jj_lib::backend::{CommitId, CopyId, TreeValue};
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{RefName, RemoteName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use reef_api::store::auth::Scope;
use reef_api::v1::IfNotJj;
use reef_client::remote::{RemoteUrl, Token};
use reef_daemon::db::{Db, DbError, StoreStop};
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::sync::{PushPoint, StorePush, StorePushError, StorePushTarget, StorePushed, push};
use reef_error::{Classify as _, ErrorKind};
use reef_objects::ObjectId;
use reef_pack::ObjectCache;
use reef_store_testing::conformance::{Control as _, Snapshot};
use reef_store_testing::{MemoryStore, MemoryStoreBuilder};
use reef_sync::{
    Credential, MemoryPositions, Position, PushError, PushId, RefKey, RefUpdate, Repository, Store,
    StoreRemote, SyncError,
};
use tokio::sync::oneshot;

const TOKEN: &str = "reef_0123456789abcdef_a-secret-nobody-may-see";
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// A `MemoryStore` with one repository.
struct FakeStore {
    memory: MemoryStore,
    id: String,
    /// The store before it had the repository.
    empty: Snapshot,
}

impl FakeStore {
    async fn start(builder: MemoryStoreBuilder) -> FakeStore {
        let memory = builder.token(TOKEN, Scope::Admin).start().await.unwrap();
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
        Fixture {
            daemon: daemon.restart().await,
            root,
            repo,
        }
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
    let (base, rewritten) = match *change {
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
    let commit = if rewritten {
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
    let release = std::sync::Mutex::new(release);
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
    let release = std::sync::Mutex::new(release);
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
    let release = std::sync::Mutex::new(release);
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

    fixture.push(&store, "main").await.unwrap_err();

    assert_eq!(fixture.marked(), 0);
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
    fixture.push(&store, "main").await.unwrap();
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

    fixture.push(&store, "main").await.unwrap();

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
