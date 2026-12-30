//! The migrator's record (R4.03 PR 9e-1b): what a resume and PR 9d read, which grants
//! nothing.

#![allow(clippy::unwrap_used, reason = "test code")]

use reef_objects::ObjectId;
use reef_pack::{Converted, MapKind, MigrationRecord, ObjectCache};

#[test]
fn a_row_survives_a_reopen_and_grants_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let row = |kind, reef: &[u8], checked| Converted {
        kind,
        git_id: vec![7; 20],
        reef_id: ObjectId::of(reef),
        checked,
    };
    let record = MigrationRecord::open(dir.path()).unwrap();
    record
        .put(&[
            row(MapKind::Tree, b"first", false),
            row(MapKind::Commit, b"commit", true),
        ])
        .unwrap();
    // A later run of the same object replaces its row.
    record.put(&[row(MapKind::Tree, b"second", true)]).unwrap();
    drop(record);

    let record = MigrationRecord::open(dir.path()).unwrap();
    let read = |kind| record.get(kind, &[7; 20]).unwrap();
    assert_eq!(
        read(MapKind::Tree),
        Some(row(MapKind::Tree, b"second", true))
    );
    assert_eq!(
        read(MapKind::Commit),
        Some(row(MapKind::Commit, b"commit", true))
    );
    assert_eq!(read(MapKind::File), None);
    assert_eq!(record.get(MapKind::Tree, &[8; 20]).unwrap(), None);
    // A checked row is a memo: only `git_map` pairs an id with an object.
    assert_eq!(
        cache.git_map().to_reef(MapKind::Commit, &[7; 20]).unwrap(),
        None
    );
}
