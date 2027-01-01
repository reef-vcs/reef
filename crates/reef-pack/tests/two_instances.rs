//! Tests 2 and 3 of R4.03 PR 5: packs and their locks across instances, and the order a pack
//! is created in (ADR 0128 decisions 8 and 9).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{ChildProcess, blob, pack_rows, pseudo_random};
use reef_pack::ObjectCache;
use reef_pack::testing::{self, HookPoint};

fn file_names(dir: &Path, suffix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(suffix))
        .collect();
    names.sort();
    names
}

#[test]
fn recovery_never_touches_a_live_pack() {
    let dir = tempfile::tempdir().unwrap();
    drop(ObjectCache::init(dir.path()).unwrap());
    let (x_id, x_encoding) = blob(&pseudo_random(21, 1_000));
    let (y_id, y_encoding) = blob(&pseudo_random(22, 1_000));
    let (z_id, z_encoding) = blob(&pseudo_random(23, 1_000));
    let _ = &x_encoding;

    let mut child = ChildProcess::spawn(
        "child_hold_pack",
        &[("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap())],
    );
    child.read_marker("REEF:READY");
    assert_eq!(file_names(dir.path(), ".pack").len(), 1);
    assert_eq!(file_names(dir.path(), ".pack.tmp"), Vec::<String>::new());
    let live_pack = dir
        .path()
        .join("packs")
        .join(&file_names(dir.path(), ".pack")[0]);
    let before = std::fs::read(&live_pack).unwrap();
    let rows_before = pack_rows(dir.path());
    assert_eq!(rows_before.len(), 1);
    assert_eq!(rows_before[0].1, 0, "the live pack is active");

    // Instance B opens the directory while A lives and writes its own pack. A's pack is locked,
    // so recovery leaves it alone.
    {
        let b = ObjectCache::open(dir.path()).unwrap();
        assert_eq!(
            b.get(&x_id).unwrap().as_deref(),
            Some(x_encoding.as_slice())
        );
        assert_eq!(std::fs::read(&live_pack).unwrap(), before);
        assert_eq!(pack_rows(dir.path())[0].1, 0);
        b.insert(&z_encoding, false).unwrap();
        b.flush().unwrap();
        assert_eq!(std::fs::read(&live_pack).unwrap(), before);
        assert_eq!(pack_rows(dir.path())[0].1, 0);
    }
    assert_eq!(file_names(dir.path(), ".pack").len(), 2);
    let a_name = live_pack
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Let A write the next record, then pause it after the bytes reached the pack and before
    // the transaction. B must not scan or truncate the live pack.
    child.send("CONTINUE");
    child.read_marker("REEF:MIDWRITE");
    let mid = std::fs::read(&live_pack).unwrap();
    assert!(mid.len() > before.len());
    assert!(mid.starts_with(&before));
    {
        let b = ObjectCache::open(dir.path()).unwrap();
        assert_eq!(std::fs::read(&live_pack).unwrap(), mid);
        let rows = pack_rows(dir.path());
        let a_row = rows.iter().find(|row| row.0 == a_name).unwrap();
        assert_eq!(a_row.1, 0);
        assert_eq!(a_row.2, i64::try_from(before.len()).unwrap());
        assert_eq!(
            b.get(&x_id).unwrap().as_deref(),
            Some(x_encoding.as_slice())
        );
        assert!(b.get(&y_id).unwrap().is_none());
    }

    // Kill A. Only now does reopening recover its pack: the tail record is indexed and the pack
    // is sealed.
    let status = child.kill();
    assert!(!status.success());
    let reopened = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get(&x_id).unwrap().as_deref(),
        Some(x_encoding.as_slice())
    );
    assert_eq!(
        reopened.get(&y_id).unwrap().as_deref(),
        Some(y_encoding.as_slice())
    );
    assert_eq!(
        reopened.get(&z_id).unwrap().as_deref(),
        Some(z_encoding.as_slice())
    );
    assert!(!reopened.stat(&y_id).unwrap().unwrap().on_store);
    let rows = pack_rows(dir.path());
    let a_row = rows.iter().find(|row| row.0 == a_name).unwrap();
    assert_eq!(a_row.1, 1, "dead writer's pack is sealed");
    assert_eq!(a_row.2, i64::try_from(mid.len()).unwrap());
    common::assert_index_sound(&reopened, dir.path());
}

#[test]
fn an_open_racing_pack_creation_never_unlinks_it() {
    let dir = tempfile::tempdir().unwrap();
    drop(ObjectCache::init(dir.path()).unwrap());
    let (id, encoding) = blob(&pseudo_random(31, 1_000));
    let mut child = ChildProcess::spawn(
        "child_pack_creation_steps",
        &[("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap())],
    );

    // First temp file: an open's recovery may unlink an unlocked `.pack.tmp`; the creator locks
    // the unlinked inode, sees its rename fail, and starts again with a new id.
    child.read_marker("REEF:STEP:PackTmpCreated");
    assert_eq!(file_names(dir.path(), ".pack.tmp").len(), 1);
    drop(ObjectCache::open(dir.path()).unwrap());
    child.send("go");
    child.read_marker("REEF:STEP:PackLockHeld");
    assert_eq!(file_names(dir.path(), ".pack.tmp"), Vec::<String>::new());
    child.send("go");

    // Retry: the new temp file is created and then locked.
    child.read_marker("REEF:STEP:PackTmpCreated");
    assert_eq!(file_names(dir.path(), ".pack.tmp").len(), 1);
    child.send("go");

    // Once locked, no recoverer unlinks the temp file or the named pack.
    child.read_marker("REEF:STEP:PackLockHeld");
    let tmp_names = file_names(dir.path(), ".pack.tmp");
    assert_eq!(tmp_names.len(), 1);
    drop(ObjectCache::open(dir.path()).unwrap());
    assert_eq!(file_names(dir.path(), ".pack.tmp"), tmp_names);
    child.send("go");

    child.read_marker("REEF:STEP:PackRenamed");
    let pack_names = file_names(dir.path(), ".pack");
    assert_eq!(pack_names.len(), 1);
    assert_eq!(
        pack_rows(dir.path()),
        Vec::new(),
        "no row before the rename"
    );
    drop(ObjectCache::open(dir.path()).unwrap());
    assert_eq!(file_names(dir.path(), ".pack"), pack_names);
    assert_eq!(pack_rows(dir.path()), Vec::new());
    child.send("go");

    child.read_marker("REEF:STEP:PackRowCommitted");
    let rows = pack_rows(dir.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, 0, "the live creator's row stays active");
    drop(ObjectCache::open(dir.path()).unwrap());
    assert_eq!(pack_rows(dir.path()), rows);
    assert_eq!(file_names(dir.path(), ".pack"), pack_names);
    child.send("go");

    child.read_marker("REEF:DONE");
    let status = child.finish();
    assert!(status.success(), "creator exited with {status:?}");
    assert_eq!(file_names(dir.path(), ".pack.tmp"), Vec::<String>::new());
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
    let rows = pack_rows(dir.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, 1, "the dropped creator seals its pack");
    common::assert_index_sound(&cache, dir.path());
}

#[test]
fn recovery_unlinks_a_pack_left_as_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(&pseudo_random(32, 1_000));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    let pack_name = file_names(dir.path(), ".pack")[0].clone();
    let stem = pack_name.strip_suffix(".pack").unwrap();
    let pack_path = dir.path().join("packs").join(&pack_name);
    let tmp_path = dir.path().join("packs").join(format!("{stem}.pack.tmp"));
    std::fs::rename(&pack_path, &tmp_path).unwrap();

    // ADR 0128 decision 9: recovery unlinks a `.pack.tmp` whose lock it takes.
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(file_names(dir.path(), ".pack.tmp"), Vec::<String>::new());
    assert_eq!(file_names(dir.path(), ".pack"), Vec::<String>::new());
    assert!(cache.get(&id).unwrap().is_none());
    assert!(cache.stat(&id).unwrap().is_none());
}

fn wait_for_line() {
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line).unwrap();
}

#[test]
#[ignore = "child helper spawned by recovery_never_touches_a_live_pack"]
fn child_hold_pack() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let cache = ObjectCache::open(&dir).unwrap();
    let (_, x_encoding) = blob(&pseudo_random(21, 1_000));
    let (_, y_encoding) = blob(&pseudo_random(22, 1_000));
    cache.insert(&x_encoding, false).unwrap();
    cache.flush().unwrap();
    println!("REEF:READY");
    std::io::stdout().flush().unwrap();
    wait_for_line();
    testing::set_handler(Some(Box::new(|point| {
        if point == HookPoint::AfterAppend {
            println!("REEF:MIDWRITE");
            std::io::stdout().flush().unwrap();
            wait_for_line();
        }
    })));
    cache.insert(&y_encoding, false).unwrap();
    cache.flush().unwrap();
    println!("REEF:CONTINUED");
    std::io::stdout().flush().unwrap();
    wait_for_line();
}

#[test]
#[ignore = "child helper spawned by an_open_racing_pack_creation_never_unlinks_it"]
fn child_pack_creation_steps() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let cache = ObjectCache::open(&dir).unwrap();
    let (_, encoding) = blob(&pseudo_random(31, 1_000));
    testing::set_handler(Some(Box::new(|point| {
        let matched = matches!(
            point,
            HookPoint::PackTmpCreated
                | HookPoint::PackLockHeld
                | HookPoint::PackRenamed
                | HookPoint::PackRowCommitted
        );
        if matched {
            println!("REEF:STEP:{}", point.name());
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line).unwrap();
        }
    })));
    cache.insert(&encoding, false).unwrap();
    cache.flush().unwrap();
    println!("REEF:DONE");
    std::io::stdout().flush().unwrap();
}

/// R4.03 PR 10c: one instance marks an object it has not flushed yet, another clears every mark,
/// and the first flushes. A mark held in a buffer would come back and claim the store holds what
/// it may not.
#[test]
fn a_mark_never_outlives_a_clear_through_another_instance() {
    let dir = tempfile::tempdir().unwrap();
    let marking = ObjectCache::init(dir.path()).unwrap();
    let (id, encoding) = blob(b"only copy");
    marking.insert_local(&encoding, false).unwrap();
    let since = marking.clear_count().unwrap();
    assert!(marking.mark_on_store(&[id], since).unwrap());

    let clearing = ObjectCache::open(dir.path()).unwrap();
    clearing.clear_on_store().unwrap();
    marking.flush().unwrap();

    for cache in [&marking, &clearing] {
        assert!(!cache.stat(&id).unwrap().unwrap().on_store);
    }
}

/// A large mark runs in batches. A clear between two of them takes back the earlier ones and
/// stops the rest.
#[test]
fn a_clear_between_batches_stops_the_marking() {
    let dir = tempfile::tempdir().unwrap();
    let marking = ObjectCache::init(dir.path()).unwrap();
    let ids: Vec<_> = (0..25_000_u32)
        .map(|n| marking.insert(&blob(&n.to_le_bytes()).1, false).unwrap())
        .collect();
    let since = marking.clear_count().unwrap();
    let clearing = ObjectCache::open(dir.path()).unwrap();
    let marked = Arc::new(AtomicUsize::new(0));
    let batches = Arc::clone(&marked);
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::MarkBatchCommitted && batches.fetch_add(1, Ordering::SeqCst) == 0 {
            clearing.clear_on_store().unwrap();
        }
    })));

    let all = marking.mark_on_store(&ids, since).unwrap();

    testing::set_handler(None);
    assert!(!all);
    assert_eq!(marked.load(Ordering::SeqCst), 1, "no batch after the clear");
    assert_eq!(marking.local_only(&ids).unwrap().len(), ids.len());
}

/// The count of clears is in the index: it holds for every instance, and for one opened later.
#[test]
fn a_clear_through_one_instance_refuses_marks_read_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let marking = ObjectCache::init(dir.path()).unwrap();
    let (id, encoding) = blob(b"only copy");
    marking.insert_local(&encoding, false).unwrap();
    // Each clear counts, not only the first.
    marking.clear_on_store().unwrap();
    let before = marking.clear_count().unwrap();

    let after = ObjectCache::open(dir.path())
        .unwrap()
        .clear_on_store()
        .unwrap();

    assert!(!marking.mark_on_store(&[id], before).unwrap());
    assert!(!marking.stat(&id).unwrap().unwrap().on_store);
    assert!(marking.mark_on_store(&[id], after).unwrap());
    assert!(marking.stat(&id).unwrap().unwrap().on_store);
}

/// An index made before the count was kept gets it when it is opened.
#[test]
fn an_index_without_the_clear_count_gets_it() {
    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(b"older");
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    rusqlite::Connection::open(dir.path().join("index.sqlite3"))
        .unwrap()
        .execute_batch("DROP TABLE mark_clears")
        .unwrap();

    let cache = ObjectCache::open(dir.path()).unwrap();

    let since = cache.clear_count().unwrap();
    assert!(cache.mark_on_store(&[id], since).unwrap());
    assert_ne!(cache.clear_on_store().unwrap(), since);
}
