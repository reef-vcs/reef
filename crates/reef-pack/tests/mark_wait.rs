//! How long others wait for the object index while a large first push is marked. A
//! measurement, not a check: run it with `cargo test --release -p reef-pack --test mark_wait --
//! --ignored --nocapture`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::blob;
use reef_pack::ObjectCache;

const OBJECTS: u64 = 1_000_000;

#[test]
#[ignore = "a measurement over a million objects"]
fn the_wait_beside_a_large_mark() {
    let dir = tempfile::tempdir().unwrap();
    let marking = ObjectCache::init(dir.path()).unwrap();
    let ids: Vec<_> = (0..OBJECTS)
        .map(|n| marking.insert(&blob(&n.to_le_bytes()).1, false).unwrap())
        .collect();
    marking.flush().unwrap();
    let beside = ObjectCache::open(dir.path()).unwrap();
    let done = AtomicBool::new(false);

    std::thread::scope(|scope| {
        // A reader on the marking instance.
        let reader = scope.spawn(|| {
            let mut longest = Duration::ZERO;
            while !done.load(Ordering::SeqCst) {
                let started = Instant::now();
                marking.stat(&ids[0]).unwrap().unwrap();
                longest = longest.max(started.elapsed());
                std::thread::sleep(Duration::from_millis(1));
            }
            longest
        });
        // A writer through another instance, which waits on SQLite's write lock.
        let writer = scope.spawn(|| {
            let (mut longest, mut failed) = (Duration::ZERO, Vec::new());
            let mut n = OBJECTS;
            while !done.load(Ordering::SeqCst) {
                n += 1;
                let started = Instant::now();
                let written = beside
                    .insert(&blob(&n.to_le_bytes()).1, false)
                    .and_then(|_| beside.flush());
                longest = longest.max(started.elapsed());
                if let Err(error) = written {
                    failed.push(error.to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            (longest, failed)
        });
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        let since = marking.clear_count().unwrap();
        assert!(marking.mark_on_store(&ids, since).unwrap());
        let took = started.elapsed();
        done.store(true, Ordering::SeqCst);
        let read = reader.join().unwrap();
        let (wrote, failed) = writer.join().unwrap();
        println!("marking {OBJECTS} objects took {took:?}");
        println!("longest stat on the marking instance: {read:?}");
        println!("longest insert and flush through a second instance: {wrote:?}");
        println!("failed writes through the second instance: {failed:?}");
    });
}
