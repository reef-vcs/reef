//! Issue #702's code follow-ups for `rebuild_index`: bounded resync, sealed-pack evidence,
//! quarantine deduplication and an unlink failure after the index swap.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a failed expectation is the failure report"
)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use common::{blob, inspect_index, pack_rows, pseudo_random};
use reef_objects::ObjectId;
use reef_pack::ObjectCache;
use reef_pack::testing::{self, HookPoint};

// The testing hooks and the resync counter are process-wide; plain `cargo test` runs the tests
// in this binary on one process.
static TEST_STATE: Mutex<()> = Mutex::new(());

struct Serial {
    _guard: MutexGuard<'static, ()>,
}

impl Drop for Serial {
    fn drop(&mut self) {
        testing::set_handler(None);
        testing::set_now_ms(None);
        testing::reset_resync_candidates_hashed();
    }
}

fn serial() -> Serial {
    let guard = TEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    testing::reset_resync_candidates_hashed();
    Serial { _guard: guard }
}

fn only_pack(dir: &Path) -> PathBuf {
    let mut packs: Vec<PathBuf> = std::fs::read_dir(dir.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .collect();
    assert_eq!(packs.len(), 1, "expected one pack file: {packs:?}");
    packs.pop().unwrap()
}

fn damaged_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".pack.damaged"))
        .collect();
    names.sort();
    names
}

fn record_span(dir: &Path, id: &ObjectId) -> (usize, usize) {
    let conn = inspect_index(dir);
    let (offset, stored): (i64, i64) = conn
        .query_row(
            "SELECT o.offset, o.stored FROM objects o WHERE o.id = ?1",
            [id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (
        usize::try_from(offset).unwrap(),
        usize::try_from(stored).unwrap(),
    )
}

const FAKE_HEADER_LEN: usize = 48;

fn fake_header(stored_len: u32, seed: u64) -> [u8; FAKE_HEADER_LEN] {
    let mut header = [0u8; FAKE_HEADER_LEN];
    header[..4].copy_from_slice(&0x524F_424Au32.to_be_bytes());
    header[8..12].copy_from_slice(&(16 * 1024 * 1024u32).to_be_bytes());
    header[12..16].copy_from_slice(&stored_len.to_be_bytes());
    header[16..48].copy_from_slice(&pseudo_random(seed, 32));
    header
}

#[test]
fn resync_does_not_hash_fake_headers_in_a_corrupt_blob() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    // The reviewer's crafted pack: a 250 KiB incompressible blob carrying 1,280 parseable fake
    // record headers, each claiming a 16 MiB payload, followed by 80 real 250 KiB blobs.
    let stride = 200usize;
    let mut content = pseudo_random(901, 250 * 1024);
    let mut fakes = 0u64;
    let mut at = 0usize;
    while at + FAKE_HEADER_LEN <= content.len() {
        let header = fake_header(16 * 1024 * 1024, 902 + fakes);
        content[at..at + FAKE_HEADER_LEN].copy_from_slice(&header);
        at += stride;
        fakes += 1;
    }
    assert!(fakes >= 1_200, "crafted blob has {fakes} fake headers");
    let mut attack_encoding = vec![1u8];
    attack_encoding.extend_from_slice(&content);
    let attacker = ObjectId::of(&attack_encoding);

    let later: Vec<(ObjectId, Vec<u8>)> = (0..80u64)
        .map(|seed| blob(&pseudo_random(1_000 + seed, 250 * 1024)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&attack_encoding, false).unwrap();
        for (_, encoding) in &later {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let (attack_offset, attack_stored) = record_span(dir.path(), &attacker);
    let mut bytes = std::fs::read(&pack).unwrap();
    assert_eq!(
        attack_stored,
        FAKE_HEADER_LEN + attack_encoding.len(),
        "the attacker blob must stay raw so its payload keeps the fake headers"
    );
    // Corrupt one payload byte outside the fake headers: the record still parses but fails its
    // hash, so the rebuild resynchronises through the attacker blob.
    let flip_at = attack_offset + attack_stored - 1;
    bytes[flip_at] ^= 0x40;
    std::fs::write(&pack, bytes).unwrap();

    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed = testing::resync_candidates_hashed();
    assert!(
        hashed <= 4,
        "resync hashed {hashed} candidates; fake headers must be rejected before hashing"
    );
    assert_eq!(
        stats.objects,
        u64::try_from(later.len()).unwrap(),
        "every later verified record must be salvaged"
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    for (id, encoding) in &later {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
    assert!(cache.get(&attacker).unwrap().is_none());
}

#[test]
fn damage_inside_a_sealed_packs_recorded_length_is_quarantined() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..3u64)
        .map(|seed| blob(&pseudo_random(2_000 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    // Seal the pack in the index, as the 256 MiB seal does.
    let rows = pack_rows(dir.path());
    assert_eq!(rows.len(), 1);
    let stem = rows[0].0.clone();
    let conn = inspect_index(dir.path());
    conn.execute("UPDATE packs SET state = 1 WHERE name = ?1", [&stem])
        .unwrap();
    drop(conn);
    let pack = only_pack(dir.path());
    let (offset, _stored) = record_span(dir.path(), &blobs[2].0);
    let mut bytes = std::fs::read(&pack).unwrap();
    assert_eq!(
        u64::try_from(rows[0].2).unwrap(),
        u64::try_from(bytes.len()).unwrap(),
        "the recorded length covers the whole pack"
    );
    bytes[offset + 48 + 100] ^= 0x40; // last record's payload, inside the recorded length
    std::fs::write(&pack, &bytes).unwrap();

    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 2, "the two intact records must be salvaged");
    let damaged = damaged_files(dir.path());
    assert_eq!(
        damaged,
        vec![format!("{stem}.pack.damaged")],
        "damage inside the recorded length must be quarantined, not truncated as a torn tail"
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    for (id, encoding) in &blobs[..2] {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
    assert!(cache.get(&blobs[2].0).unwrap().is_none());
    assert_eq!(
        std::fs::read(dir.path().join("packs").join(&damaged[0])).unwrap(),
        bytes,
        "the quarantined pack keeps its damaged bytes"
    );
}

#[test]
fn a_failed_unlink_after_the_index_swap_still_reports_success() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..2u64)
        .map(|seed| blob(&pseudo_random(3_000 + seed, 1_500)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[3] ^= 0x01; // damage the pack header to force the quarantine path
    std::fs::write(&pack, &bytes).unwrap();
    let packs_dir = dir.path().join("packs");
    let original_mode = std::fs::metadata(&packs_dir).unwrap().permissions().mode();
    let hook_dir = packs_dir.clone();
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::RebuildIndexSwapped {
            std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
    })));
    let result = ObjectCache::rebuild_index(dir.path());
    testing::set_handler(None);
    std::fs::set_permissions(&packs_dir, std::fs::Permissions::from_mode(original_mode)).unwrap();
    let stats = result.expect("an unlink failure after the index swap must not fail the rebuild");
    assert_eq!(stats.objects, 2);
    assert!(
        pack.exists(),
        "the failed unlink leaves the original pack name for recovery"
    );
    let damaged = dir
        .path()
        .join("packs")
        .join(format!("{stem}.pack.damaged"));
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(
        !pack.exists(),
        "recovery removes the row-less leftover pack"
    );
    for (id, encoding) in &blobs {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
    assert!(damaged.exists(), "quarantine evidence survives recovery");
}

#[test]
fn repeated_failed_rebuilds_keep_one_damaged_link() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..2u64)
        .map(|seed| blob(&pseudo_random(4_000 + seed, 1_500)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[3] ^= 0x01; // damaged header forces the quarantine path
    std::fs::write(&pack, &bytes).unwrap();
    let packs_dir = dir.path().join("packs");
    let original_mode = std::fs::metadata(&packs_dir).unwrap().permissions().mode();
    let hook_dir = packs_dir.clone();
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::RebuildQuarantineLinked {
            std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
    })));
    for attempt in 0..3 {
        let result = ObjectCache::rebuild_index(dir.path());
        std::fs::set_permissions(&packs_dir, std::fs::Permissions::from_mode(original_mode))
            .unwrap();
        assert!(
            result.is_err(),
            "attempt {attempt} must fail after the quarantine link"
        );
        assert!(
            pack.exists(),
            "the damaged pack survives failed attempt {attempt}"
        );
        assert_eq!(
            damaged_files(dir.path()),
            vec![format!("{stem}.pack.damaged")],
            "failed attempt {attempt} must not add another .damaged link"
        );
    }
    testing::set_handler(None);
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 2);
    assert_eq!(
        damaged_files(dir.path()),
        vec![format!("{stem}.pack.damaged")]
    );
    assert_eq!(
        std::fs::read(
            dir.path()
                .join("packs")
                .join(format!("{stem}.pack.damaged"))
        )
        .unwrap(),
        bytes
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    for (id, encoding) in &blobs {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
}

#[test]
fn an_existing_damaged_copy_with_equal_contents_is_reused() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(&pseudo_random(4_100, 1_500));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[3] ^= 0x01;
    std::fs::write(&pack, &bytes).unwrap();
    // A separate copy with equal contents (another inode) stands in for a quarantined copy.
    let damaged = dir
        .path()
        .join("packs")
        .join(format!("{stem}.pack.damaged"));
    std::fs::write(&damaged, &bytes).unwrap();
    let packs_dir = dir.path().join("packs");
    let original_mode = std::fs::metadata(&packs_dir).unwrap().permissions().mode();
    let hook_dir = packs_dir.clone();
    testing::set_handler(Some(Box::new(move |point| {
        if point == HookPoint::RebuildQuarantineLinked {
            std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
    })));
    let result = ObjectCache::rebuild_index(dir.path());
    testing::set_handler(None);
    std::fs::set_permissions(&packs_dir, std::fs::Permissions::from_mode(original_mode)).unwrap();
    assert!(result.is_err());
    assert_eq!(
        damaged_files(dir.path()),
        vec![format!("{stem}.pack.damaged")],
        "an identical copied .damaged file must be reused, not duplicated"
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
}

#[test]
fn a_resynced_record_before_a_torn_tail_is_salvaged() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..3u64)
        .map(|seed| blob(&pseudo_random(5_000 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let spans: Vec<(usize, usize)> = blobs
        .iter()
        .map(|(id, _)| record_span(dir.path(), id))
        .collect();
    let pack = only_pack(dir.path());
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[spans[0].0 + 48 + 100] ^= 0x40; // A: bad payload
    bytes.truncate(spans[2].0 + 20); // C: torn inside its header
    std::fs::write(&pack, &bytes).unwrap();
    for name in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
        let _ = std::fs::remove_file(dir.path().join(name));
    }
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed = testing::resync_candidates_hashed();
    assert_eq!(stats.objects, 1, "B must be salvaged");
    assert!(hashed <= 4, "resync hashed {hashed} candidates");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&blobs[1].0).unwrap().as_deref(),
        Some(blobs[1].1.as_slice()),
        "B lost"
    );
}

#[test]
fn a_record_between_two_damaged_ones_is_salvaged() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..4u64)
        .map(|seed| blob(&pseudo_random(5_100 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let spans: Vec<(usize, usize)> = blobs
        .iter()
        .map(|(id, _)| record_span(dir.path(), id))
        .collect();
    let pack = only_pack(dir.path());
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[spans[0].0 + 48 + 100] ^= 0x40; // A: bad payload
    bytes[spans[2].0] ^= 0x01; // C: bad magic
    std::fs::write(&pack, &bytes).unwrap();
    {
        let cache = ObjectCache::open(dir.path()).unwrap();
        assert!(
            cache.get(&blobs[1].0).unwrap().is_some(),
            "B readable before rebuild"
        );
    }
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed = testing::resync_candidates_hashed();
    assert_eq!(stats.objects, 2, "B and D must be salvaged");
    assert!(hashed <= 4, "resync hashed {hashed} candidates");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(cache.get(&blobs[3].0).unwrap().is_some(), "D salvaged");
    assert_eq!(
        cache.get(&blobs[1].0).unwrap().as_deref(),
        Some(blobs[1].1.as_slice()),
        "B lost"
    );
}

#[test]
fn a_resynced_record_before_a_zero_tail_is_salvaged() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let blobs: Vec<(ObjectId, Vec<u8>)> = (0..3u64)
        .map(|seed| blob(&pseudo_random(5_200 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in &blobs {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let spans: Vec<(usize, usize)> = blobs
        .iter()
        .map(|(id, _)| record_span(dir.path(), id))
        .collect();
    let pack = only_pack(dir.path());
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[spans[0].0 + 48 + 100] ^= 0x40; // A: bad payload
    for byte in &mut bytes[spans[2].0..] {
        *byte = 0;
    }
    std::fs::write(&pack, &bytes).unwrap();
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed = testing::resync_candidates_hashed();
    assert_eq!(stats.objects, 1, "B must be salvaged");
    assert!(hashed <= 4, "resync hashed {hashed} candidates");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&blobs[1].0).unwrap().as_deref(),
        Some(blobs[1].1.as_slice()),
        "B lost"
    );
}

fn fake_commit(size: usize, spacing: usize) -> (ObjectId, Vec<u8>) {
    fake_commit_claim(size, spacing, u32::try_from(size / 2).unwrap())
}

fn fake_commit_claim(size: usize, spacing: usize, claim: u32) -> (ObjectId, Vec<u8>) {
    use reef_objects::object::{Commit, Object, Person};

    let mut signature = Vec::with_capacity(size);
    let mut state: u64 = 0x0009_8765_4321;
    while signature.len() + spacing <= size {
        signature.extend_from_slice(&0x524F_424Au32.to_be_bytes());
        signature.extend_from_slice(&[0, 0, 0, 0]);
        signature.extend_from_slice(&claim.to_be_bytes());
        signature.extend_from_slice(&claim.to_be_bytes());
        for _ in 0..(spacing - 16) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            signature.push(u8::try_from(state & 0xff).unwrap());
        }
    }
    let person = Person {
        name: "a",
        email: "a@b",
        millis: 1,
        tz_minutes: 0,
    };
    let mut encoding = Vec::new();
    Object::Commit(Commit {
        parents: vec![ObjectId::ROOT_COMMIT],
        predecessors: Vec::new(),
        trees: vec![ObjectId::EMPTY_TREE],
        labels: Vec::new(),
        change_id: [7; 16],
        description: "x\n",
        author: person.clone(),
        committer: person,
        git_origin: &[],
        signature: &signature,
    })
    .encode(&mut encoding);
    (ObjectId::of(&encoding), encoding)
}

fn chained_fake_commit(size: usize) -> (ObjectId, Vec<u8>) {
    let spacing = 200usize;
    let m = (size / 2) / spacing;
    let claim = u32::try_from(spacing * m - FAKE_HEADER_LEN).unwrap();
    fake_commit_claim(size, spacing, claim)
}

fn big_commit(seed: u64, size: usize) -> (ObjectId, Vec<u8>) {
    use reef_objects::object::{Commit, Object, Person};

    let mut signature = Vec::with_capacity(size);
    let mut state = seed | 1;
    while signature.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        signature.push(u8::try_from(state & 0xff).unwrap());
    }
    let person = Person {
        name: "a",
        email: "a@b",
        millis: 1,
        tz_minutes: 0,
    };
    let mut encoding = Vec::new();
    Object::Commit(Commit {
        parents: vec![ObjectId::ROOT_COMMIT],
        predecessors: Vec::new(),
        trees: vec![ObjectId::EMPTY_TREE],
        labels: Vec::new(),
        change_id: [9; 16],
        description: "big\n",
        author: person.clone(),
        committer: person,
        git_origin: &[],
        signature: &signature,
    })
    .encode(&mut encoding);
    (ObjectId::of(&encoding), encoding)
}

#[test]
fn resync_budget_keeps_a_crafted_commit_carrier_linear() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (commit_id, commit_encoding) = fake_commit(8 * 1024 * 1024, 200);
    let before = blob(&pseudo_random(6_000, 2_000));
    let later: Vec<(ObjectId, Vec<u8>)> = (0..4u64)
        .map(|seed| blob(&pseudo_random(6_100 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&before.1, false).unwrap();
        cache.insert(&commit_encoding, false).unwrap();
        for (_, encoding) in &later {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    let pack_len = u64::try_from(bytes.len()).unwrap();
    let (commit_offset, commit_stored) = record_span(dir.path(), &commit_id);
    assert_eq!(
        commit_stored,
        FAKE_HEADER_LEN + commit_encoding.len(),
        "the crafted commit must stay raw"
    );
    bytes[commit_offset + 48 + 3] ^= 0x40; // one flipped byte in its payload
    std::fs::write(&pack, &bytes).unwrap();

    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed_bytes = testing::resync_bytes_hashed();
    let hashed_candidates = testing::resync_candidates_hashed();
    assert!(
        hashed_bytes <= pack_len.saturating_add(16 * 1024 * 1024),
        "resync hashed {hashed_bytes} bytes for a {pack_len}-byte pack; the budget must cap it"
    );
    assert!(
        hashed_bytes <= pack_len.saturating_mul(4),
        "resync hashed {hashed_bytes} bytes; linear work must stay a small multiple of the {pack_len}-byte pack"
    );
    assert!(
        hashed_candidates <= 32,
        "resync hashed {hashed_candidates} candidates"
    );
    assert_eq!(stats.objects, 5, "every real record must be salvaged");
    assert_eq!(
        damaged_files(dir.path()),
        vec![format!("{stem}.pack.damaged")],
        "the exhausted resync must take the quarantine path"
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&before.0).unwrap().as_deref(),
        Some(before.1.as_slice())
    );
    for (id, encoding) in &later {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
    assert!(cache.get(&commit_id).unwrap().is_none());
}

#[test]
fn chained_fakes_exhaustion_salvages_later_records() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (commit_id, commit_encoding) = chained_fake_commit(4 * 1024 * 1024);
    let before = blob(&pseudo_random(7_000, 2_000));
    let later: Vec<(ObjectId, Vec<u8>)> = (0..4u64)
        .map(|seed| blob(&pseudo_random(7_100 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&before.1, false).unwrap();
        cache.insert(&commit_encoding, false).unwrap();
        for (_, encoding) in &later {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    let pack_len = u64::try_from(bytes.len()).unwrap();
    let (commit_offset, _) = record_span(dir.path(), &commit_id);
    bytes[commit_offset + 48 + 3] ^= 0x40;
    std::fs::write(&pack, &bytes).unwrap();
    {
        let cache = ObjectCache::open(dir.path()).unwrap();
        for (id, _) in &later {
            assert!(cache.get(id).unwrap().is_some(), "readable before rebuild");
        }
    }
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed_bytes = testing::resync_bytes_hashed();
    assert!(
        hashed_bytes <= pack_len.saturating_add(16 * 1024 * 1024 + 48),
        "resync hashed {hashed_bytes} bytes for a {pack_len}-byte pack"
    );
    assert_eq!(
        stats.objects, 5,
        "A and the four later records must be salvaged"
    );
    assert_eq!(
        damaged_files(dir.path()),
        vec![format!("{stem}.pack.damaged")]
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&before.0).unwrap().as_deref(),
        Some(before.1.as_slice())
    );
    for (index, (id, encoding)) in later.iter().enumerate() {
        assert_eq!(
            cache.get(id).unwrap().as_deref(),
            Some(encoding.as_slice()),
            "later record {index} lost"
        );
    }
}

#[test]
fn an_honest_pack_with_a_maximal_damaged_record_salvages_b() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let a_blob = blob(&pseudo_random(7_200, 2_000));
    let b_blob = blob(&pseudo_random(7_201, 2_000));
    let c_blob = blob(&pseudo_random(7_202, 2_000));
    let e_blob = big_commit(7_203, 16 * 1024 * 1024 - 131);
    let g_blob = blob(&pseudo_random(7_204, 2_000));
    let h_blob = blob(&pseudo_random(7_205, 2_000));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in [&a_blob, &b_blob, &c_blob, &e_blob, &g_blob, &h_blob] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let offsets: Vec<(usize, usize)> = [&a_blob, &b_blob, &c_blob, &e_blob, &g_blob, &h_blob]
        .iter()
        .map(|(id, _)| record_span(dir.path(), id))
        .collect();
    let pack = only_pack(dir.path());
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[offsets[0].0 + 48 + 100] ^= 0x40;
    bytes[offsets[2].0] ^= 0x01;
    bytes[offsets[3].0 + 48 + 5_000] ^= 0x40;
    std::fs::write(&pack, &bytes).unwrap();
    {
        let cache = ObjectCache::open(dir.path()).unwrap();
        assert!(
            cache.get(&b_blob.0).unwrap().is_some(),
            "B readable before rebuild"
        );
    }
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 3, "B, G and H must be salvaged");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(cache.get(&g_blob.0).unwrap().is_some(), "G salvaged");
    assert!(cache.get(&h_blob.0).unwrap().is_some(), "H salvaged");
    assert_eq!(
        cache.get(&b_blob.0).unwrap().as_deref(),
        Some(b_blob.1.as_slice()),
        "intact B lost in an honest pack"
    );
}

#[test]
fn an_honest_pack_with_two_large_damaged_records_salvages_b() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let a_blob = blob(&pseudo_random(7_300, 2_000));
    let b_blob = blob(&pseudo_random(7_301, 2_000));
    let c_blob = blob(&pseudo_random(7_302, 2_000));
    let e1_blob = big_commit(7_303, 9 * 1024 * 1024);
    let e2_blob = big_commit(7_304, 9 * 1024 * 1024);
    let g_blob = blob(&pseudo_random(7_305, 2_000));
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for (_, encoding) in [&a_blob, &b_blob, &c_blob, &e1_blob, &e2_blob, &g_blob] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let offsets: Vec<(usize, usize)> = [&a_blob, &b_blob, &c_blob, &e1_blob, &e2_blob, &g_blob]
        .iter()
        .map(|(id, _)| record_span(dir.path(), id))
        .collect();
    let pack = only_pack(dir.path());
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[offsets[0].0 + 48 + 100] ^= 0x40;
    bytes[offsets[2].0] ^= 0x01;
    bytes[offsets[3].0 + 48 + 5_000] ^= 0x40;
    bytes[offsets[4].0 + 48 + 5_000] ^= 0x40;
    std::fs::write(&pack, &bytes).unwrap();
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 2, "B and G must be salvaged");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(cache.get(&g_blob.0).unwrap().is_some(), "G salvaged");
    assert_eq!(
        cache.get(&b_blob.0).unwrap().as_deref(),
        Some(b_blob.1.as_slice()),
        "intact B lost in an honest pack"
    );
}

#[test]
fn a_chained_fifteen_mebibyte_carrier_stays_linear() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (commit_id, commit_encoding) = chained_fake_commit(15 * 1024 * 1024);
    let before = blob(&pseudo_random(7_400, 2_000));
    let later: Vec<(ObjectId, Vec<u8>)> = (0..4u64)
        .map(|seed| blob(&pseudo_random(7_500 + seed, 2_000)))
        .collect();
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&before.1, false).unwrap();
        cache.insert(&commit_encoding, false).unwrap();
        for (_, encoding) in &later {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let pack = only_pack(dir.path());
    let stem = pack.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bytes = std::fs::read(&pack).unwrap();
    let pack_len = u64::try_from(bytes.len()).unwrap();
    let (commit_offset, _) = record_span(dir.path(), &commit_id);
    bytes[commit_offset + 48 + 3] ^= 0x40;
    std::fs::write(&pack, &bytes).unwrap();
    testing::reset_resync_candidates_hashed();
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    let hashed_bytes = testing::resync_bytes_hashed();
    assert!(
        hashed_bytes <= pack_len.saturating_mul(3),
        "resync hashed {hashed_bytes} bytes for a {pack_len}-byte pack; expected about 2-3x"
    );
    assert_eq!(
        stats.objects, 5,
        "A and the four later records must be salvaged"
    );
    assert_eq!(
        damaged_files(dir.path()),
        vec![format!("{stem}.pack.damaged")]
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&before.0).unwrap().as_deref(),
        Some(before.1.as_slice())
    );
    for (id, encoding) in &later {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
    }
}
