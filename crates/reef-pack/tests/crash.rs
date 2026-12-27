//! Test 1 of R4.03 PR 5: every write boundary aborts a child process, and the reopened cache
//! holds every object whose flush returned, refuses nothing it holds, and has no row past a
//! pack's end (ADR 0128 decision 9, brief decision 4).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::path::{Path, PathBuf};

use common::{ChildProcess, blob, pack_rows, pseudo_random};
use reef_objects::ObjectId;
use reef_pack::testing::{self, CrashPoint};
use reef_pack::{CacheError, ObjectCache};

fn baseline() -> (ObjectId, Vec<u8>) {
    blob(&pseudo_random(10, 1_000))
}

fn second() -> (ObjectId, Vec<u8>) {
    blob(&pseudo_random(11, 1_000))
}

fn is_pack_creation_point(point: CrashPoint) -> bool {
    matches!(
        point,
        CrashPoint::PackLockHeld | CrashPoint::PackRenamed | CrashPoint::PackRowCommitted
    )
}

fn is_rebuild_point(point: CrashPoint) -> bool {
    matches!(
        point,
        CrashPoint::RebuildQuarantineLinked
            | CrashPoint::RebuildSalvageWritten
            | CrashPoint::RebuildSalvageRenamed
            | CrashPoint::RebuildIndexSwapped
            | CrashPoint::RebuildQuarantineUnlinked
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
            if name.contains(".pack.damaged") || name.strip_suffix(".pack.salvage").is_some() {
                continue;
            }
            let Some(pack_name) = name.strip_suffix(".pack") else {
                panic!("unexpected pack file {name} after {point:?}");
            };
            assert!(
                pack_rows(dir.path())
                    .iter()
                    .any(|(row_name, state, _, _)| row_name == pack_name && *state != 2),
                "recovery left an orphan or retired pack after {point:?}: {name}"
            );
        }

        if is_rebuild_point(point) {
            let blobs = [
                blob(&pseudo_random(61, 1_500)),
                blob(&pseudo_random(62, 1_500)),
                blob(&pseudo_random(63, 1_500)),
            ];
            for (id, encoding) in &blobs {
                assert_eq!(
                    cache.get(id).unwrap().as_deref(),
                    Some(encoding.as_slice()),
                    "intact object missing after crash at {point:?}"
                );
            }
        } else if is_compaction_point(point) {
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
    if is_rebuild_point(point) {
        let blobs = [
            blob(&pseudo_random(61, 1_500)),
            blob(&pseudo_random(62, 1_500)),
            blob(&pseudo_random(63, 1_500)),
        ];
        let cache = ObjectCache::init(&dir).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
        drop(cache);
        let pack = std::fs::read_dir(dir.join("packs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
            .unwrap();
        let mut bytes = std::fs::read(&pack).unwrap();
        bytes[3] ^= 0x01;
        std::fs::write(&pack, bytes).unwrap();
        testing::arm(Some(point));
        let _ = ObjectCache::rebuild_index(&dir);
        panic!("rebuild returned without aborting at {point:?}");
    }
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

#[test]
fn rebuild_steps_survive_a_crash_at_every_point() {
    for name in [
        "RebuildQuarantineLinked",
        "RebuildSalvageWritten",
        "RebuildSalvageRenamed",
        "RebuildIndexSwapped",
        "RebuildQuarantineUnlinked",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let blobs = [
            blob(&pseudo_random(61, 1_500)),
            blob(&pseudo_random(62, 1_500)),
            blob(&pseudo_random(63, 1_500)),
        ];
        {
            let cache = ObjectCache::init(dir.path()).unwrap();
            for (_, encoding) in &blobs {
                cache.insert(encoding, false).unwrap();
            }
            cache.flush().unwrap();
        }
        let pack = std::fs::read_dir(dir.path().join("packs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
            .unwrap();
        let mut bytes = std::fs::read(&pack).unwrap();
        bytes[3] ^= 0x01;
        std::fs::write(&pack, bytes).unwrap();

        let child = ChildProcess::spawn(
            "child_rebuild_crash",
            &[
                ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
                ("REEF_PACK_CHILD_POINT", name),
            ],
        );
        let status = child.finish();
        assert!(
            !status.success(),
            "child did not abort at rebuild point {name}: {status:?}"
        );
        let cache = ObjectCache::open(dir.path()).unwrap();
        for (id, encoding) in &blobs {
            assert_eq!(
                cache.get(id).unwrap().as_deref(),
                Some(encoding.as_slice()),
                "intact object missing after crash at {name}"
            );
        }
        common::assert_index_sound(&cache, dir.path());
        let files: Vec<String> = std::fs::read_dir(dir.path().join("packs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            files.iter().any(|file| file.contains(".pack.damaged")),
            "quarantine evidence missing after crash at {name}: {files:?}"
        );
    }
}

#[test]
#[ignore = "child helper spawned by rebuild_steps_survive_a_crash_at_every_point"]
fn child_rebuild_crash() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let name = std::env::var("REEF_PACK_CHILD_POINT").unwrap();
    let dir = PathBuf::from(dir);
    let Some(point) = CrashPoint::from_name(&name) else {
        return;
    };
    testing::arm(Some(point));
    let _ = ObjectCache::rebuild_index(&dir);
    // Returning without aborting exits successfully, which the parent treats as a failure.
}

/// A crash after the quarantine hard link leaves `D.pack` and its `.pack.damaged` sharing one
/// inode; a later recovery that truncates `D.pack`'s unindexed tail must not shorten the evidence.
#[test]
fn a_quarantine_link_is_not_shortened_by_recovery_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = [
        blob(&pseudo_random(71, 1_500)),
        blob(&pseudo_random(72, 1_500)),
    ];
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .unwrap();
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    // Extend the pack past its indexed length with bytes a dead writer might leave, and damage
    // its header so the rebuild takes the quarantine path.
    let mut extended = std::fs::read(&pack).unwrap();
    let indexed_len = extended.len();
    extended.extend_from_slice(&[0xAA; 100]);
    let mut damaged = extended;
    damaged[3] ^= 0x01;
    std::fs::write(&pack, &damaged).unwrap();

    let child = ChildProcess::spawn(
        "child_rebuild_index_at_point",
        &[
            ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
            ("REEF_PACK_CHILD_POINT", "RebuildQuarantineLinked"),
        ],
    );
    let status = child.finish();
    assert!(
        !status.success(),
        "child did not abort at RebuildQuarantineLinked: {status:?}"
    );
    let damaged_path = dir
        .path()
        .join("packs")
        .join(format!("{stem}.pack.damaged"));
    assert_eq!(
        std::fs::metadata(&damaged_path).unwrap().len(),
        u64::try_from(damaged.len()).unwrap()
    );

    // `open` runs recovery against the old index: it sees bytes past the recorded length and
    // would truncate them. The `.damaged` link must keep every byte.
    let cache = ObjectCache::open(dir.path()).unwrap();
    for (id, encoding) in &blobs {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
    let kept = std::fs::read(&damaged_path).unwrap();
    assert_eq!(
        kept.len(),
        damaged.len(),
        "the .damaged evidence was shortened to the indexed length {indexed_len}"
    );
    assert_eq!(kept, damaged, "the .damaged evidence bytes changed");
}

const REBUILD_POINTS: [&str; 5] = [
    "RebuildQuarantineLinked",
    "RebuildSalvageWritten",
    "RebuildSalvageRenamed",
    "RebuildIndexSwapped",
    "RebuildQuarantineUnlinked",
];

/// Four records in one pack, with the second record's payload corrupted so a rebuild has to
/// resynchronise mid-pack. Returns the blobs; index 1 is the damaged one, not a verified record.
fn setup_mid_pack_damage(dir: &Path) -> Vec<(ObjectId, Vec<u8>)> {
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..4u64)
        .map(|seed| blob(&pseudo_random(200 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let conn = common::inspect_index(dir);
    let (offset, stored): (i64, i64) = conn
        .query_row(
            "SELECT o.offset, o.stored FROM objects o WHERE o.id = ?1",
            [blobs[1].0.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    let pack = std::fs::read_dir(dir.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .unwrap();
    let mut bytes = std::fs::read(&pack).unwrap();
    let offset = usize::try_from(offset).unwrap();
    let stored = usize::try_from(stored).unwrap();
    assert!(stored > 48 + 100);
    bytes[offset + 48 + 100] ^= 0x40;
    std::fs::write(&pack, bytes).unwrap();
    blobs
}

fn assert_verified_readable(cache: &ObjectCache, blobs: &[(ObjectId, Vec<u8>)], point: &str) {
    for (index, (id, encoding)) in blobs.iter().enumerate() {
        if index == 1 {
            continue; // the corrupted record was never a verified record
        }
        assert_eq!(
            cache.get(id).unwrap().as_deref(),
            Some(encoding.as_slice()),
            "verified record {index} missing after a crash at {point}"
        );
    }
}

fn assert_quarantine_evidence(dir: &Path, point: &str) {
    let files: Vec<String> = std::fs::read_dir(dir.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        files.iter().any(|file| file.contains(".pack.damaged")),
        "quarantine evidence missing after a crash at {point}: {files:?}"
    );
}

#[test]
fn a_resync_rebuild_survives_a_crash_at_every_point() {
    for point in REBUILD_POINTS {
        let dir = tempfile::tempdir().unwrap();
        let blobs = setup_mid_pack_damage(dir.path());
        let child = ChildProcess::spawn(
            "child_rebuild_index_at_point",
            &[
                ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
                ("REEF_PACK_CHILD_POINT", point),
            ],
        );
        let status = child.finish();
        assert!(
            !status.success(),
            "child did not abort at {point}: {status:?}"
        );
        let cache = ObjectCache::open(dir.path()).unwrap();
        assert_verified_readable(&cache, &blobs, point);
        assert_quarantine_evidence(dir.path(), point);
    }
}

#[test]
fn a_rebuild_without_an_old_index_survives_a_crash_at_every_point() {
    for point in REBUILD_POINTS {
        let dir = tempfile::tempdir().unwrap();
        let blobs = setup_mid_pack_damage(dir.path());
        for file in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let child = ChildProcess::spawn(
            "child_rebuild_index_at_point",
            &[
                ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
                ("REEF_PACK_CHILD_POINT", point),
            ],
        );
        let status = child.finish();
        assert!(
            !status.success(),
            "child did not abort at {point}: {status:?}"
        );
        let cache = match ObjectCache::open(dir.path()) {
            Ok(cache) => cache,
            Err(CacheError::MissingIndex(_)) => {
                ObjectCache::rebuild_index(dir.path()).unwrap();
                ObjectCache::open(dir.path()).unwrap()
            }
            Err(other) => panic!("open after a crash at {point}: {other}"),
        };
        assert_verified_readable(&cache, &blobs, point);
        assert_quarantine_evidence(dir.path(), point);
    }
}

#[test]
#[ignore = "child helper spawned by a rebuild crash test"]
fn child_rebuild_index_at_point() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let point = CrashPoint::from_name(&std::env::var("REEF_PACK_CHILD_POINT").unwrap()).unwrap();
    let dir = PathBuf::from(dir);
    testing::arm(Some(point));
    let _ = ObjectCache::rebuild_index(&dir);
    // Returning without aborting exits successfully, which the parent treats as a failure.
}
