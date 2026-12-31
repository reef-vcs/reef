//! R4.03 PR 10b: the children-first walk a push uploads by.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::collections::HashSet;

use common::{TreeEntry, blob, commit, tree};
use reef_objects::{ObjectId, decode};
use reef_pack::{CacheError, Marks, ObjectCache, Reached};

fn file(name: &str, id: ObjectId, size: u64) -> TreeEntry {
    TreeEntry::File {
        name: name.to_owned(),
        id,
        executable: false,
        size,
    }
}

/// `commits` commits in a line, each with its own file in a subdirectory and
/// one file every commit shares. The encodings are returned, not inserted.
fn history(commits: u8) -> (ObjectId, Vec<(ObjectId, Vec<u8>)>) {
    let mut objects = vec![blob(b"shared")];
    let shared = objects[0].0;
    let mut tip = ObjectId::ROOT_COMMIT;
    for n in 0..commits {
        let own = blob(&[n; 3]);
        let sub = tree(&[file("own", own.0, 3)]);
        let root = tree(&[
            TreeEntry::Dir {
                name: "dir".to_owned(),
                id: sub.0,
            },
            file("shared", shared, 6),
        ]);
        let next = commit(&[tip], &[root.0], b"");
        tip = next.0;
        objects.extend([own, sub, root, next]);
    }
    (tip, objects)
}

#[test]
fn every_object_follows_what_it_references() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (tip, objects) = history(40);
    for (_, encoding) in &objects {
        cache.insert_local(encoding, false).unwrap();
    }

    let order = cache.upload_order(&[tip], Marks::Trust).unwrap().order;

    assert_eq!(order.len(), objects.len());
    let mut before = HashSet::new();
    for Reached { id, .. } in order {
        let encoding = cache.get(&id).unwrap().unwrap();
        for reference in decode(&encoding).unwrap().references() {
            assert!(
                reference == ObjectId::ROOT_COMMIT || before.contains(&reference),
                "{} comes before {}, which it references",
                id.hex(),
                reference.hex()
            );
        }
        before.insert(id);
    }
}

#[test]
fn an_absent_object_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (tip, objects) = history(2);
    let absent = blob(&[1; 3]).0;
    for (id, encoding) in &objects {
        if *id != absent {
            cache.insert_local(encoding, false).unwrap();
        }
    }

    let walked = cache.upload_order(&[tip], Marks::Trust);

    let Err(CacheError::Absent { id, referrer }) = walked else {
        panic!("walked past an absent object: {walked:?}");
    };
    assert_eq!(id, absent);
    // The subdirectory tree of the second commit refers to it.
    assert_eq!(referrer, Some(tree(&[file("own", absent, 3)]).0));
}

#[test]
fn a_marked_object_ends_the_walk_unless_marks_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (first_tip, mut objects) = history(3);
    let own = blob(b"new");
    let root = tree(&[file("new", own.0, 3)]);
    let tip = commit(&[first_tip], &[root.0], b"");
    let marked: Vec<ObjectId> = objects.iter().map(|(id, _)| *id).collect();
    let new = [own.0, root.0, tip.0];
    objects.extend([own, root, tip.clone()]);
    for (_, encoding) in &objects {
        cache.insert_local(encoding, false).unwrap();
    }
    cache
        .mark_on_store(&marked, cache.clear_count().unwrap())
        .unwrap();
    // The ids walked, and those the walk ended at.
    let walk = |marks| -> (Vec<ObjectId>, Vec<ObjectId>) {
        let walk = cache.upload_order(&[tip.0], marks).unwrap();
        let ids = walk.order.into_iter().map(|reached| reached.id).collect();
        (ids, walk.marked)
    };
    let trusting = (new.to_vec(), vec![first_tip]);

    assert_eq!(walk(Marks::Trust), trusting);
    assert_eq!(walk(Marks::Ignore).0.len(), objects.len());
    // Ignoring the marks clears none of them.
    assert_eq!(walk(Marks::Trust), trusting);
}

#[test]
fn a_long_history_is_walked_without_recursion() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let mut tip = ObjectId::ROOT_COMMIT;
    for _ in 0..20_000 {
        tip = cache
            .insert_local(&commit(&[tip], &[ObjectId::EMPTY_TREE], b"").1, false)
            .unwrap();
    }

    // A thread too small for a frame per commit.
    let walked = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn_scoped(scope, || cache.upload_order(&[tip], Marks::Trust).unwrap())
            .unwrap()
            .join()
            .unwrap()
    });

    assert_eq!(walked.order.len(), 20_000);
    assert_eq!(walked.order.last().unwrap().id, tip);
}
