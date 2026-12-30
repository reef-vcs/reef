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
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, RemoteName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use reef_api::store::auth::Scope;
use reef_api::v1::IfNotJj;
use reef_client::remote::{RemoteUrl, Token};
use reef_daemon::db::{Db, StoreStop};
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::sync::{PushPoint, StorePush, StorePushError, StorePushTarget, StorePushed, push};
use reef_objects::ObjectId;
use reef_pack::ObjectCache;
use reef_store_testing::conformance::Control as _;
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
}

impl FakeStore {
    async fn start(builder: MemoryStoreBuilder) -> FakeStore {
        let memory = builder.token(TOKEN, Scope::Admin).start().await.unwrap();
        let mut store = FakeStore {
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

/// A daemon with one Reef-backend repository that has the store remote `origin`.
struct Fixture {
    daemon: TestDaemon,
    root: PathBuf,
    repo: RepoId,
}

impl Fixture {
    async fn new(store: &FakeStore) -> Fixture {
        let daemon = TestDaemon::start().await;
        let root = daemon.tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let init = root.clone();
        tokio::task::spawn_blocking(move || {
            TestBackend::Reef.init(&init, &test_settings()).unwrap();
        })
        .await
        .unwrap();
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .unwrap();
        let repo: RepoId = registered.repository.unwrap().id.parse().unwrap();
        daemon
            .handle
            .state()
            .db
            .insert_store_remote(
                repo,
                "origin",
                &store.remote(),
                &store.id,
                Position {
                    epoch: 1,
                    sequence: 0,
                },
            )
            .unwrap();
        Fixture { daemon, root, repo }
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
    assert!(
        matches!(refused, StorePushError::Bookmark(_)),
        "{refused:?}"
    );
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
            matches!(error, StorePushError::WentBack { why, .. } if why == expected),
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
        matches!(error, StorePushError::WentBack { .. }),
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
        matches!(error, StorePushError::WentBack { .. }),
        "{error:?}"
    );

    drop(go);
    first.await.unwrap().unwrap();

    assert_eq!(fixture.marked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_waits_for_a_mark_in_progress() {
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

    let second = fixture.start_push(&store, "other");
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(fixture.stopped(), None, "the stop waits");
    drop(go);
    first.await.unwrap().unwrap();
    let error = second.await.unwrap().unwrap_err();
    assert!(
        matches!(error, StorePushError::WentBack { .. }),
        "{error:?}"
    );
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
            "SELECT count(*) FROM meta WHERE key LIKE 'push_staging:%' OR key LIKE 'store_endpoint:%'",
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
    let row = db.store_remote(repo, "origin").unwrap().unwrap();
    assert!(row.endpoint.is_some(), "the remote itself stays");
}
