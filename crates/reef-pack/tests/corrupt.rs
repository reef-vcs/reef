//! Test 6 of R4.03 PR 5: a corrupt record reads as a miss, drops its row, and a complete
//! refetch restores it (ADR 0128 decision 8, threat row S-439).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::future::Future;
use std::pin::Pin;

use common::{blob, inspect_index};
use reef_objects::ObjectId;
use reef_pack::{Closure, ObjectCache, ObjectSink, ObjectSource, SourceError, Want};

#[derive(Debug)]
struct TestSource {
    deliveries: Vec<Vec<u8>>,
    missing: Vec<ObjectId>,
}

impl ObjectSource for TestSource {
    fn fetch<'a>(
        &'a self,
        _want: Want,
        sink: &'a dyn ObjectSink,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ObjectId>, SourceError>> + Send + 'a>> {
        Box::pin(async move {
            for encoding in &self.deliveries {
                sink.put(encoding, true)
                    .map_err(|error| SourceError::Other(error.to_string()))?;
            }
            Ok(self.missing.clone())
        })
    }
}

fn flip_payload_byte(dir: &std::path::Path, id: &ObjectId) {
    let conn = inspect_index(dir);
    let (name, offset, stored): (String, i64, i64) = conn
        .query_row(
            "SELECT p.name, o.offset, o.stored FROM objects o \
             JOIN packs p ON p.pack = o.pack WHERE o.id = ?1",
            [id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let path = dir.join("packs").join(format!("{name}.pack"));
    let mut bytes = std::fs::read(&path).unwrap();
    let offset = usize::try_from(offset).unwrap();
    let stored = usize::try_from(stored).unwrap();
    assert!(stored > 48, "a record has a payload");
    let at = offset + 48 + (stored - 48) / 2;
    bytes[at] ^= 0x40;
    std::fs::write(&path, bytes).unwrap();
}

#[test]
fn a_flipped_byte_reads_as_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let (a_id, a_encoding) = blob(b"local only object");
    let (b_id, b_encoding) = blob(b"object the store holds");
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&a_encoding, false).unwrap();
        cache.insert(&b_encoding, true).unwrap();
        cache.flush().unwrap();
        assert!(!cache.stat(&a_id).unwrap().unwrap().on_store);
        assert!(cache.stat(&b_id).unwrap().unwrap().on_store);
    }
    flip_payload_byte(dir.path(), &a_id);
    flip_payload_byte(dir.path(), &b_id);

    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(
        cache.get(&a_id).unwrap().is_none(),
        "the corrupt local-only object is a miss"
    );
    assert!(cache.stat(&a_id).unwrap().is_none(), "its row was dropped");
    assert!(
        cache.get(&b_id).unwrap().is_none(),
        "the corrupt on_store object is a miss too"
    );
    assert!(cache.stat(&b_id).unwrap().is_none());
    assert_eq!(
        common::object_rows(dir.path()),
        Vec::<common::RawObjectRow>::new()
    );

    // The on_store 1 row is refetched from a source with complete set; on_store becomes 1.
    let source = TestSource {
        deliveries: vec![b_encoding.clone()],
        missing: Vec::new(),
    };
    let want = Want {
        closure: Closure::Exact,
        have: Vec::new(),
        ids: vec![b_id],
        path_prefixes: Vec::new(),
    };
    let missing = pollster::block_on(source.fetch(want, &cache)).unwrap();
    assert_eq!(missing, Vec::<ObjectId>::new());
    cache.flush().unwrap();
    assert_eq!(
        cache.get(&b_id).unwrap().as_deref(),
        Some(b_encoding.as_slice())
    );
    assert!(cache.stat(&b_id).unwrap().unwrap().on_store);
    assert!(cache.get(&a_id).unwrap().is_none());
    common::assert_index_sound(&cache, dir.path());
}

#[test]
fn an_io_error_keeps_the_row() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(b"unreadable for a moment");
    let cache = ObjectCache::init(dir.path()).unwrap();
    cache.insert(&encoding, false).unwrap();
    cache.flush().unwrap();
    let name = common::pack_rows(dir.path())[0].0.clone();
    let pack = dir.path().join("packs").join(format!("{name}.pack"));
    std::fs::set_permissions(&pack, std::fs::Permissions::from_mode(0o000)).unwrap();
    let first = cache.get(&id);
    assert!(
        first.is_err(),
        "an I/O error must be returned, not read as a miss"
    );
    std::fs::set_permissions(&pack, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice()),
        "the row must survive a transient I/O error"
    );
    assert!(cache.stat(&id).unwrap().is_some());
    assert_eq!(common::object_rows(dir.path()).len(), 1);
}
