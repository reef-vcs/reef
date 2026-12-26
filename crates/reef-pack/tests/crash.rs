//! Test 1 of R4.03 PR 5: every write boundary aborts a child process, and the reopened cache
//! holds every object whose flush returned, refuses nothing it holds, and has no row past a
//! pack's end (ADR 0128 decision 9, brief decision 4).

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
        let mut child = ChildProcess::spawn(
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
            // GC deleted the two unmarked blobs before compaction began; the marked one must
            // survive a crash at every compaction point.
            let (id_one, enc_one) = blob(&pseudo_random(1, 4_096));
            let (id_two, _) = blob(&pseudo_random(2, 4_096));
            let (id_three, _) = blob(&pseudo_random(3, 4_096));
            assert_eq!(
                cache.get(&id_one).unwrap().as_deref(),
                Some(enc_one.as_slice()),
                "marked object missing after crash at {point:?}"
            );
            assert!(cache.get(&id_two).unwrap().is_none());
            assert!(cache.get(&id_three).unwrap().is_none());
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
        testing::arm(Some(point));
        let _ = cache.gc(&[id_one], i64::MAX);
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
