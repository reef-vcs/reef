//! Tests 8 and 9 of R4.03 PR 5: checked pairings and claims (ADR 0128 decision 15).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use reef_objects::ObjectId;
use reef_objects::git::{self, GitEntry, GitHash};
use reef_objects::object::{Commit, Entry, EntryValue, GitMode, Object, Person, Tree};
use reef_pack::testing::{self, CrashPoint};
use reef_pack::{MapKind, ObjectCache, Recorded};

fn git_id(seed: u8) -> [u8; 20] {
    let mut bytes = [0u8; 20];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = seed.wrapping_add(u8::try_from(index).unwrap());
    }
    bytes
}

/// Inserts a blob and returns its id.
fn saved(cache: &ObjectCache, content: &[u8]) -> ObjectId {
    cache.insert(&common::blob(content).1, false).unwrap()
}

#[test]
fn the_first_checked_pairing_wins() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let map = cache.git_map();
    let git = git_id(0x10);
    let first = saved(&cache, b"a");
    let second = saved(&cache, b"b");

    assert_eq!(
        map.record_checked(MapKind::File, &git, &first).unwrap(),
        Recorded::New
    );
    assert_eq!(
        map.record_checked(MapKind::File, &git, &first).unwrap(),
        Recorded::Same
    );
    assert_eq!(
        map.record_checked(MapKind::File, &git, &second).unwrap(),
        Recorded::RefusedSecond { kept: first }
    );

    assert_eq!(map.to_reef(MapKind::File, &git).unwrap(), Some(first));
    assert_eq!(
        map.to_git(MapKind::File, &first).unwrap(),
        vec![git.to_vec()]
    );
    assert_eq!(
        map.to_git(MapKind::File, &second).unwrap(),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(map.claims(MapKind::File, &git).unwrap(), vec![second]);

    // Kinds are independent, and a 32-byte SHA-256 git id works too.
    assert_eq!(
        map.record_checked(MapKind::Tree, &git, &second).unwrap(),
        Recorded::New
    );
    let git256 = [0x5a; 32];
    assert_eq!(
        map.record_checked(MapKind::Commit, &git256, &first)
            .unwrap(),
        Recorded::New
    );
    assert_eq!(map.to_reef(MapKind::Commit, &git256).unwrap(), Some(first));
}

#[test]
fn a_claim_never_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let map = cache.git_map();
    let git = git_id(0x40);
    let first = saved(&cache, b"x");
    let second = saved(&cache, b"y");

    map.record_claim(MapKind::Commit, &git, &first).unwrap();
    map.record_claim(MapKind::Commit, &git, &second).unwrap();

    assert_eq!(map.to_reef(MapKind::Commit, &git).unwrap(), None);
    assert_eq!(
        map.to_git(MapKind::Commit, &first).unwrap(),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        map.to_git(MapKind::Commit, &second).unwrap(),
        Vec::<Vec<u8>>::new()
    );
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(map.claims(MapKind::Commit, &git).unwrap(), expected);

    // Checking one pairing resolves through git_map and removes only its own claim.
    assert_eq!(
        map.record_checked(MapKind::Commit, &git, &first).unwrap(),
        Recorded::New
    );
    assert_eq!(map.to_reef(MapKind::Commit, &git).unwrap(), Some(first));
    assert_eq!(
        map.to_git(MapKind::Commit, &first).unwrap(),
        vec![git.to_vec()]
    );
    assert_eq!(map.claims(MapKind::Commit, &git).unwrap(), vec![second]);

    // The second pairing that also checks is refused and stays a claim.
    assert_eq!(
        map.record_checked(MapKind::Commit, &git, &second).unwrap(),
        Recorded::RefusedSecond { kept: first }
    );
    assert_eq!(map.to_reef(MapKind::Commit, &git).unwrap(), Some(first));
    assert_eq!(map.claims(MapKind::Commit, &git).unwrap(), vec![second]);
    assert_eq!(
        map.to_git(MapKind::Commit, &second).unwrap(),
        Vec::<Vec<u8>>::new()
    );
}

fn person() -> Person<'static> {
    Person {
        name: "Ada",
        email: "ada@example.com",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    }
}

#[test]
fn claim_survives_its_own_check_when_checked_before_flush() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (bid, benc) = common::blob(b"hello");
    let blob_git = git::blob_id(GitHash::Sha1, &b"hello"[..]).unwrap();
    let mut tenc = Vec::new();
    Object::Tree(Tree {
        entries: vec![Entry {
            name: "a",
            value: EntryValue::File {
                id: bid,
                executable: false,
                size: 5,
            },
            git_mode: None,
        }],
    })
    .encode(&mut tenc);
    let tid = ObjectId::of(&tenc);
    let tree_git = git::tree_id(
        GitHash::Sha1,
        &[GitEntry {
            name: b"a",
            mode: b"100644",
            id: &blob_git,
        }],
    )
    .unwrap();
    let origin = format!(
        "tree {}\nauthor Ada <ada@example.com> 1700000000 +0000\ncommitter Ada <ada@example.com> 1700000000 +0000\n\nmessage\n",
        git::hex(&tree_git)
    );
    let commit_git = git::commit_id(GitHash::Sha1, origin.as_bytes()).unwrap();
    let mut cenc = Vec::new();
    Object::Commit(Commit {
        parents: vec![ObjectId::ROOT_COMMIT],
        predecessors: vec![],
        trees: vec![tid],
        labels: vec![],
        change_id: [1; 16],
        description: "message\n",
        author: person(),
        committer: person(),
        git_origin: origin.as_bytes(),
        signature: &[],
    })
    .encode(&mut cenc);
    let cid = ObjectId::of(&cenc);
    cache.insert(&benc, false).unwrap();
    cache.insert(&tenc, false).unwrap();
    cache.insert_local(&cenc, false).unwrap();
    assert_eq!(
        cache
            .git_map()
            .record_checked(MapKind::Commit, &commit_git, &cid)
            .unwrap(),
        Recorded::New
    );
    cache.flush().unwrap();
    let claims = cache
        .git_map()
        .claims(MapKind::Commit, &commit_git)
        .unwrap();
    assert!(
        claims.is_empty(),
        "a claim persists after its pairing was checked: {claims:?}"
    );
}

/// The tree is the one `reef-objects`' `git::ids_match_git` pins, with `0100644` and `040000`
/// entries; both ids are real git's.
#[test]
fn a_rebuild_recomputes_gits_id_for_a_tree_with_padded_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (blob_id, blob) = common::blob(b"hello\n");
    let file = EntryValue::File {
        id: blob_id,
        executable: false,
        size: 6,
    };
    let (subtree_id, subtree) = common::tree(&[common::TreeEntry::File {
        name: "x".to_owned(),
        id: blob_id,
        executable: false,
        size: 6,
    }]);
    let directory = EntryValue::Tree(subtree_id);
    let mut root = Vec::new();
    Object::Tree(Tree {
        entries: vec![
            Entry {
                name: "a",
                git_mode: Some(GitMode::new(&directory, b"040000").unwrap()),
                value: directory,
            },
            Entry {
                name: "a.txt",
                git_mode: Some(GitMode::new(&file, b"0100644").unwrap()),
                value: file,
            },
        ],
    })
    .encode(&mut root);
    let root_id = ObjectId::of(&root);
    cache.insert(&blob, false).unwrap();
    cache.insert(&subtree, false).unwrap();
    cache.insert(&root, false).unwrap();
    cache.flush().unwrap();
    drop(cache);

    ObjectCache::rebuild_index(dir.path()).unwrap();

    let cache = ObjectCache::open(dir.path()).unwrap();
    let mut recomputed: Vec<String> = cache
        .git_map()
        .to_git(MapKind::Tree, &root_id)
        .unwrap()
        .iter()
        .map(|id| git::hex(id))
        .collect();
    recomputed.sort();
    assert_eq!(
        recomputed,
        [
            "1833680f6e6be61b1e2edd7117fa9a14167730e5",
            "a70ac3cdaa954d5034d72d66ca03ef230d3977385519d38da2831ad95c42d72d",
        ]
    );
}

/// A migration killed at any point never leaves `git_map` naming an object that was not saved:
/// the rerun would skip converting it.
#[test]
fn a_checked_pairing_never_outlives_a_crash_without_its_object() {
    let (id, _) = common::blob(b"the only copy");
    let points = [
        None,
        Some(CrashPoint::AfterAppend),
        Some(CrashPoint::AfterFdatasync),
        Some(CrashPoint::InsideTransaction),
        Some(CrashPoint::AfterCommit),
    ];
    for point in points {
        let name = point.map_or("before the flush", CrashPoint::name);
        let dir = tempfile::tempdir().unwrap();
        drop(ObjectCache::init(dir.path()).unwrap());
        let child = common::ChildProcess::spawn(
            "child_pair_then_crash",
            &[
                ("REEF_PACK_CHILD_DIR", dir.path().to_str().unwrap()),
                ("REEF_PACK_CHILD_POINT", name),
            ],
        );
        assert!(!child.finish().success(), "the child did not abort: {name}");

        let cache = ObjectCache::open(dir.path()).unwrap();
        let paired = cache.git_map().to_reef(MapKind::File, &git_id(7)).unwrap();
        let present = cache.get(&id).unwrap().is_some();
        assert!(
            paired.is_none() || present,
            "crash {name}: git_map names an object that is not there"
        );
        if point == Some(CrashPoint::AfterCommit) {
            assert_eq!(paired, Some(id), "a committed flush keeps its pairing");
        }
    }
}

#[test]
#[ignore = "child helper spawned by a_checked_pairing_never_outlives_a_crash_without_its_object"]
fn child_pair_then_crash() {
    let Ok(dir) = std::env::var("REEF_PACK_CHILD_DIR") else {
        return;
    };
    let cache = ObjectCache::open(std::path::Path::new(&dir)).unwrap();
    let (_, blob) = common::blob(b"the only copy");
    let id = cache.insert_local(&blob, false).unwrap();
    cache
        .git_map()
        .record_checked(MapKind::File, &git_id(7), &id)
        .unwrap();
    let point = std::env::var("REEF_PACK_CHILD_POINT").unwrap();
    if let Some(point) = CrashPoint::from_name(&point) {
        testing::arm(Some(point));
        let _ = cache.flush();
    } else {
        std::process::abort();
    }
}

/// A lazy fetch brings a commit without its tree. The tree claim is a hint about what to check;
/// it never resolves, and nothing can record the pairing while the tree is absent.
#[test]
fn a_claim_for_an_absent_tree_cannot_become_a_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (blob_id, _) = common::blob(b"not fetched");
    let (tree_id, tree) = common::tree(&[common::TreeEntry::File {
        name: "a".to_owned(),
        id: blob_id,
        executable: false,
        size: 11,
    }]);
    let tree_git = git_id(0x20);
    let origin = format!("tree {}\n\nmessage\n", git::hex(&tree_git));
    let (_, commit) = common::commit(&[ObjectId::ROOT_COMMIT], &[tree_id], origin.as_bytes());
    cache.insert(&commit, false).unwrap();
    cache.flush().unwrap();

    let map = cache.git_map();
    assert_eq!(map.claims(MapKind::Tree, &tree_git).unwrap(), vec![tree_id]);
    assert_eq!(map.to_reef(MapKind::Tree, &tree_git).unwrap(), None);
    map.record_checked(MapKind::Tree, &tree_git, &tree_id)
        .expect_err("the tree is not saved");
    cache.flush().unwrap();
    assert_eq!(map.to_reef(MapKind::Tree, &tree_git).unwrap(), None);

    cache.insert(&tree, false).unwrap();
    assert_eq!(
        map.record_checked(MapKind::Tree, &tree_git, &tree_id)
            .unwrap(),
        Recorded::New
    );
}

#[test]
fn a_pairing_is_dropped_when_its_object_is_collected_before_the_flush() {
    let dir = tempfile::tempdir().unwrap();
    let collector = ObjectCache::init(dir.path()).unwrap();
    let (id, blob) = common::blob(b"collected");
    collector.insert(&blob, false).unwrap();
    collector.flush().unwrap();

    let writer = ObjectCache::open(dir.path()).unwrap();
    writer
        .git_map()
        .record_checked(MapKind::File, &git_id(1), &id)
        .unwrap();
    assert_eq!(collector.gc(&[], i64::MAX).unwrap().deleted, 1);
    writer.flush().unwrap();

    assert_eq!(
        writer.git_map().to_reef(MapKind::File, &git_id(1)).unwrap(),
        None
    );
}

// A row outlives its object, for a cache that drops what it can fetch again. The first
// checked pairing still wins, or a near copy could take its git id.
#[test]
fn a_pairing_whose_object_was_collected_still_wins() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let map = cache.git_map();
    let first = saved(&cache, b"first");
    map.record_checked(MapKind::File, &git_id(1), &first)
        .unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.gc(&[], i64::MAX).unwrap().deleted, 1);
    assert_eq!(cache.get(&first).unwrap(), None);

    let second = saved(&cache, b"second");
    assert_eq!(
        map.record_checked(MapKind::File, &git_id(1), &second)
            .unwrap(),
        Recorded::RefusedSecond { kept: first }
    );
    cache.flush().unwrap();
    assert_eq!(map.to_reef(MapKind::File, &git_id(1)).unwrap(), Some(first));
}

/// `git_exports` (R4.16) is a cache: a row lasts as long as its object, and an index made
/// before the table gets it when it is opened.
#[test]
fn gc_drops_an_export_row_with_its_object() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let kept = saved(&cache, b"kept");
    let gone = saved(&cache, b"gone");
    cache.flush().unwrap();
    drop(cache);
    rusqlite::Connection::open(dir.path().join("index.sqlite3"))
        .unwrap()
        .execute_batch("DROP TABLE git_exports")
        .unwrap();

    let cache = ObjectCache::open(dir.path()).unwrap();
    let rows = [
        (MapKind::File, kept, vec![1; 20]),
        (MapKind::File, gone, vec![2; 20]),
    ];
    cache.remember_exports(&rows).unwrap();
    let again = [(MapKind::File, kept, vec![3; 32])];
    cache.remember_exports(&again).unwrap();
    cache.gc(&[kept], i64::MAX).unwrap();
    assert_eq!(cache.exported(MapKind::File, &gone).unwrap(), None);
    assert_eq!(
        cache.exported(MapKind::File, &kept).unwrap(),
        Some(vec![3; 32])
    );
}
