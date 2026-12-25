//! Tests 1 to 4 of R4.03 PR 4: the pinned gear table, the pinned empty tree and empty file,
//! the twelve chunking vectors, and the chunk bounds (ADR 0128 decision 3).

mod common;

use std::collections::BTreeSet;

use common::{
    ChunkVector, ContentRule, GEAR_BLAKE3, chunking_file, gear_blake3, gear_hex,
    load_chunking_json, vector_specs,
};
use reef_objects::chunk::{CHUNK_MAX, GEAR};
use reef_objects::id::ObjectId;
use reef_objects::object::{MAX_BLOB, Object, decode};

const EMPTY_TREE_HEX: &str = "8c78e4dbafd0deac3a94f297ae82b3a4e9e049849699e01bc03f936f6c681c44";
const EMPTY_FILE_HEX: &str = "6486141ccd7b1ec545031f6146f44eb19326518fc0a6a83f41cd7942db602a35";
const HUNDRED_MIB_FILE_HEX: &str =
    "b1c77527fecde86d465a60d8dcc985ba1b755290a49498690da8275d75d49aec";

#[test]
fn the_gear_table_is_pinned() {
    assert_eq!(GEAR[0], 0x7b1b_3697_28e3_10fb);
    assert_eq!(GEAR[1], 0x50de_62fb_77a0_4196);
    assert_eq!(GEAR[2], 0x92bc_107d_200a_e6d0);
    assert_eq!(GEAR[3], 0x7f26_a420_c8d8_b28e);
    assert_eq!(GEAR[255], 0x76fa_2933_408a_0d16);
    assert_eq!(gear_blake3(), GEAR_BLAKE3);
    assert_eq!(
        GEAR_BLAKE3,
        "d4f7b0cfe41ef81e2a19a7cd222f837b959432b19f153fd19961111be2d7ee16"
    );

    // The committed vector file records the whole table and agrees with the build.
    let loaded = load_chunking_json();
    assert_eq!(loaded.gear.len(), 256);
    assert_eq!(loaded.gear, gear_hex());
    assert_eq!(loaded.gear_blake3, GEAR_BLAKE3);
}

#[test]
fn the_empty_tree_and_empty_file_are_pinned() {
    assert_eq!(ObjectId::EMPTY_TREE.hex(), EMPTY_TREE_HEX);
    assert_eq!(ObjectId::EMPTY_TREE, ObjectId::of(&[0x04, 0x00]));
    let mut empty_tree = Vec::new();
    Object::Tree(reef_objects::object::Tree { entries: vec![] }).encode(&mut empty_tree);
    assert_eq!(empty_tree, [0x04, 0x00]);
    assert!(matches!(
        decode(&empty_tree).expect("the empty tree decodes"),
        Object::Tree(tree) if tree.entries.is_empty()
    ));

    // The empty file is one empty blob, encoding `01`.
    assert_eq!(ObjectId::of(&[0x01]).hex(), EMPTY_FILE_HEX);
    assert_eq!(
        EMPTY_FILE_HEX,
        "6486141ccd7b1ec545031f6146f44eb19326518fc0a6a83f41cd7942db602a35"
    );
    assert!(matches!(
        decode(&[0x01]).expect("the empty blob decodes"),
        Object::Blob(content) if content.is_empty()
    ));
}

#[test]
fn the_twelve_chunk_vectors() {
    let computed = chunking_file();
    let loaded = load_chunking_json();
    assert_eq!(
        computed, loaded,
        "chunking.json drifted from the implementation"
    );

    let names: Vec<&str> = loaded.vectors.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "empty",
            "zeros-1",
            "zeros-16384",
            "zeros-16385",
            "zeros-262144",
            "zeros-1048576",
            "seeded-100kib",
            "seeded-1mib",
            "seeded-10mib",
            "seeded-100mib",
            "pair-a",
            "pair-b",
        ]
    );
    assert_eq!(
        loaded
            .vectors
            .iter()
            .map(|v| &v.content)
            .collect::<Vec<_>>(),
        vector_specs().iter().map(|s| &s.rule).collect::<Vec<_>>()
    );

    let load = |name: &str| -> &ChunkVector {
        loaded
            .vectors
            .iter()
            .find(|v| v.name == name)
            .unwrap_or_else(|| panic!("vector {name} is missing"))
    };

    // The empty file is one empty blob, and the FileId is that blob's id.
    let empty = load("empty");
    assert_eq!(empty.length, 0);
    assert_eq!(empty.chunks.len(), 1);
    assert_eq!(empty.chunks[0].length, 0);
    assert_eq!(empty.chunks[0].id, EMPTY_FILE_HEX);
    assert_eq!(empty.lists.len(), 0);
    assert_eq!(empty.file_id, EMPTY_FILE_HEX);
    assert_eq!(empty.file_size, 0);

    // 100 KiB (seed 1): one chunk above MIN with no cut, so a blob.
    let small_seeded = load("seeded-100kib");
    assert_eq!(small_seeded.chunks.len(), 1);
    assert_eq!(small_seeded.chunks[0].length, 102_400);
    assert_eq!(small_seeded.lists.len(), 0);
    assert_eq!(small_seeded.file_id, small_seeded.chunks[0].id);

    // 100 MiB (seed 4): 1,304 chunks under three lists on two levels.
    let largest_seeded = load("seeded-100mib");
    assert_eq!(largest_seeded.length, 100 * 1024 * 1024);
    assert_eq!(largest_seeded.file_id, HUNDRED_MIB_FILE_HEX);
    assert_eq!(
        HUNDRED_MIB_FILE_HEX,
        "b1c77527fecde86d465a60d8dcc985ba1b755290a49498690da8275d75d49aec"
    );
    assert_eq!(largest_seeded.chunks.len(), 1_304);
    assert_eq!(largest_seeded.lists.len(), 3);
    let levels: BTreeSet<u8> = largest_seeded.lists.iter().map(|l| l.level).collect();
    assert_eq!(levels, BTreeSet::from([0, 1]));
    assert_eq!(
        largest_seeded.lists.iter().filter(|l| l.level == 0).count(),
        2
    );
    assert_eq!(
        largest_seeded.lists.iter().filter(|l| l.level == 1).count(),
        1
    );
    assert_eq!(largest_seeded.lists.last().expect("lists").level, 1);
    assert_eq!(largest_seeded.file_size, 100 * 1024 * 1024);

    // The pair shares 64 chunks, 97.2% of M.
    let pair_a = load("pair-a");
    let pair_b = load("pair-b");
    let first_ids: BTreeSet<&str> = pair_a.chunks.iter().map(|c| c.id.as_str()).collect();
    let second_ids: BTreeSet<&str> = pair_b.chunks.iter().map(|c| c.id.as_str()).collect();
    let shared: BTreeSet<&str> = first_ids.intersection(&second_ids).copied().collect();
    assert_eq!(shared.len(), 64);
    let shared_bytes: u64 = pair_a
        .chunks
        .iter()
        .filter(|c| shared.contains(c.id.as_str()))
        .map(|c| c.length)
        .sum();
    let middle = match &pair_a.content {
        ContentRule::Pair { middle_len, .. } => *middle_len,
        other => panic!("pair-a is not a pair: {other:?}"),
    };
    assert_eq!(middle, 5 * 1024 * 1024);
    // Rounded to one decimal place, 97.2% of M.
    let tenths_of_percent = (shared_bytes * 1000 + middle / 2) / middle;
    assert_eq!(
        tenths_of_percent, 972,
        "{shared_bytes} of {middle} bytes shared"
    );
}

#[test]
fn chunk_bounds() {
    let computed = chunking_file();
    for vector in &computed.vectors {
        assert!(!vector.chunks.is_empty(), "{}", vector.name);
        let last = vector.chunks.len() - 1;
        for (index, chunk) in vector.chunks.iter().enumerate() {
            assert!(
                chunk.length <= CHUNK_MAX as u64,
                "{} chunk {index} is {} bytes",
                vector.name,
                chunk.length
            );
            if index < last {
                assert!(
                    (16_385..=CHUNK_MAX as u64).contains(&chunk.length),
                    "{} non-final chunk {index} is {} bytes",
                    vector.name,
                    chunk.length
                );
            } else if vector.length > 0 {
                assert!(chunk.length >= 1, "{} final chunk is empty", vector.name);
            }
        }
        let chunk_total: u64 = vector.chunks.iter().map(|c| c.length).sum();
        assert_eq!(chunk_total, vector.length, "{}", vector.name);
        assert_eq!(vector.file_size, vector.length, "{}", vector.name);
        for list in &vector.lists {
            assert!(
                list.encoding_len <= 41_997,
                "{} level-{} list encoding is {} bytes",
                vector.name,
                list.level,
                list.encoding_len
            );
            assert!(list.level <= 4, "{}", vector.name);
            assert!(list.total_size >= 1, "{}", vector.name);
        }
    }
    // The limits themselves are the ADR's.
    assert_eq!(MAX_BLOB, CHUNK_MAX);
    assert_eq!(CHUNK_MAX, 262_144);
}
