//! Tests 8 and 9 of R4.03 PR 5: checked pairings and claims (ADR 0128 decision 15).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use reef_objects::ObjectId;
use reef_objects::git::{self, GitEntry, GitHash};
use reef_objects::object::{Commit, Entry, EntryValue, Object, Person, Tree};
use reef_pack::{MapKind, ObjectCache, Recorded};

fn git_id(seed: u8) -> [u8; 20] {
    let mut bytes = [0u8; 20];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = seed.wrapping_add(u8::try_from(index).unwrap());
    }
    bytes
}

#[test]
fn the_first_checked_pairing_wins() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let map = cache.git_map();
    let git = git_id(0x10);
    let first = ObjectId::of(&[0x01, b'a']);
    let second = ObjectId::of(&[0x01, b'b']);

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
    let first = ObjectId::of(&[0x01, b'x']);
    let second = ObjectId::of(&[0x01, b'y']);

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
            mode: 0o100_644,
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
