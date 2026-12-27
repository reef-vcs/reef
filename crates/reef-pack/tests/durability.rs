//! Issue #702's durability decision (option a): every index connection commits with
//! `PRAGMA synchronous = FULL`, so a flush that returned survives a power loss (ADR 0128
//! decision 9).
//!
//! A power-loss test is not practical here: it needs a crash-consistent block layer or a real
//! power cut, which a test process cannot reproduce. This test checks instead that the
//! connections the crate opens after init, open, flush, compaction, rebuild and backup report
//! SQLite's FULL synchronous level (2).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::sync::{Mutex, MutexGuard};

use common::{TreeEntry, blob, pseudo_random, tree};
use reef_pack::ObjectCache;
use reef_pack::testing;

// The testing counters are process-wide; plain `cargo test` runs these tests on threads.
static TEST_STATE: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn assert_full(cache: &ObjectCache, stage: &str) {
    assert_eq!(
        testing::index_synchronous(cache),
        2,
        "PRAGMA synchronous after {stage} is not FULL (2)"
    );
}

#[test]
fn every_index_connection_commits_with_synchronous_full() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (id_one, enc_one) = blob(&pseudo_random(701, 4_096));
    let (id_two, enc_two) = blob(&pseudo_random(702, 4_096));
    let (_, enc_three) = blob(&pseudo_random(703, 4_096));
    let (_, enc_four) = blob(&pseudo_random(704, 4_096));

    let cache = ObjectCache::init(dir.path()).unwrap();
    assert_full(&cache, "init");
    for encoding in [&enc_one, &enc_two, &enc_three, &enc_four] {
        cache.insert(encoding, false).unwrap();
    }
    cache.flush().unwrap();
    assert_full(&cache, "flush");
    drop(cache);

    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_full(&cache, "open");
    let stats = cache.gc(&[id_one, id_two], i64::MAX).unwrap();
    assert_eq!(stats.packs_compacted, 1, "gc must test compaction");
    assert_full(&cache, "compaction");
    drop(cache);

    ObjectCache::rebuild_index(dir.path()).unwrap();
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_full(&cache, "rebuild");
    let copy = tempfile::tempdir().unwrap();
    cache.backup_to(copy.path()).unwrap();
    drop(cache);

    let copy_cache = ObjectCache::open(copy.path()).unwrap();
    assert_full(&copy_cache, "backup");
    assert_eq!(
        copy_cache.get(&id_one).unwrap().as_deref(),
        Some(enc_one.as_slice())
    );
    assert_eq!(
        copy_cache.get(&id_two).unwrap().as_deref(),
        Some(enc_two.as_slice())
    );
}

#[test]
fn inserts_and_file_sizes_commit_only_on_flush() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (warm_id, warm) = blob(&pseudo_random(710, 1_024));
    cache.insert(&warm, false).unwrap();
    cache.flush().unwrap();
    assert_full(&cache, "flush");
    assert_eq!(cache.file_size(&warm_id).unwrap(), Some(1_024));

    testing::reset_transactions();
    let mut ids = Vec::new();
    for seed in 711..775 {
        let (id, encoding) = blob(&pseudo_random(seed, 1_024));
        cache.insert(&encoding, false).unwrap();
        assert_eq!(
            cache.file_size(&id).unwrap(),
            Some(1_024),
            "a pending insert's content size must be visible before the flush"
        );
        ids.push(id);
    }
    cache.set_file_size(&ids[0], 2_048).unwrap();
    assert_eq!(cache.file_size(&ids[0]).unwrap(), Some(2_048));
    assert_eq!(
        testing::transactions(),
        0,
        "inserts and set_file_size must not commit before the flush"
    );
    cache.flush().unwrap();
    assert_eq!(
        testing::transactions(),
        1,
        "one flush commits every object row and file_sizes row"
    );
    assert_full(&cache, "flush");
    assert_eq!(cache.file_size(&ids[0]).unwrap(), Some(2_048));
    assert_eq!(cache.file_size(&ids[1]).unwrap(), Some(1_024));

    let conn = common::inspect_index(dir.path());
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM file_sizes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 65, "the warm-up blob and 64 pending inserts");
    let (size, source): (i64, i64) = conn
        .query_row(
            "SELECT size, source FROM file_sizes WHERE id = ?1",
            [ids[0].as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((size, source), (2_048, 1));
}

#[test]
fn set_file_size_buffers_until_flush() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (id, encoding) = blob(b"hello");
    cache.insert(&encoding, false).unwrap();
    cache.flush().unwrap();

    testing::reset_transactions();
    cache.set_file_size(&id, 42).unwrap();
    assert_eq!(cache.file_size(&id).unwrap(), Some(42));
    assert_eq!(
        testing::transactions(),
        0,
        "set_file_size must not commit before the flush"
    );
    cache.flush().unwrap();
    assert_eq!(testing::transactions(), 1, "the flush commits the size row");
    assert_eq!(cache.file_size(&id).unwrap(), Some(42));

    let conn = common::inspect_index(dir.path());
    let (size, source): (i64, i64) = conn
        .query_row(
            "SELECT size, source FROM file_sizes WHERE id = ?1",
            [id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((size, source), (42, 1));
}

#[test]
fn pending_tree_sizes_do_not_override_content() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (blob_id, blob_encoding) = blob(b"hello");
    let (_, trusted) = tree(&[TreeEntry::File {
        name: "a".to_owned(),
        id: blob_id,
        executable: false,
        size: 999,
    }]);

    cache.insert(&trusted, true).unwrap();
    assert_eq!(
        cache.file_size(&blob_id).unwrap(),
        Some(999),
        "a trusted tree's size is visible before the flush"
    );
    cache.insert(&blob_encoding, false).unwrap();
    assert_eq!(
        cache.file_size(&blob_id).unwrap(),
        Some(5),
        "content replaces a pending tree size"
    );
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));
    let conn = common::inspect_index(dir.path());
    let (size, source): (i64, i64) = conn
        .query_row(
            "SELECT size, source FROM file_sizes WHERE id = ?1",
            [blob_id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((size, source), (5, 1));

    let (_, later_tree) = tree(&[TreeEntry::File {
        name: "b".to_owned(),
        id: blob_id,
        executable: false,
        size: 777,
    }]);
    cache.insert(&later_tree, true).unwrap();
    assert_eq!(
        cache.file_size(&blob_id).unwrap(),
        Some(5),
        "a later tree's pending size must not shadow the indexed content size"
    );
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));

    let (untrusted_blob, _) = blob(b"untrusted");
    let (_, untrusted_tree) = tree(&[TreeEntry::File {
        name: "c".to_owned(),
        id: untrusted_blob,
        executable: false,
        size: 123,
    }]);
    cache.insert(&untrusted_tree, false).unwrap();
    assert_eq!(
        cache.file_size(&untrusted_blob).unwrap(),
        None,
        "an untrusted tree records no size before the flush either"
    );
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&untrusted_blob).unwrap(), None);
}
