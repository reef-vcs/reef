//! Test 1 of R4.03 PR 5: every write boundary aborts a child process, and the reopened cache
//! holds every object whose flush returned, refuses nothing it holds, and has no row past a
//! pack's end (ADR 0128 decision 9, brief decision 4).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::path::PathBuf;

use common::{ChildProcess, blob, pack_rows, pseudo_random};
use reef_pack::ObjectCache;
use reef_pack::testing::{self, CrashPoint};

fn baseline() -> (reef_objects::ObjectId, Vec<u8>) {
    blob(&pseudo_random(10, 1_000))
}

fn second() -> (reef_objects::ObjectId, Vec<u8>) {
    blob(&pseudo_random(11, 1_000))
}

fn is_pack_creation_point(point: CrashPoint) -> bool {
    matches!(
        point,
        CrashPoint::PackLockHeld | CrashPoint::PackRenamed | CrashPoint::PackRowCommitted
    )
}

fn is_compaction_point(point: CrashPoint) -> bool {
    matches!(
        point,
        CrashPoint::CompactionLockHeld
            | CrashPoint::CompactionCopied
            | CrashPoint::CompactionInsideTransaction
            | CrashPoint::CompactionAfterCommit
            | CrashPoint::CompactionBeforeUnlink
    )
}

#[test]
fn every_write_boundary() {
    for &point in CrashPoint::ALL {
        let dir = tempfile::tempdir().unwrap();
        drop(ObjectCache::init(dir.path()).unwrap());
        let child = ChildProcess::spawn(
            "child_crash_at_boundary",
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
        common::assert_index_sound(&cache, dir.path());
        let packs_dir = dir.path().join("packs");
        for entry in std::fs::read_dir(&packs_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.ends_with(".pack.tmp"),
                "recovery left a temp pack after {point:?}: {name}"
            );
            let pack_name = name.strip_suffix(".pack").expect("a pack file");
            assert!(
                pack_rows(dir.path())
                    .iter()
                    .any(|(row_name, state, _, _)| row_name == pack_name && *state != 2),
                "recovery left an orphan or retired pack after {point:?}: {name}"
            );
        }

        if is_compaction_point(point) {
            // Both flushed objects must survive a crash at every compaction point: X lives in
            // the first pack and Y in the under-full pack compaction copies.
            let (id_x, enc_x) = blob(&pseudo_random(31, 4_096));
            let (id_y, enc_y) = blob(&pseudo_random(32, 4_096));
            assert_eq!(
                cache.get(&id_x).unwrap().as_deref(),
                Some(enc_x.as_slice()),
                "first object missing after crash at {point:?}"
            );
            assert_eq!(
                cache.get(&id_y).unwrap().as_deref(),
                Some(enc_y.as_slice()),
                "copied object missing after crash at {point:?}"
            );
        } else {
            let (base_id, base_encoding) = baseline();
            assert_eq!(
                cache.get(&base_id).unwrap().as_deref(),
                Some(base_encoding.as_slice()),
                "the baseline flush's object is missing after crash at {point:?}"
            );
            let (second_id, second_encoding) = second();
            if is_pack_creation_point(point) {
                assert!(
                    cache.get(&second_id).unwrap().is_none(),
                    "{point:?} crashes before the second object is written"
                );
            } else {
                // The record reached the pack before the abort; recovery either found its row
                // or re-indexed the record from the tail with on_store 0.
                assert_eq!(
                    cache.get(&second_id).unwrap().as_deref(),
                    Some(second_encoding.as_slice()),
                    "object missing after crash at {point:?}"
                );
            }
        }
    }
}

#[test]
#[ignore = "child helper spawned by every_write_boundary"]
fn child_crash_at_boundary() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let point = CrashPoint::from_name(&std::env::var("REEF_PACK_CHILD_POINT").unwrap()).unwrap();
    let dir = PathBuf::from(dir);
    if is_compaction_point(point) {
        let (id_x, enc_x) = blob(&pseudo_random(31, 4_096));
        let (id_y, enc_y) = blob(&pseudo_random(32, 4_096));
        // Two live instances race on X: A's copy gets the row, B's copy and Y share B's pack,
        // leaving B's sealed pack under half live (X's record is ignored) while both objects
        // stay indexed and readable.
        let cache_a = ObjectCache::open(&dir).unwrap();
        let cache_b = ObjectCache::open(&dir).unwrap();
        cache_a.insert(&enc_x, false).unwrap();
        cache_b.insert(&enc_x, false).unwrap();
        cache_b.insert(&enc_y, false).unwrap();
        cache_a.flush().unwrap();
        cache_b.flush().unwrap();
        drop(cache_a);
        drop(cache_b);
        let cache = ObjectCache::open(&dir).unwrap();
        testing::arm(Some(point));
        let _ = cache.gc(&[id_x, id_y], i64::MAX);
        panic!("gc returned without aborting at {point:?}");
    }
    let (_, base_encoding) = baseline();
    let (_, second_encoding) = second();
    if is_pack_creation_point(point) {
        let cache = ObjectCache::open(&dir).unwrap();
        cache.insert(&base_encoding, false).unwrap();
        cache.flush().unwrap();
        drop(cache);
        let cache = ObjectCache::open(&dir).unwrap();
        testing::arm(Some(point));
        let _ = cache.insert(&second_encoding, false);
        let _ = cache.flush();
    } else {
        let cache = ObjectCache::open(&dir).unwrap();
        cache.insert(&base_encoding, false).unwrap();
        cache.flush().unwrap();
        testing::arm(Some(point));
        let _ = cache.insert(&second_encoding, false);
        let _ = cache.flush();
    }
    panic!("flush returned without aborting at {point:?}");
}
