//! Tests 3, 4 and 5 of R4.03 PR 5: GC's concurrent writes, partial walks and atomic compaction
//! (ADR 0128 decision 10).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use common::{ChildProcess, TreeEntry, blob, pseudo_random, tree};
use reef_pack::ObjectCache;
use reef_pack::testing::{self, CrashPoint, HookPoint};

/// `testing::set_now_ms` and `testing::set_handler` are process-wide; under plain `cargo test`
/// the tests in this binary run on threads of one process, so they take turns here.
static TEST_STATE: Mutex<()> = Mutex::new(());

struct Serial {
    _guard: MutexGuard<'static, ()>,
}

impl Drop for Serial {
    fn drop(&mut self) {
        testing::set_handler(None);
        testing::set_now_ms(None);
    }
}

fn serial() -> Serial {
    Serial {
        _guard: TEST_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    }
}

fn fresh_cache() -> (tempfile::TempDir, Arc<ObjectCache>) {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(ObjectCache::init(dir.path()).unwrap());
    (dir, cache)
}

#[test]
fn concurrent_inserts_and_refreshes_survive() {
    let _serial = serial();
    // A: an object written again during the walk survives the deletion by its new added_at.
    {
        let (dir, cache) = fresh_cache();
        let (head_id, head) = blob(b"head");
        let (x_id, x) = blob(b"x");
        let (y_id, y) = blob(b"y");
        testing::set_now_ms(Some(1_000));
        for encoding in [&head, &x, &y] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
        let handled = Arc::new(AtomicBool::new(false));
        let cache_hook = Arc::clone(&cache);
        let x_hook = x.clone();
        let flag = Arc::clone(&handled);
        testing::set_handler(Some(Box::new(move |point| {
            if point == HookPoint::GcAfterMark && !flag.swap(true, Ordering::SeqCst) {
                testing::set_now_ms(Some(2_000));
                cache_hook.insert(&x_hook, false).unwrap();
                cache_hook.flush().unwrap();
            }
        })));
        let stats = cache.gc(&[head_id], 1_000).unwrap();
        assert!(!stats.partial);
        testing::set_handler(None);
        assert_eq!(cache.get(&x_id).unwrap().as_deref(), Some(x.as_slice()));
        assert_eq!(cache.stat(&x_id).unwrap().unwrap().added_at_ms, 2_000);
        assert!(cache.get(&y_id).unwrap().is_none());
        assert!(handled.load(Ordering::SeqCst));
        drop(dir);
    }

    // B: the added_at re-check inside the delete transaction keeps a row refreshed after the
    // candidate snapshot.
    {
        let (dir, cache) = fresh_cache();
        let (head_id, head) = blob(b"head");
        let (x_id, x) = blob(b"x");
        let (y_id, y) = blob(b"y");
        testing::set_now_ms(Some(1_000));
        for encoding in [&head, &x, &y] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
        let handled = Arc::new(AtomicBool::new(false));
        let cache_hook = Arc::clone(&cache);
        let x_hook = x.clone();
        let flag = Arc::clone(&handled);
        testing::set_handler(Some(Box::new(move |point| {
            if point == HookPoint::GcBeforeDelete && !flag.swap(true, Ordering::SeqCst) {
                testing::set_now_ms(Some(2_000));
                cache_hook.insert(&x_hook, false).unwrap();
                cache_hook.flush().unwrap();
            }
        })));
        cache.gc(&[head_id], 1_000).unwrap();
        testing::set_handler(None);
        assert_eq!(cache.get(&x_id).unwrap().as_deref(), Some(x.as_slice()));
        assert_eq!(cache.stat(&x_id).unwrap().unwrap().added_at_ms, 2_000);
        assert!(cache.get(&y_id).unwrap().is_none());
        assert!(handled.load(Ordering::SeqCst));
        drop(dir);
    }

    // C: a refresh queued while GC removes its row appends and re-inserts it on flush.
    {
        let (dir, cache) = fresh_cache();
        let (head_id, head) = blob(b"head");
        let (y_id, y) = blob(b"y");
        testing::set_now_ms(Some(1_000));
        for encoding in [&head, &y] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
        let handled = Arc::new(AtomicBool::new(false));
        let cache_hook = Arc::clone(&cache);
        let y_hook = y.clone();
        let flag = Arc::clone(&handled);
        testing::set_handler(Some(Box::new(move |point| {
            if point == HookPoint::GcAfterMark && !flag.swap(true, Ordering::SeqCst) {
                // Queue a refresh only; its row is still the one GC is about to delete.
                cache_hook.insert(&y_hook, false).unwrap();
            }
        })));
        cache.gc(&[head_id], 1_000).unwrap();
        testing::set_handler(None);
        assert!(handled.load(Ordering::SeqCst));
        assert!(
            !common::object_rows(dir.path())
                .iter()
                .any(|row| row.0 == y_id.as_bytes().as_slice()),
            "GC should have removed the old row before the flush"
        );
        testing::set_now_ms(Some(2_000));
        cache.flush().unwrap();
        assert_eq!(cache.get(&y_id).unwrap().as_deref(), Some(y.as_slice()));
        let stat = cache.stat(&y_id).unwrap().unwrap();
        assert_eq!(stat.added_at_ms, 2_000);
        common::assert_index_sound(&cache, dir.path());
        drop(dir);
    }
    testing::set_now_ms(None);
}

#[test]
fn a_partial_walk_deletes_no_local_only_row() {
    let _serial = serial();
    let (dir, cache) = fresh_cache();
    testing::set_now_ms(Some(1_000));
    let (local_id, local) = blob(b"local only");
    let (missing_id, _missing) = blob(b"missing");
    let (tree_id, tree_encoding) = tree(&[
        TreeEntry::File {
            name: "a".to_owned(),
            id: local_id,
            executable: false,
            size: 10,
        },
        TreeEntry::File {
            name: "b".to_owned(),
            id: missing_id,
            executable: false,
            size: 7,
        },
    ]);
    let (unmarked_local_id, unmarked_local) = blob(b"unmarked local only");
    let (on_store_id, on_store) = blob(b"on store");
    cache.insert(&local, false).unwrap();
    cache.insert(&tree_encoding, false).unwrap();
    cache.insert(&unmarked_local, false).unwrap();
    cache.insert(&on_store, true).unwrap();
    cache.flush().unwrap();

    let stats = cache.gc(&[tree_id], 1_000).unwrap();
    testing::set_now_ms(None);
    assert!(stats.partial, "the missing file makes the walk partial");
    assert_eq!(stats.marked, 2, "the tree and its one present file");
    assert_eq!(stats.deleted, 1, "only the unmarked on_store row");
    assert!(cache.get(&local_id).unwrap().is_some());
    assert!(cache.get(&unmarked_local_id).unwrap().is_some());
    assert!(cache.get(&on_store_id).unwrap().is_none());
    assert!(cache.get(&missing_id).unwrap().is_none());
    assert!(cache.file_size(&unmarked_local_id).unwrap().is_some());
    assert!(cache.file_size(&on_store_id).unwrap().is_none());
    assert_eq!(
        cache.get(&unmarked_local_id).unwrap().as_deref(),
        Some(unmarked_local.as_slice())
    );
    common::assert_index_sound(&cache, dir.path());
}

#[test]
fn gc_same_instance_refresh_and_tree() {
    let _serial = serial();
    let (dir, cache) = fresh_cache();
    let (head, eh) = blob(b"head");
    let (x, ex) = blob(b"x content");
    testing::set_now_ms(Some(1_000));
    cache.insert(&eh, false).unwrap();
    cache.insert(&ex, false).unwrap();
    cache.flush().unwrap();
    let c2 = Arc::clone(&cache);
    let ex2 = ex.clone();
    let tree_id = Arc::new(Mutex::new(None));
    let t2 = Arc::clone(&tree_id);
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::GcAfterMark && t2.lock().unwrap().is_none() {
            testing::set_now_ms(Some(2_000));
            c2.insert(&ex2, false).unwrap();
            let (tid, encoding) = tree(&[TreeEntry::File {
                name: "x".to_owned(),
                id: reef_objects::ObjectId::of(&ex2),
                executable: false,
                size: 9,
            }]);
            c2.insert_local(&encoding, false).unwrap();
            *t2.lock().unwrap() = Some(tid);
        }
    })));
    let stats = cache.gc(&[head], 1_000).unwrap();
    testing::set_handler(None);
    assert!(stats.deleted >= 1);
    assert_eq!(
        cache.get(&x).unwrap().as_deref(),
        Some(ex.as_slice()),
        "x is unreadable before the flush"
    );
    assert_eq!(cache.file_size(&x).unwrap(), Some(9));
    cache.flush().unwrap();
    assert_eq!(
        cache.get(&x).unwrap().as_deref(),
        Some(ex.as_slice()),
        "x is lost after the flush"
    );
    let tid = tree_id.lock().unwrap().unwrap();
    assert!(cache.get(&tid).unwrap().is_some());
    drop(dir);
}

#[test]
fn gc_other_instance_refresh() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (head, eh) = blob(b"head2");
    let (x, ex) = blob(b"x2 content");
    testing::set_now_ms(Some(1_000));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&eh, false).unwrap();
        cache.insert(&ex, false).unwrap();
        cache.flush().unwrap();
    }
    let a = ObjectCache::open(dir.path()).unwrap();
    let b = ObjectCache::open(dir.path()).unwrap();
    testing::set_now_ms(Some(2_000));
    a.insert(&ex, false).unwrap();
    let stats = b.gc(&[head], 1_500).unwrap();
    assert_eq!(stats.deleted, 1, "GC deletes x's old row");
    assert_eq!(a.get(&x).unwrap().as_deref(), Some(ex.as_slice()));
    a.flush().unwrap();
    assert_eq!(
        b.get(&x).unwrap().as_deref(),
        Some(ex.as_slice()),
        "x is lost after a's flush"
    );
    testing::set_now_ms(None);
}

const COMPACTION_POINTS: [CrashPoint; 5] = [
    CrashPoint::CompactionLockHeld,
    CrashPoint::CompactionCopied,
    CrashPoint::CompactionInsideTransaction,
    CrashPoint::CompactionAfterCommit,
    CrashPoint::CompactionBeforeUnlink,
];

#[test]
#[allow(
    clippy::expect_used,
    reason = "test setup and child spawn; a panic is the failure report"
)]
fn compaction_moves_rows_atomically() {
    let _serial = serial();
    for point in COMPACTION_POINTS {
        let dir = tempfile::tempdir().unwrap();
        let child = ChildProcess::spawn(
            "child_compaction_crash",
            &[
                ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
                ("REEF_PACK_CHILD_POINT", point.name()),
            ],
        );
        let status = child.finish();
        assert!(
            !status.success(),
            "child did not abort at {point:?}: {status:?}"
        );
        let cache = ObjectCache::open(dir.path()).unwrap();
        let (id_one, enc_one) = blob(&pseudo_random(1, 4_096));
        let (id_two, _) = blob(&pseudo_random(2, 4_096));
        let (id_three, _) = blob(&pseudo_random(3, 4_096));
        assert_eq!(
            cache.get(&id_one).unwrap().as_deref(),
            Some(enc_one.as_slice()),
            "live object missing at {point:?}"
        );
        assert!(cache.get(&id_two).unwrap().is_none());
        assert!(cache.get(&id_three).unwrap().is_none());
        common::assert_index_sound(&cache, dir.path());
        // Compaction can run again to completion after any crash.
        cache.gc(&[id_one], i64::MAX).unwrap();
        assert_eq!(
            cache.get(&id_one).unwrap().as_deref(),
            Some(enc_one.as_slice())
        );
        common::assert_index_sound(&cache, dir.path());
    }
}

#[test]
#[ignore = "child helper spawned by compaction_moves_rows_atomically"]
fn child_compaction_crash() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let point = std::env::var("REEF_PACK_CHILD_POINT").unwrap();
    let dir = PathBuf::from(dir);
    let cache = ObjectCache::init(&dir).unwrap();
    let (id_one, enc_one) = blob(&pseudo_random(1, 4_096));
    let (_, enc_two) = blob(&pseudo_random(2, 4_096));
    let (_, enc_three) = blob(&pseudo_random(3, 4_096));
    for encoding in [&enc_one, &enc_two, &enc_three] {
        cache.insert(encoding, false).unwrap();
    }
    cache.flush().unwrap();
    drop(cache);
    let cache = ObjectCache::open(&dir).unwrap();
    testing::arm(Some(CrashPoint::from_name(&point).unwrap()));
    let stats = cache.gc(&[id_one], i64::MAX).unwrap();
    panic!("gc returned without aborting at {point}: {stats:?}");
}
