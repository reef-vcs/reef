//! Error-path tests from review round 1: a failed flush or compaction must leave the pack's
//! write position in step with its indexed length, and the following flush must succeed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::sync::{Mutex, MutexGuard};

use common::{blob, pseudo_random};
use reef_pack::ObjectCache;
use reef_pack::testing::{self, HookPoint};

// The testing hooks are process-wide; plain `cargo test` runs these tests on one process.
static TEST_STATE: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static HELD: Mutex<Option<rusqlite::Connection>> = Mutex::new(None);

#[test]
fn a_busy_flush_then_a_retry_indexes_the_object_correctly() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (id, encoding) = blob(&pseudo_random(101, 2_000));
    cache.insert(&encoding, false).unwrap();
    let other = rusqlite::Connection::open(dir.path().join("index.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let first = cache.flush();
    assert!(first.is_err(), "the busy flush must fail");
    other.execute_batch("ROLLBACK").unwrap();
    cache.flush().unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice()),
        "the retried flush's object must be readable"
    );
    assert_eq!(common::object_rows(dir.path()).len(), 1);
    common::assert_index_sound(&cache, dir.path());
}

#[test]
fn a_busy_compaction_then_a_flush_indexes_the_new_object_correctly() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let (id_one, enc_one) = blob(&pseudo_random(111, 4_096));
    let (_, enc_two) = blob(&pseudo_random(112, 4_096));
    let (_, enc_three) = blob(&pseudo_random(113, 4_096));
    {
        let cache = ObjectCache::init(&path).unwrap();
        for encoding in [&enc_one, &enc_two, &enc_three] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let cache = ObjectCache::open(&path).unwrap();
    let hook_path = path.clone();
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::CompactionCopied {
            let conn = rusqlite::Connection::open(hook_path.join("index.sqlite3")).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            *HELD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(conn);
        }
    })));
    let result = cache.gc(&[id_one], i64::MAX);
    testing::set_handler(None);
    assert!(result.is_err(), "the busy compaction must fail");
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .unwrap()
        .execute_batch("ROLLBACK")
        .unwrap();

    let (id_four, enc_four) = blob(&pseudo_random(114, 3_000));
    cache.insert(&enc_four, false).unwrap();
    cache.flush().unwrap();
    assert_eq!(
        cache.get(&id_one).unwrap().as_deref(),
        Some(enc_one.as_slice())
    );
    assert_eq!(
        cache.get(&id_four).unwrap().as_deref(),
        Some(enc_four.as_slice()),
        "the flush after a failed compaction must index its object"
    );
    common::assert_index_sound(&cache, dir.path());
}

#[test]
fn a_busy_open_names_initialization_or_rebuild() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    drop(ObjectCache::init(dir.path()).unwrap());
    let format = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.path().join("format"))
        .unwrap();
    let locked = format.try_lock().is_ok();
    let result = ObjectCache::open(dir.path());
    let _ = format.unlock();
    assert!(locked, "the format lock must be taken");
    let error = match result {
        Ok(_) => panic!("open must refuse while the format lock is held exclusively"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("initializ"),
        "the busy message must name initialization or rebuild: {error}"
    );
}

#[test]
fn an_open_accepts_a_read_only_format_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    drop(ObjectCache::init(dir.path()).unwrap());
    let format = dir.path().join("format");
    std::fs::set_permissions(&format, std::fs::Permissions::from_mode(0o444)).unwrap();
    let result = ObjectCache::open(dir.path());
    std::fs::set_permissions(&format, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        result.is_ok(),
        "a shared lock needs only read access to format: {:?}",
        result.err()
    );
}
