//! Pushes from a local cache to `MemoryStore`: cut off, raced, over a quota
//! and with marks that are wrong.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rand::{RngExt as _, SeedableRng as _};
use rand_chacha::ChaCha8Rng;
use reef_api::store::v1;
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Person, Tree};
use reef_pack::{CacheError, Marks, ObjectCache};
use reef_store_testing::conformance::Control;
use reef_store_testing::{MemoryStore, MemoryStoreBuilder};
use reef_sync::{
    BoxError, MemoryPositions, ObjectState, Push, PushError, PushHost, PushId, Pushed, RefKey,
    Repository, SyncError,
};
use tokio::task::JoinHandle;

use crate::fake::{self, Fake, Script, fail, ok};
use crate::support::{Fixture, apply, bookmark, bookmarks, connect, encode, fixture, fixture_with};

const ROOT: ObjectId = ObjectId::ROOT_COMMIT;

/// A local cache and the history written into it.
struct Local {
    _dir: tempfile::TempDir,
    cache: Arc<ObjectCache>,
    written: u32,
}

impl Local {
    fn new() -> Local {
        let dir = tempfile::tempdir().expect("a directory");
        let cache = Arc::new(ObjectCache::init(dir.path()).expect("a cache"));
        Local {
            _dir: dir,
            cache,
            written: 0,
        }
    }

    fn insert(&self, object: &Object<'_>) -> ObjectId {
        let (_, bytes) = encode(object);
        self.cache.insert_local(&bytes, false).expect("inserted")
    }

    /// A commit on `parents` that brings `objects` objects: itself, and with
    /// two or more, a tree of `objects - 2` new files.
    fn commit(&mut self, parents: &[ObjectId], objects: usize) -> ObjectId {
        self.written += 1;
        let change = self.written;
        self.change(parents, objects, change, "a commit")
    }

    /// A commit of the change `change`.
    fn change(
        &mut self,
        parents: &[ObjectId],
        objects: usize,
        change: u32,
        description: &str,
    ) -> ObjectId {
        self.written += 1;
        let names: Vec<(String, ObjectId, u64)> = (0..objects.saturating_sub(2))
            .map(|file| {
                let content = format!("{} {file}", self.written);
                let id = self.insert(&Object::Blob(content.as_bytes()));
                (format!("f{file:04}"), id, content.len() as u64)
            })
            .collect();
        let tree = if names.is_empty() {
            ObjectId::EMPTY_TREE
        } else {
            self.insert(&Object::Tree(Tree {
                entries: names
                    .iter()
                    .map(|(name, id, size)| Entry {
                        name,
                        value: EntryValue::File {
                            id: *id,
                            executable: false,
                            size: *size,
                        },
                        git_mode: None,
                    })
                    .collect(),
            }))
        };
        self.over(parents, tree, change, description)
    }

    /// A commit of `tree`, whatever `tree` is.
    fn over(
        &mut self,
        parents: &[ObjectId],
        tree: ObjectId,
        change: u32,
        description: &str,
    ) -> ObjectId {
        self.written += 1;
        let millis = i64::from(self.written);
        let person = Person {
            name: "A Test",
            email: "test@example.test",
            millis,
            tz_minutes: 0,
        };
        let mut change_id = [0; 16];
        change_id[..4].copy_from_slice(&change.to_le_bytes());
        self.insert(&Object::Commit(Commit {
            parents: parents.to_vec(),
            predecessors: Vec::new(),
            trees: vec![tree],
            labels: Vec::new(),
            change_id,
            description,
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        }))
    }

    /// `commits` commits in a line on `base`; the last one's id.
    fn line(&mut self, base: ObjectId, commits: usize, objects: usize) -> ObjectId {
        (0..commits).fold(base, |tip, _| self.commit(&[tip], objects))
    }

    /// Everything `tip` reaches.
    fn reached(&self, tip: ObjectId) -> Vec<ObjectId> {
        let walk = self
            .cache
            .upload_order(&[tip], Marks::Ignore)
            .expect("walked");
        walk.order.into_iter().map(|object| object.id).collect()
    }
}

/// What a caller keeps, in memory: it survives a push that is cut off.
struct Host {
    cache: Arc<ObjectCache>,
    saved: Mutex<Vec<PushId>>,
    /// Ids handed out before any random one.
    next: Mutex<VecDeque<PushId>>,
    /// Which save fails, from 1, and whether the id is kept first.
    crash: Mutex<Option<(usize, bool)>>,
    saves: AtomicUsize,
    cleared: AtomicUsize,
    /// Marked again as soon as the marks are cleared.
    remarked: Mutex<Vec<ObjectId>>,
}

impl Host {
    fn new(local: &Local) -> Arc<Host> {
        Arc::new(Host {
            cache: Arc::clone(&local.cache),
            saved: Mutex::default(),
            next: Mutex::default(),
            crash: Mutex::default(),
            saves: AtomicUsize::new(0),
            cleared: AtomicUsize::new(0),
            remarked: Mutex::default(),
        })
    }

    fn saved(&self) -> Vec<PushId> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl PushHost for Host {
    fn staging_ids(&self) -> Result<Vec<PushId>, BoxError> {
        Ok(self.saved())
    }

    fn save_staging_id(&self, id: PushId) -> Result<(), BoxError> {
        let save = self.saves.fetch_add(1, Ordering::SeqCst) + 1;
        let crash = *self.crash.lock().unwrap_or_else(PoisonError::into_inner);
        let crashes = crash.is_some_and(|(at, _)| at == save);
        if !crashes || crash.is_some_and(|(_, kept)| kept) {
            self.saved
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(id);
        }
        if crashes {
            return Err("the process died".into());
        }
        Ok(())
    }

    fn forget_staging_ids(&self, ids: &[PushId]) -> Result<(), BoxError> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id| !ids.contains(id));
        Ok(())
    }

    fn clear_marks(&self) -> Result<(), BoxError> {
        self.cleared.fetch_add(1, Ordering::SeqCst);
        self.cache.clear_on_store()?;
        let remarked = self.remarked.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(self.cache.mark_on_store(&remarked)?)
    }

    fn new_staging_id(&self) -> PushId {
        self.next
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| PushId(rand::random()))
    }
}

fn to(name: &str, expected: Option<ObjectId>, new: ObjectId) -> Push {
    Push {
        key: RefKey::Bookmark(name.to_owned()),
        expected,
        new,
        force: false,
        description: "push".to_owned(),
        agent: String::new(),
    }
}

async fn push(
    fixture: &Fixture,
    local: &Local,
    host: &Host,
    push: &Push,
) -> Result<Pushed, PushError> {
    fixture.repository.push(&local.cache, host, push).await
}

fn start(
    fixture: &Fixture,
    local: &Local,
    host: &Arc<Host>,
    push: &Push,
) -> JoinHandle<Result<Pushed, PushError>> {
    let repository = fixture.repository.clone();
    let (cache, host, push) = (Arc::clone(&local.cache), Arc::clone(host), push.clone());
    tokio::spawn(async move { repository.push(&cache, host.as_ref(), &push).await })
}

/// The fixture's repository, opened by another client.
async fn another(fixture: &Fixture) -> Repository {
    let endpoint = fixture.memory.endpoint();
    connect(&endpoint.url, &endpoint.pin)
        .await
        .repository(
            fixture.repository.id(),
            Arc::new(MemoryPositions::default()),
        )
        .await
        .expect("opened")
}

/// Runs `push` until the store gets its `nth` call, having run that call
/// when `run` is set, and kills it there.
async fn cut_at(
    fixture: &Fixture,
    local: &Local,
    host: &Arc<Host>,
    push: &Push,
    nth: usize,
    run: bool,
) {
    let stalled = fixture.memory.stall_call(nth, run);
    let mut running = start(fixture, local, host, push);
    tokio::select! {
        reached = stalled => reached.expect("the store got the call"),
        done = &mut running => panic!("the push ended before call {nth}: {done:?}"),
    }
    running.abort();
    assert!(running.await.is_err_and(|error| error.is_cancelled()));
}

/// The methods of the calls made since `before` calls had been.
fn calls_since(memory: &MemoryStore, before: usize) -> Vec<String> {
    memory.calls().split_off(before)
}

fn count(calls: &[String], method: &str) -> usize {
    calls.iter().filter(|call| *call == method).count()
}

/// Every ref change the store has recorded, as (name, old, new).
async fn changes(repository: &Repository) -> Vec<(String, String, String)> {
    let operations = repository.list_store_operations(0).await.expect("the log");
    operations
        .into_iter()
        .flat_map(|operation| operation.ref_changes)
        .map(|change| {
            let name = match change.r#ref.and_then(|r| r.name) {
                Some(v1::r#ref::Name::Bookmark(name) | v1::r#ref::Name::ChangeId(name)) => name,
                None => String::new(),
            };
            (name, change.old_commit_id, change.new_commit_id)
        })
        .collect()
}

/// How many operations moved the ref: one may also name a ref it leaves
/// where it is.
async fn moves_of(repository: &Repository, name: &str) -> usize {
    let changes = changes(repository).await;
    let moved = changes
        .iter()
        .filter(|(changed, old, new)| changed == name && old != new);
    moved.count()
}

async fn staging_names(repository: &Repository) -> BTreeSet<String> {
    changes(repository)
        .await
        .into_iter()
        .map(|change| change.0)
        .filter(|name| name.starts_with("reef/push/"))
        .collect()
}

/// The one operation that moved `main` also deleted every staging bookmark.
async fn assert_one_last_call(repository: &Repository) {
    let operations = repository.list_store_operations(0).await.expect("the log");
    let last = operations.last().expect("an operation");
    let deleted: BTreeSet<String> = last
        .ref_changes
        .iter()
        .filter(|change| change.new_commit_id.is_empty())
        .filter_map(|change| match change.r#ref.clone()?.name? {
            v1::r#ref::Name::Bookmark(name) => Some(name),
            v1::r#ref::Name::ChangeId(_) => None,
        })
        .collect();
    assert_eq!(deleted, staging_names(repository).await);
    assert_eq!(moves_of(repository, "main").await, 1);
    assert_eq!(last.ref_changes.len(), deleted.len() + 1, "and moved main");
}

async fn complete(repository: &Repository, ids: &[ObjectId]) -> bool {
    let states = repository.check_objects(ids).await.expect("checked");
    states.iter().all(|state| *state == ObjectState::Complete)
}

/// The state a push of `tip` to a new `main` leaves, however it got there.
async fn assert_pushed(fixture: &Fixture, local: &Local, host: &Host, tip: ObjectId) {
    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), tip)],
        "no reef/push/ bookmark is left"
    );
    assert_eq!(moves_of(&fixture.repository, "main").await, 1);
    assert!(complete(&fixture.repository, &local.reached(tip)).await);
    assert_eq!(host.saved(), []);
}

fn quota(objects: usize, batch: usize) -> MemoryStoreBuilder {
    MemoryStore::builder()
        .unreferenced_object_quota(objects)
        .max_batch_entries(batch)
}

async fn assert_interrupted_push_resumes(
    store: fn() -> MemoryStoreBuilder,
    local: &Local,
    tip: ObjectId,
) {
    let request = to("main", None, tip);
    let calls = {
        let fixture = fixture_with(store()).await;
        let before = fixture.memory.calls().len();
        let host = Host::new(local);
        push(&fixture, local, &host, &request)
            .await
            .expect("pushed");
        assert_pushed(&fixture, local, &host, tip).await;
        // The calls of the push itself, not of the assertions.
        let calls = calls_since(&fixture.memory, before);
        let end = calls.iter().rposition(|call| call == "UpdateRefs");
        calls[..=end.expect("a ref was moved")].to_vec()
    };
    let cut: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| matches!(&***call, "CheckObjects" | "PutObjects" | "UpdateRefs"))
        .map(|(index, _)| index + 1)
        .collect();
    assert!(count(&calls, "PutObjects") >= 4, "{calls:?}");
    for nth in cut {
        for run in [false, true] {
            let fixture = fixture_with(store()).await;
            let host = Host::new(local);
            cut_at(&fixture, local, &host, &request, nth, run).await;
            push(&fixture, local, &host, &request)
                .await
                .unwrap_or_else(|error| {
                    panic!("cut at {} {nth}, run {run}: {error}", calls[nth - 1])
                });
            assert_pushed(&fixture, local, &host, tip).await;
            fixture.memory.shutdown().await;
        }
    }
}

/// Three commits, the middle one too large to send whole.
fn with_a_large_commit() -> (Local, ObjectId) {
    let mut local = Local::new();
    let first = local.commit(&[ROOT], 8);
    let large = local.change(&[first], 8, 1000, &"x".repeat(5 << 19));
    let tip = local.commit(&[large], 8);
    (local, tip)
}

#[tokio::test(start_paused = true)]
async fn a_push_interrupted_at_any_call_resumes() {
    let (local, tip) = with_a_large_commit();
    assert_interrupted_push_resumes(MemoryStore::builder, &local, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_staging_push_interrupted_at_any_call_resumes() {
    let (local, tip) = with_a_large_commit();
    assert_interrupted_push_resumes(|| quota(12, 5), &local, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_large_object_cut_mid_upload_resumes_where_it_stopped() {
    let mut local = Local::new();
    let large = "x".repeat(5 << 19);
    let first = local.change(&[ROOT], 1, 1, &large);
    let tip = local.change(&[first], 1, 2, &large);
    let request = to("main", None, tip);
    // Each is a probe and three parts.
    let calls = {
        let fixture = fixture().await;
        let before = fixture.memory.calls().len();
        let host = Host::new(&local);
        push(&fixture, &local, &host, &request)
            .await
            .expect("pushed");
        calls_since(&fixture.memory, before)
    };
    assert_eq!(count(&calls, "PutObjects"), 8);
    let puts: Vec<usize> = (0..calls.len())
        .filter(|&index| calls[index] == "PutObjects")
        .map(|index| index + 1)
        .collect();

    // Cut at the second object's second part.
    let fixture = fixture().await;
    let host = Host::new(&local);
    cut_at(&fixture, &local, &host, &request, puts[6], false).await;
    let before = fixture.memory.calls().len();
    push(&fixture, &local, &host, &request)
        .await
        .expect("resumed");

    let resumed = calls_since(&fixture.memory, before);
    assert_eq!(
        count(&resumed, "PutObjects"),
        3,
        "a probe and the two parts left"
    );
    assert_pushed(&fixture, &local, &host, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_push_larger_than_the_quota_lands_in_steps() {
    let fixture = fixture_with(quota(100, 25)).await;
    let mut local = Local::new();
    let tip = local.line(ROOT, 100, 10);
    assert_eq!(local.reached(tip).len(), 1000);
    let host = Host::new(&local);

    let pushed = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed");

    assert_eq!(pushed.epoch, 1);
    assert_eq!(pushed.reached, local.reached(tip));
    assert_eq!(staging_names(&fixture.repository).await.len(), 1);
    assert_one_last_call(&fixture.repository).await;
    assert_pushed(&fixture, &local, &host, tip).await;
    // A push marks nothing: that is its caller's, from what it was told.
    assert_eq!(
        local
            .cache
            .upload_order(&[tip], Marks::Trust)
            .expect("walked")
            .order
            .len(),
        1000
    );
}

#[tokio::test(start_paused = true)]
async fn a_commit_larger_than_the_quota_is_refused_with_a_remedy() {
    let fixture = fixture_with(quota(100, 25)).await;
    let mut local = Local::new();
    let base = local.line(ROOT, 2, 10);
    let tip = local.commit(&[base], 202);
    let host = Host::new(&local);

    let error = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect_err("over the quota");

    let PushError::Quota {
        limit,
        commit,
        objects,
        bytes,
    } = &error
    else {
        panic!("{error}");
    };
    assert_eq!(
        (limit.as_str(), *commit, *objects),
        ("unanchored_objects", tip, 202)
    );
    assert!(*bytes > 200, "{bytes}");
    let message = error.to_string();
    for part in [tip.hex().as_str(), "202 objects", "reef-store quota set"] {
        assert!(message.contains(part), "{message}");
    }
    let at = bookmarks(&fixture.repository).await;
    assert!(at.iter().all(|(name, _)| name != "main"), "{at:?}");
}

/// Two branches from a line, merged, and more on the merge.
fn with_merges() -> (Local, ObjectId) {
    let mut local = Local::new();
    let base = local.line(ROOT, 10, 10);
    let left = local.line(base, 9, 10);
    let right = local.line(base, 9, 10);
    let merge = local.commit(&[left, right], 10);
    let tip = local.line(merge, 3, 10);
    (local, tip)
}

#[tokio::test(start_paused = true)]
async fn a_push_with_merges_larger_than_the_quota_lands() {
    let fixture = fixture_with(quota(100, 10)).await;
    let (local, tip) = with_merges();
    let host = Host::new(&local);

    push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed");

    let lines = staging_names(&fixture.repository).await;
    assert!(lines.len() >= 2, "one bookmark a line: {lines:?}");
    assert_one_last_call(&fixture.repository).await;
    assert_pushed(&fixture, &local, &host, tip).await;
}

/// The design check's histories: 20 to 60 commits, straight or with a second
/// parent in three of ten, each commit alone within the quota.
#[tokio::test(start_paused = true)]
async fn no_random_history_under_a_quota_gets_stuck() {
    let mut random = ChaCha8Rng::seed_from_u64(7);
    for history in 0..24 {
        let merges = if history < 8 { 0.0 } else { 0.3 };
        let mut local = Local::new();
        let commits = random.random_range(20..=60);
        let mut made: Vec<ObjectId> = Vec::new();
        let mut parented = HashSet::new();
        for n in 0..commits {
            let parents = if n == 0 {
                BTreeSet::from([ROOT])
            } else if merges == 0.0 {
                BTreeSet::from([made[n - 1]])
            } else {
                let count = if random.random_bool(merges) { 2 } else { 1 };
                (0..count)
                    .map(|_| made[random.random_range(n.saturating_sub(8)..n)])
                    .collect()
            };
            parented.extend(parents.iter().copied());
            let parents: Vec<ObjectId> = parents.into_iter().collect();
            made.push(local.commit(&parents, random.random_range(1..=20)));
        }
        let heads: Vec<ObjectId> = made
            .into_iter()
            .filter(|commit| !parented.contains(commit))
            .collect();
        let tip = local.commit(&heads, random.random_range(1..=20));
        let fixture = fixture_with(quota(40, 5)).await;
        let host = Host::new(&local);

        push(&fixture, &local, &host, &to("main", None, tip))
            .await
            .unwrap_or_else(|error| panic!("history {history}, merges {merges}: {error}"));

        assert_pushed(&fixture, &local, &host, tip).await;
        fixture.memory.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_crash_at_each_saved_id_leaves_nothing_unnamed() {
    let (local, tip) = with_merges();
    let request = to("main", None, tip);
    let saves = {
        let fixture = fixture_with(quota(100, 10)).await;
        let host = Host::new(&local);
        push(&fixture, &local, &host, &request)
            .await
            .expect("pushed");
        host.saves.load(Ordering::SeqCst)
    };
    assert!(saves >= 2, "{saves}");
    for save in 1..=saves {
        for kept in [false, true] {
            let fixture = fixture_with(quota(100, 10)).await;
            let host = Host::new(&local);
            *host.crash.lock().expect("unpoisoned") = Some((save, kept));
            let error = push(&fixture, &local, &host, &request)
                .await
                .expect_err("died saving");
            assert!(matches!(error, PushError::Host(_)), "{error}");
            // Every bookmark there is was named first.
            for (name, _) in bookmarks(&fixture.repository).await {
                assert!(
                    host.saved().iter().any(|id| id.bookmark() == name),
                    "{name}"
                );
            }
            *host.crash.lock().expect("unpoisoned") = None;

            push(&fixture, &local, &host, &request)
                .await
                .expect("resumed");

            assert_pushed(&fixture, &local, &host, tip).await;
            fixture.memory.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_taken_staging_name_is_left_alone() {
    let fixture = fixture_with(quota(100, 10)).await;
    let mut local = Local::new();
    let theirs = local.commit(&[ROOT], 1);
    let tip = local.line(ROOT, 30, 10);
    let encoding = local.cache.get(&theirs).expect("read").expect("held");
    fixture
        .repository
        .put_objects(&[encoding.to_vec()])
        .await
        .expect("uploaded");
    let taken = PushId(1);
    apply(
        &fixture.repository,
        &[bookmark(&taken.bookmark(), None, Some(theirs))],
    )
    .await;
    let host = Host::new(&local);
    host.next.lock().expect("unpoisoned").push_back(taken);

    push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed");

    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), tip), (taken.bookmark(), theirs)]
    );
    assert_eq!(host.saved(), []);
}

#[tokio::test(start_paused = true)]
async fn an_expired_staging_bookmark_is_recreated() {
    let mut local = Local::new();
    let tip = local.line(ROOT, 40, 10);
    let request = to("main", None, tip);
    let after_first_step = {
        let fixture = fixture_with(quota(100, 10)).await;
        let before = fixture.memory.calls().len();
        let host = Host::new(&local);
        push(&fixture, &local, &host, &request)
            .await
            .expect("pushed");
        let calls = calls_since(&fixture.memory, before);
        let step = calls.iter().position(|call| call == "UpdateRefs");
        step.expect("a staging step") + 2
    };
    let fixture = fixture_with(quota(100, 10)).await;
    let collector = another(&fixture).await;
    let host = Host::new(&local);
    let stalled = fixture.memory.stall_call(after_first_step, false);
    let running = start(&fixture, &local, &host, &request);
    stalled.await.expect("the call after the first step");
    let staged = bookmarks(&collector).await;
    let [(name, at)] = staged.as_slice() else {
        panic!("{staged:?}");
    };
    apply(&collector, &[bookmark(name, Some(*at), None)]).await;

    running.await.expect("joined").expect("pushed");

    let created = changes(&fixture.repository).await;
    let created = created
        .iter()
        .filter(|(changed, old, _)| changed == name && old.is_empty());
    assert_eq!(created.count(), 2, "created, expired and created again");
    assert_pushed(&fixture, &local, &host, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_finished_push_run_again_only_cleans_up() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let tip = local.line(ROOT, 3, 5);
    let request = to("main", None, tip);
    let host = Host::new(&local);
    let first = push(&fixture, &local, &host, &request)
        .await
        .expect("pushed");
    // A staging bookmark that a cut-off run left behind the finished push.
    let left = PushId(7);
    apply(
        &fixture.repository,
        &[bookmark(&left.bookmark(), None, Some(tip))],
    )
    .await;
    host.save_staging_id(left).expect("saved");
    let before = fixture.memory.calls().len();

    let again = push(&fixture, &local, &host, &request)
        .await
        .expect("cleaned");

    let calls = calls_since(&fixture.memory, before);
    assert_eq!(count(&calls, "CheckObjects"), 0, "{calls:?}");
    assert_eq!(count(&calls, "PutObjects"), 0, "{calls:?}");
    assert_eq!(count(&calls, "UpdateRefs"), 1, "{calls:?}");
    assert_eq!(again, first, "the caller still learns what to mark");
    assert_pushed(&fixture, &local, &host, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_push_of_nothing_new_sends_no_object() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let tip = local.line(ROOT, 3, 5);
    let host = Host::new(&local);
    let first = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed");
    local.cache.mark_on_store(&first.reached).expect("marked");
    let changes_before = changes(&fixture.repository).await;
    let before = fixture.memory.calls().len();

    let again = push(&fixture, &local, &host, &to("main", Some(tip), tip))
        .await
        .expect("nothing to do");

    let calls = calls_since(&fixture.memory, before);
    assert_eq!(count(&calls, "CheckObjects"), 0, "{calls:?}");
    assert_eq!(count(&calls, "PutObjects"), 0, "{calls:?}");
    assert_eq!(again.reached, []);
    assert_eq!(changes(&fixture.repository).await, changes_before);
}

#[tokio::test(start_paused = true)]
async fn a_finished_push_never_moves_the_ref_again() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let first = local.commit(&[ROOT], 3);
    let second = local.commit(&[first], 3);
    let host = Host::new(&local);
    push(&fixture, &local, &host, &to("main", None, first))
        .await
        .expect("pushed");
    let request = to("main", Some(first), second);
    push(&fixture, &local, &host, &request)
        .await
        .expect("pushed");
    // Run again, and another writer reverts before the last call arrives.
    let other = another(&fixture).await;
    // ListRefs, GetRepository, UpdateRefs.
    let stalled = fixture.memory.stall_call(3, false);
    let running = start(&fixture, &local, &host, &request);
    stalled.await.expect("the last call");
    apply(&other, &[bookmark("main", Some(second), Some(first))]).await;

    let error = running.await.expect("joined").expect_err("reverted");

    assert!(
        matches!(error, PushError::Store(SyncError::RefMoved { .. })),
        "{error}"
    );
    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), first)]
    );
}

#[tokio::test(start_paused = true)]
async fn two_writers_racing_one_bookmark_lose_nothing() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let base = local.commit(&[ROOT], 3);
    let ours = local.commit(&[base], 3);
    let theirs = local.commit(&[base], 3);
    let host = Host::new(&local);
    push(&fixture, &local, &host, &to("main", None, base))
        .await
        .expect("pushed");
    let request = to("main", Some(base), ours);

    // The other writer moves the ref while our objects are on their way.
    // ListRefs, CheckObjects, PutObjects.
    let stalled = fixture.memory.stall_call(3, true);
    let running = start(&fixture, &local, &host, &request);
    stalled.await.expect("the objects");
    push(
        &fixture,
        &local,
        &Host::new(&local),
        &to("main", Some(base), theirs),
    )
    .await
    .expect("they pushed");
    let error = running.await.expect("joined").expect_err("moved under us");
    assert!(
        matches!(error, PushError::Store(SyncError::RefMoved { .. })),
        "{error}"
    );

    // And one that had moved before the push sends nothing at all.
    let before = fixture.memory.calls().len();
    let error = push(&fixture, &local, &host, &request)
        .await
        .expect_err("moved already");
    assert!(
        matches!(error, PushError::Store(SyncError::RefMoved { .. })),
        "{error}"
    );
    assert_eq!(calls_since(&fixture.memory, before), ["ListRefs"]);
    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), theirs)]
    );
}

#[tokio::test(start_paused = true)]
async fn two_pushes_of_different_refs_that_share_objects_both_land() {
    let fixture = fixture_with(MemoryStore::builder().max_batch_entries(5)).await;
    let mut local = Local::new();
    let base = local.line(ROOT, 10, 8);
    let left = local.line(base, 2, 8);
    let right = local.line(base, 2, 8);
    let (main_host, topic_host) = (Host::new(&local), Host::new(&local));

    let main = start(&fixture, &local, &main_host, &to("main", None, left));
    let topic = start(&fixture, &local, &topic_host, &to("topic", None, right));

    main.await.expect("joined").expect("main");
    topic.await.expect("joined").expect("topic");
    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), left), ("topic".to_owned(), right)]
    );
    assert!(complete(&fixture.repository, &local.reached(right)).await);
}

#[tokio::test(start_paused = true)]
async fn an_absent_object_stops_the_push() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let (absent, _) = encode(&Object::Blob(b"never written"));
    let tree = local.insert(&Object::Tree(Tree {
        entries: vec![Entry {
            name: "lost",
            value: EntryValue::File {
                id: absent,
                executable: false,
                size: 13,
            },
            git_mode: None,
        }],
    }));
    let tip = local.over(&[ROOT], tree, 1, "a commit");
    let host = Host::new(&local);

    let error = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect_err("a file is not here");

    let PushError::Cache(CacheError::Absent { id, referrer }) = error else {
        panic!("{error}");
    };
    assert_eq!((id, referrer), (absent, Some(tree)));
    assert_eq!(bookmarks(&fixture.repository).await, []);
}

/// A first commit of eight objects, marked, and five commits on it.
fn on_a_marked_commit() -> (Local, ObjectId, ObjectId) {
    let mut local = Local::new();
    let first = local.commit(&[ROOT], 8);
    let tip = local.line(first, 5, 8);
    local
        .cache
        .mark_on_store(&local.reached(first))
        .expect("marked");
    (local, first, tip)
}

/// Where the first `PutObjects` is among `calls`.
fn first_upload(calls: &[String]) -> usize {
    let found = calls.iter().position(|call| call == "PutObjects");
    found.expect("an upload")
}

/// The push of a commit whose parent the store does not hold complete.
async fn assert_wrong_mark_is_found_first(store: MemoryStoreBuilder, held_alone: bool) {
    let fixture = fixture_with(store).await;
    let (local, first, tip) = on_a_marked_commit();
    if held_alone {
        // The commit without its tree: present, and not complete.
        let encoding = local.cache.get(&first).expect("read").expect("held");
        fixture
            .repository
            .put_objects(&[encoding.to_vec()])
            .await
            .expect("uploaded");
    }
    let host = Host::new(&local);
    let before = fixture.memory.calls().len();

    let pushed = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed once the marks were cleared");

    let calls = calls_since(&fixture.memory, before);
    assert_eq!(
        calls[..first_upload(&calls)],
        ["ListRefs", "CheckObjects", "CheckObjects"],
        "the mark, then everything, before any upload"
    );
    assert_eq!(host.cleared.load(Ordering::SeqCst), 1);
    assert_eq!(pushed.reached, local.reached(tip));
    let stat = local.cache.stat(&first).expect("read").expect("held");
    assert!(!stat.on_store, "a COMPLETE answer sets no mark either");
    assert_pushed(&fixture, &local, &host, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_mark_the_store_disproves_is_cleared_before_anything_is_sent() {
    assert_wrong_mark_is_found_first(MemoryStore::builder(), false).await;
}

#[tokio::test(start_paused = true)]
async fn a_wrong_mark_under_a_quota_does_not_wedge_the_push() {
    assert_wrong_mark_is_found_first(quota(20, 4), false).await;
    assert_wrong_mark_is_found_first(quota(20, 4), true).await;
}

#[tokio::test(start_paused = true)]
async fn every_marked_neighbour_is_asked_about_in_batches() {
    let fixture = fixture_with(MemoryStore::builder().max_batch_entries(5)).await;
    let mut local = Local::new();
    let file = |local: &Local, name: String, content: &str| {
        let id = local.insert(&Object::Blob(content.as_bytes()));
        (name, id, content.len() as u64)
    };
    let mut files: Vec<(String, ObjectId, u64)> = (0..28)
        .map(|n| file(&local, format!("f{n:02}"), &format!("kept {n}")))
        .collect();
    let tree = |local: &Local, files: &[(String, ObjectId, u64)]| {
        local.insert(&Object::Tree(Tree {
            entries: files
                .iter()
                .map(|(name, id, size)| Entry {
                    name,
                    value: EntryValue::File {
                        id: *id,
                        executable: false,
                        size: *size,
                    },
                    git_mode: None,
                })
                .collect(),
        }))
    };
    let root = tree(&local, &files);
    let first = local.over(&[ROOT], root, 1, "the first");
    let host = Host::new(&local);
    let held = push(&fixture, &local, &host, &to("main", None, first))
        .await
        .expect("pushed");
    local.cache.mark_on_store(&held.reached).expect("marked");
    // The store never had this one, and it is the last neighbour walked: with
    // the parent and the 28 files kept, it falls in the sixth batch of five.
    let never_sent = file(&local, "z".to_owned(), "never sent");
    local
        .cache
        .mark_on_store(&[never_sent.1])
        .expect("marked wrongly");
    files.push(never_sent);
    let root = tree(&local, &files);
    let tip = local.over(&[first], root, 2, "the second");
    let before = fixture.memory.calls().len();

    push(&fixture, &local, &host, &to("main", Some(first), tip))
        .await
        .expect("pushed");

    let calls = calls_since(&fixture.memory, before);
    assert_eq!(
        count(&calls[..first_upload(&calls)], "CheckObjects"),
        6 + 1,
        "six batches of neighbours, then everything: {calls:?}"
    );
    assert_eq!(host.cleared.load(Ordering::SeqCst), 1);
    assert!(complete(&fixture.repository, &local.reached(tip)).await);
}

#[tokio::test(start_paused = true)]
async fn the_second_walk_ignores_a_mark_set_since_the_clear() {
    let fixture = fixture().await;
    let (local, first, tip) = on_a_marked_commit();
    let host = Host::new(&local);
    *host.remarked.lock().expect("unpoisoned") = local.reached(first);

    push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("pushed");

    assert_eq!(host.cleared.load(Ordering::SeqCst), 1);
    assert_pushed(&fixture, &local, &host, tip).await;
}

/// Past the store's retention, and collected: what no ref reaches is gone.
fn expire_uploads(memory: &MemoryStore) {
    memory.advance_clock(Duration::from_hours(25));
    memory.collect();
}

/// Starts a push on a marked commit that the store holds when asked, and
/// collects it before the first upload arrives.
async fn push_as_a_marked_object_goes(
    fixture: &Fixture,
    local: &Local,
    host: &Arc<Host>,
    first: ObjectId,
    tip: ObjectId,
) -> Result<Pushed, PushError> {
    let held: Vec<Vec<u8>> = local
        .reached(first)
        .iter()
        .map(|id| local.cache.get(id).expect("read").expect("held").to_vec())
        .collect();
    fixture
        .repository
        .put_objects(&held)
        .await
        .expect("uploaded");
    // ListRefs, CheckObjects of the mark, CheckObjects, PutObjects.
    let stalled = fixture.memory.stall_call(4, false);
    let running = start(fixture, local, host, &to("main", None, tip));
    stalled.await.expect("the first upload");
    expire_uploads(&fixture.memory);
    running.await.expect("joined")
}

#[tokio::test(start_paused = true)]
async fn an_object_gone_after_its_check_is_repaired_when_the_ref_is_refused() {
    let fixture = fixture().await;
    let (local, first, tip) = on_a_marked_commit();
    let host = Host::new(&local);
    let before = fixture.memory.calls().len();

    push_as_a_marked_object_goes(&fixture, &local, &host, first, tip)
        .await
        .expect("sent again");

    let calls = calls_since(&fixture.memory, before);
    assert_eq!(count(&calls, "UpdateRefs"), 2, "refused, then applied");
    assert_eq!(host.cleared.load(Ordering::SeqCst), 1);
    assert_pushed(&fixture, &local, &host, tip).await;
}

/// The known limit: with the quota full of what the lost object keeps from
/// being staged, only a larger quota or the store's collector ends it.
#[tokio::test(start_paused = true)]
async fn an_object_gone_after_its_check_can_leave_a_quota_full_until_collection() {
    let fixture = fixture_with(quota(20, 4)).await;
    let (local, first, tip) = on_a_marked_commit();
    let host = Host::new(&local);
    let request = to("main", None, tip);

    let error = push_as_a_marked_object_goes(&fixture, &local, &host, first, tip)
        .await
        .expect_err("no room to repair");
    assert!(matches!(error, PushError::Quota { .. }), "{error}");
    let again = push(&fixture, &local, &host, &request)
        .await
        .expect_err("still no room");
    assert!(matches!(again, PushError::Quota { .. }), "{again}");

    expire_uploads(&fixture.memory);
    push(&fixture, &local, &host, &request)
        .await
        .expect("room again");

    assert_pushed(&fixture, &local, &host, tip).await;
}

#[tokio::test(start_paused = true)]
async fn a_store_that_still_lacks_objects_is_not_tried_a_third_time() {
    let mut local = Local::new();
    let tip = local.commit(&[ROOT], 3);
    let lacked = local.reached(tip)[0];
    let updates = Arc::new(AtomicUsize::new(0));
    let asked = Arc::clone(&updates);
    let fake = Fake::start(Script {
        list_refs: Box::new(|_| {
            ok(v1::ListRefsResponse {
                head_sequence: 1,
                epoch: 1,
                ..v1::ListRefsResponse::default()
            })
        }),
        // The store claims to have everything, and then has not.
        check_objects: Box::new(|request| {
            ok(v1::CheckObjectsResponse {
                states: vec![v1::ObjectState::Complete.into(); request.ids.len()],
                retained_until: None,
            })
        }),
        update_refs: Box::new(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            fail(reef_store_core::errors::objects_missing(&[lacked], &[]))
        }),
        ..Script::default()
    })
    .await;
    crate::support::ticker();
    let repository = connect(&fake.url, &fake.pin)
        .await
        .repository(fake::REPOSITORY, Arc::new(MemoryPositions::default()))
        .await
        .expect("opened");
    let host = Host::new(&local);

    let error = repository
        .push(&local.cache, host.as_ref(), &to("main", None, tip))
        .await
        .expect_err("still missing");

    assert!(
        matches!(&error, PushError::ObjectsMissing { missing, .. } if missing == &[lacked]),
        "{error}"
    );
    assert!(error.to_string().contains(&lacked.hex()), "{error}");
    assert_eq!(updates.load(Ordering::SeqCst), 2);
    assert_eq!(host.cleared.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn an_object_of_the_wrong_kind_is_not_sent_again() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let blob = local.insert(&Object::Blob(b"not a tree"));
    let tip = local.over(&[ROOT], blob, 1, "a commit");
    let host = Host::new(&local);

    let error = push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect_err("refused");

    assert!(
        matches!(&error, PushError::ObjectsMissing { invalid, .. } if !invalid.is_empty()),
        "{error}"
    );
    assert_eq!(host.cleared.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_bookmark_moves_only_forward_or_to_a_rewrite_unless_forced() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let base = local.commit(&[ROOT], 1);
    let tip = local.change(&[base], 1, 100, "a change");
    let rewrite = local.change(&[base], 1, 100, "the change, amended");
    let other = local.commit(&[base], 1);
    let host = Host::new(&local);
    push(&fixture, &local, &host, &to("main", None, tip))
        .await
        .expect("created");

    for refused in [other, base] {
        let before = fixture.memory.calls().len();
        let error = push(&fixture, &local, &host, &to("main", Some(tip), refused))
            .await
            .expect_err("sideways or backwards");
        assert!(matches!(error, PushError::NotFastForward { .. }), "{error}");
        assert_eq!(calls_since(&fixture.memory, before), ["ListRefs"]);
    }

    push(&fixture, &local, &host, &to("main", Some(tip), rewrite))
        .await
        .expect("a rewrite of the same change");
    let forced = Push {
        force: true,
        ..to("main", Some(rewrite), other)
    };
    push(&fixture, &local, &host, &forced)
        .await
        .expect("forced");
    assert_eq!(
        bookmarks(&fixture.repository).await,
        [("main".to_owned(), other)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_change_ref_is_pushed_as_a_bookmark_is() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let tip = local.change(&[ROOT], 3, 5, "a change");
    let amended = local.change(&[ROOT], 3, 5, "amended");
    let host = Host::new(&local);
    let change_ref = |expected, new| Push {
        key: RefKey::ChangeId(format!("05{}", "0".repeat(30))),
        ..to("", expected, new)
    };

    push(&fixture, &local, &host, &change_ref(None, tip))
        .await
        .expect("created");
    push(&fixture, &local, &host, &change_ref(Some(tip), amended))
        .await
        .expect("rewritten");

    let listed = fixture
        .repository
        .list_refs(&[], &[])
        .await
        .expect("listed");
    assert_eq!(listed.refs[0].commit, amended);
}

#[tokio::test(start_paused = true)]
async fn a_staging_name_is_not_a_bookmark_to_push() {
    let fixture = fixture().await;
    let mut local = Local::new();
    let tip = local.commit(&[ROOT], 1);
    let host = Host::new(&local);
    let before = fixture.memory.calls().len();

    let error = push(&fixture, &local, &host, &to("reef/push/mine", None, tip))
        .await
        .expect_err("reserved");

    assert!(matches!(error, PushError::ReservedName(_)), "{error}");
    assert_eq!(calls_since(&fixture.memory, before), [""; 0]);
}
