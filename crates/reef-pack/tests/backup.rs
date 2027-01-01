//! Test 9 of R4.03 PR 5: a backup taken during writes copies its index, then each pack up to
//! that index's length (ADR 0128 decision 11).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use common::{blob, pack_rows, pseudo_random};
use reef_pack::testing::{self, HookPoint};
use reef_pack::{CacheError, ObjectCache};

// The testing hooks are process-wide; plain `cargo test` runs these tests on one process.
static TEST_STATE: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn a_copy_taken_during_writes_is_consistent() {
    let _serial = serial();
    let source = tempfile::tempdir().unwrap();
    let cache = Arc::new(ObjectCache::init(source.path()).unwrap());
    let (id_one, enc_one) = blob(&pseudo_random(1, 1_500));
    let (id_two, enc_two) = blob(&pseudo_random(2, 1_500));
    cache.insert(&enc_one, false).unwrap();
    cache.insert(&enc_two, false).unwrap();
    cache.flush().unwrap();

    let (id_three, enc_three) = blob(&pseudo_random(3, 1_500));
    let handled = Arc::new(AtomicBool::new(false));
    let hook_cache = Arc::clone(&cache);
    let hook_encoding = enc_three.clone();
    let flag = Arc::clone(&handled);
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::BackupAfterIndexCopy && !flag.swap(true, Ordering::SeqCst) {
            // A write lands after the index snapshot was copied, while the packs are copied.
            hook_cache.insert(&hook_encoding, false).unwrap();
            hook_cache.flush().unwrap();
        }
    })));
    let copy = tempfile::tempdir().unwrap();
    let stats = cache.backup_to(copy.path()).unwrap();
    testing::set_handler(None);
    assert!(handled.load(Ordering::SeqCst));
    assert!(stats.packs >= 1);
    assert_eq!(
        cache.get(&id_three).unwrap().as_deref(),
        Some(enc_three.as_slice()),
        "the source keeps the concurrent write"
    );

    // The copied index and every copied pack prefix reopen consistently.
    let copied_index = common::object_rows(copy.path());
    assert_eq!(copied_index.len(), 2, "the snapshot predates the write");
    for (name, _state, length, _live) in pack_rows(copy.path()) {
        let file_len = std::fs::metadata(copy.path().join("packs").join(format!("{name}.pack")))
            .unwrap()
            .len();
        assert_eq!(file_len, u64::try_from(length).unwrap());
    }
    let reopened = ObjectCache::open(copy.path()).unwrap();
    assert_eq!(
        reopened.get(&id_one).unwrap().as_deref(),
        Some(enc_one.as_slice())
    );
    assert_eq!(
        reopened.get(&id_two).unwrap().as_deref(),
        Some(enc_two.as_slice())
    );
    assert!(reopened.get(&id_three).unwrap().is_none());
    common::assert_index_sound(&reopened, copy.path());

    // A later backup with no concurrent write carries all three.
    let copy2 = tempfile::tempdir().unwrap();
    cache.backup_to(copy2.path()).unwrap();
    let reopened2 = ObjectCache::open(copy2.path()).unwrap();
    for (id, encoding) in [
        (&id_one, &enc_one),
        (&id_two, &enc_two),
        (&id_three, &enc_three),
    ] {
        assert_eq!(
            reopened2.get(id).unwrap().as_deref(),
            Some(encoding.as_slice())
        );
    }
    common::assert_index_sound(&reopened2, copy2.path());
}

#[test]
fn a_backup_after_compaction_reopens_with_every_object() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (id_one, enc_one) = blob(&pseudo_random(51, 4_096));
    let (id_two, enc_two) = blob(&pseudo_random(52, 4_096));
    let (_, enc_three) = blob(&pseudo_random(53, 4_096));
    let (_, enc_four) = blob(&pseudo_random(54, 4_096));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for encoding in [&enc_one, &enc_two, &enc_three, &enc_four] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let cache = ObjectCache::open(dir.path()).unwrap();
    let stats = cache.gc(&[id_one, id_two], i64::MAX).unwrap();
    assert_eq!(stats.packs_compacted, 1);

    let dest = tempfile::tempdir().unwrap();
    let stats = cache.backup_to(dest.path()).unwrap();
    assert!(stats.packs >= 1);
    let reopened = ObjectCache::open(dest.path()).unwrap();
    assert_eq!(
        reopened.get(&id_one).unwrap().as_deref(),
        Some(enc_one.as_slice())
    );
    assert_eq!(
        reopened.get(&id_two).unwrap().as_deref(),
        Some(enc_two.as_slice())
    );
    common::assert_index_sound(&reopened, dest.path());
}

/// A destination whose parent went away is not made again on whatever is there now.
#[test]
fn a_copy_into_a_destination_that_went_away_makes_nothing() {
    let _serial = serial();
    let source = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(source.path()).unwrap();
    let tmp = tempfile::tempdir().unwrap();

    let copied = cache.backup_to(&tmp.path().join("gone/reef"));

    assert!(matches!(copied, Err(CacheError::Io(_))), "{copied:?}");
    assert!(!tmp.path().join("gone").exists());
}
