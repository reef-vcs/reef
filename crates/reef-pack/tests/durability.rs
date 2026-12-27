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

use common::{blob, pseudo_random};
use reef_pack::ObjectCache;
use reef_pack::testing;

fn assert_full(cache: &ObjectCache, stage: &str) {
    assert_eq!(
        testing::index_synchronous(cache),
        2,
        "PRAGMA synchronous after {stage} is not FULL (2)"
    );
}

#[test]
fn every_index_connection_commits_with_synchronous_full() {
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
