//! Tests 8 and 9 of R4.03 PR 5: checked pairings and claims (ADR 0128 decision 15).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use reef_objects::ObjectId;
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
