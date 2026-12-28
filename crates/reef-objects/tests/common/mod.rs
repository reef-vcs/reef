//! The pinned vector definitions shared by the tests and `examples/write_vectors.rs`.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "shared by several test binaries and the vector generator, each using part of it"
)]

use std::path::Path;

use reef_objects::chunk::{
    CHUNK_AVG, CHUNK_MAX, CHUNK_MIN, FileWriter, GEAR, GEAR_CONTEXT, MASK_L, MASK_S,
};
use reef_objects::id::{CONTEXT, Kind, ObjectId};
use reef_objects::object::{
    ChunkList, Commit, Entry, EntryValue, GitMode, Object, Person, Tree, decode, kind_of,
};
use serde::{Deserialize, Serialize};

static SUBMODULE20: [u8; 20] = [0x22; 20];
static SUBMODULE32: [u8; 32] = [0x33; 32];

/// The BLAKE3 derive-key context of the test vectors' XOF (ADR 0128 decision 3).
pub const XOF_CONTEXT: &str = "reef-vcs 2026-12-24 test vectors v1";

/// The BLAKE3 of the gear table as 256 little-endian `u64` (ADR 0128 decision 3).
pub const GEAR_BLAKE3: &str = "d4f7b0cfe41ef81e2a19a7cd222f837b959432b19f153fd19961111be2d7ee16";

/// One chunking vector's content rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ContentRule {
    /// `length` zero bytes.
    Zeros {
        /// The length in bytes.
        length: u64,
    },
    /// `Sseed[..length]`.
    Seeded {
        /// Which `Sn` stream.
        seed: u64,
        /// The length in bytes.
        length: u64,
    },
    /// `Sfirst[..first_len] ‖ Smiddle[..middle_len] ‖ Slast[..last_len]`.
    Pair {
        /// The first stream's seed.
        first_seed: u64,
        /// The first stream's length.
        first_len: u64,
        /// The middle stream's seed.
        middle_seed: u64,
        /// The middle stream's length.
        middle_len: u64,
        /// The last stream's seed.
        last_seed: u64,
        /// The last stream's length.
        last_len: u64,
    },
}

/// A named vector.
#[derive(Debug, Clone)]
pub struct VectorSpec {
    /// The vector's name.
    pub name: &'static str,
    /// Its content rule.
    pub rule: ContentRule,
}

/// One chunk blob in the vectors file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkBlob {
    /// The chunk's length in bytes.
    pub length: u64,
    /// The blob object's id, 64 hex digits.
    pub id: String,
}

/// One chunk list in the vectors file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListObject {
    /// The list's level.
    pub level: u8,
    /// Its id, 64 hex digits.
    pub id: String,
    /// The encoding's length in bytes.
    pub encoding_len: usize,
    /// The total size of the content the list covers.
    pub total_size: u64,
}

/// One chunking vector in `chunking.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkVector {
    /// The vector's name.
    pub name: String,
    /// The content rule that reproduces it.
    pub content: ContentRule,
    /// The content's length in bytes.
    pub length: u64,
    /// The chunk blobs, in order.
    pub chunks: Vec<ChunkBlob>,
    /// The chunk lists, in emission order (bottom-up).
    pub lists: Vec<ListObject>,
    /// The `FileId`, 64 hex digits.
    pub file_id: String,
    /// The content's total size in bytes.
    pub file_size: u64,
}

/// The chunker's parameters, as committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parameters {
    /// `CHUNK_MIN`.
    pub chunk_min: usize,
    /// `CHUNK_AVG`.
    pub chunk_avg: usize,
    /// `CHUNK_MAX`.
    pub chunk_max: usize,
    /// `MASK_S` as `0x`-prefixed hex.
    pub mask_s: String,
    /// `MASK_L` as `0x`-prefixed hex.
    pub mask_l: String,
    /// The gear table's derive-key context.
    pub gear_context: String,
    /// The object context.
    pub object_context: String,
    /// The test XOF's derive-key context.
    pub xof_context: String,
}

/// `tests/vectors/chunking.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkingFile {
    /// The chunker's parameters.
    pub parameters: Parameters,
    /// The 256 gear values as `0x`-prefixed hex.
    pub gear: Vec<String>,
    /// BLAKE3 of the gear table as 256 little-endian `u64`.
    pub gear_blake3: String,
    /// The twelve vectors.
    pub vectors: Vec<ChunkVector>,
}

/// One object vector in `objects.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectVector {
    /// The vector's name.
    pub name: String,
    /// The kind's name.
    pub kind: String,
    /// The canonical encoding as hex.
    pub encoding: String,
    /// The object's id, 64 hex digits.
    pub id: String,
}

/// `tests/vectors/objects.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectsFile {
    /// The object corpus.
    pub objects: Vec<ObjectVector>,
}

/// The twelve vectors of ADR 0128 decision 3, in order.
pub fn vector_specs() -> Vec<VectorSpec> {
    const MIB: u64 = 1 << 20;
    vec![
        VectorSpec {
            name: "empty",
            rule: ContentRule::Zeros { length: 0 },
        },
        VectorSpec {
            name: "zeros-1",
            rule: ContentRule::Zeros { length: 1 },
        },
        VectorSpec {
            name: "zeros-16384",
            rule: ContentRule::Zeros { length: 16_384 },
        },
        VectorSpec {
            name: "zeros-16385",
            rule: ContentRule::Zeros { length: 16_385 },
        },
        VectorSpec {
            name: "zeros-262144",
            rule: ContentRule::Zeros { length: 262_144 },
        },
        VectorSpec {
            name: "zeros-1048576",
            rule: ContentRule::Zeros { length: 1_048_576 },
        },
        VectorSpec {
            name: "seeded-100kib",
            rule: ContentRule::Seeded {
                seed: 1,
                length: 100 * 1024,
            },
        },
        VectorSpec {
            name: "seeded-1mib",
            rule: ContentRule::Seeded {
                seed: 2,
                length: MIB,
            },
        },
        VectorSpec {
            name: "seeded-10mib",
            rule: ContentRule::Seeded {
                seed: 3,
                length: 10 * MIB,
            },
        },
        VectorSpec {
            name: "seeded-100mib",
            rule: ContentRule::Seeded {
                seed: 4,
                length: 100 * MIB,
            },
        },
        VectorSpec {
            name: "pair-a",
            rule: ContentRule::Pair {
                first_seed: 6,
                first_len: 3 * MIB,
                middle_seed: 5,
                middle_len: 5 * MIB,
                last_seed: 7,
                last_len: 4 * MIB,
            },
        },
        VectorSpec {
            name: "pair-b",
            rule: ContentRule::Pair {
                first_seed: 8,
                first_len: 4 * MIB,
                middle_seed: 5,
                middle_len: 5 * MIB,
                last_seed: 9,
                last_len: 3 * MIB,
            },
        },
    ]
}

/// `Sn[..length]`: the XOF output of BLAKE3 keyed with [`XOF_CONTEXT`] over `n` as 8
/// little-endian bytes.
pub fn seeded(seed: u64, length: usize) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new_derive_key(XOF_CONTEXT);
    hasher.update(&seed.to_le_bytes());
    let mut reader = hasher.finalize_xof();
    let mut out = vec![0u8; length];
    reader.fill(&mut out);
    out
}

/// The bytes of a content rule.
pub fn content(rule: &ContentRule) -> Vec<u8> {
    match rule {
        ContentRule::Zeros { length } => {
            vec![0u8; usize::try_from(*length).expect("length fits in usize")]
        }
        ContentRule::Seeded { seed, length } => seeded(
            *seed,
            usize::try_from(*length).expect("length fits in usize"),
        ),
        ContentRule::Pair {
            first_seed,
            first_len,
            middle_seed,
            middle_len,
            last_seed,
            last_len,
        } => {
            let mut out = seeded(
                *first_seed,
                usize::try_from(*first_len).expect("length fits in usize"),
            );
            out.extend_from_slice(&seeded(
                *middle_seed,
                usize::try_from(*middle_len).expect("length fits in usize"),
            ));
            out.extend_from_slice(&seeded(
                *last_seed,
                usize::try_from(*last_len).expect("length fits in usize"),
            ));
            out
        }
    }
}

/// What the chunker produced for one content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Computed {
    /// Chunk lengths and blob ids, in order.
    pub chunks: Vec<(u64, ObjectId)>,
    /// Lists: level, id, encoding length, total size, in emission order.
    pub lists: Vec<(u8, ObjectId, usize, u64)>,
    /// The `FileId`.
    pub file_id: ObjectId,
    /// The content's total size.
    pub file_size: u64,
}

/// Runs `data` through [`FileWriter`] in slices of `next()` bytes and records everything it
/// emits. A requested slice is clamped to the bytes remaining; a zero slice means one byte.
pub fn compute_sliced(data: &[u8], mut next: impl FnMut() -> usize) -> Computed {
    let mut chunks = Vec::new();
    let mut lists = Vec::new();
    let mut writer = FileWriter::new(|id, encoding| -> Result<(), ()> {
        match kind_of(encoding).map_err(|_| ())? {
            Kind::Blob => chunks.push(((encoding.len() - 1) as u64, id)),
            Kind::ChunkList => {
                let object = decode(encoding).map_err(|_| ())?;
                let Object::ChunkList(list) = object else {
                    return Err(());
                };
                lists.push((list.level, id, encoding.len(), list.total_size));
            }
            _ => return Err(()),
        }
        Ok(())
    });
    let mut at = 0;
    while at < data.len() {
        let take = next().clamp(1, data.len() - at);
        writer.write(&data[at..at + take]).unwrap();
        at += take;
    }
    let (file_id, file_size) = writer.finish().unwrap();
    Computed {
        chunks,
        lists,
        file_id,
        file_size,
    }
}

/// Runs `data` through [`FileWriter`] in one piece and records everything it emits.
pub fn compute_content(data: &[u8]) -> Computed {
    compute_sliced(data, || data.len().max(1))
}

/// Runs a content rule through the chunker.
pub fn compute(rule: &ContentRule) -> Computed {
    compute_content(&content(rule))
}

fn hex_bytes(bytes: &[u8; 32]) -> String {
    ObjectId::from_bytes(bytes).unwrap().hex()
}

/// The gear table as the vectors file records it.
pub fn gear_hex() -> Vec<String> {
    GEAR.iter().map(|value| format!("0x{value:016x}")).collect()
}

/// BLAKE3 of the gear table as 256 little-endian `u64`, as lowercase hex.
pub fn gear_blake3() -> String {
    let mut bytes = Vec::with_capacity(256 * 8);
    for value in GEAR {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    blake3::hash(&bytes).to_hex().to_string()
}

/// The content of `tests/vectors/chunking.json`, computed from the implementation.
pub fn chunking_file() -> ChunkingFile {
    let vectors = vector_specs()
        .into_iter()
        .map(|spec| {
            let computed = compute(&spec.rule);
            let length = match &spec.rule {
                ContentRule::Zeros { length } | ContentRule::Seeded { length, .. } => *length,
                ContentRule::Pair {
                    first_len,
                    middle_len,
                    last_len,
                    ..
                } => first_len + middle_len + last_len,
            };
            ChunkVector {
                name: spec.name.to_owned(),
                content: spec.rule,
                length,
                chunks: computed
                    .chunks
                    .iter()
                    .map(|(len, id)| ChunkBlob {
                        length: *len,
                        id: hex_bytes(id.as_bytes()),
                    })
                    .collect(),
                lists: computed
                    .lists
                    .iter()
                    .map(|(level, id, encoding_len, total_size)| ListObject {
                        level: *level,
                        id: hex_bytes(id.as_bytes()),
                        encoding_len: *encoding_len,
                        total_size: *total_size,
                    })
                    .collect(),
                file_id: hex_bytes(computed.file_id.as_bytes()),
                file_size: computed.file_size,
            }
        })
        .collect();
    ChunkingFile {
        parameters: Parameters {
            chunk_min: CHUNK_MIN,
            chunk_avg: CHUNK_AVG,
            chunk_max: CHUNK_MAX,
            mask_s: format!("0x{MASK_S:016x}"),
            mask_l: format!("0x{MASK_L:016x}"),
            gear_context: GEAR_CONTEXT.to_owned(),
            object_context: CONTEXT.to_owned(),
            xof_context: XOF_CONTEXT.to_owned(),
        },
        gear: gear_hex(),
        gear_blake3: gear_blake3(),
        vectors,
    }
}

fn fixed_id(tag: u8) -> ObjectId {
    ObjectId::from_bytes(&[tag; 32]).expect("32 bytes")
}

fn git_mode(value: &EntryValue<'_>, bytes: &'static [u8]) -> GitMode<'static> {
    GitMode::new(value, bytes).expect("a git_mode of its entry's type")
}

/// The object corpus of `roundtrip.rs` and `objects.json`: every kind, conflicts with three
/// and five terms with and without labels, a signed commit, a submodule entry and a
/// `git_mode`.
pub fn object_corpus() -> Vec<(&'static str, Object<'static>)> {
    const AUTHOR_NAME: &str = "Ada Lovelace";
    const AUTHOR_EMAIL: &str = "ada@example.com";
    const COMMITTER_NAME: &str = "Grace Hopper";
    const COMMITTER_EMAIL: &str = "grace@example.com";
    let person = |name, email, millis, tz_minutes| Person {
        name,
        email,
        millis,
        tz_minutes,
    };
    let author = person(AUTHOR_NAME, AUTHOR_EMAIL, 1_700_000_000_123, 330);
    let committer = person(COMMITTER_NAME, COMMITTER_EMAIL, 1_700_000_001_456, -300);
    let change_id = [0x44; 16];
    let parent_a = fixed_id(0x51);
    let parent_b = fixed_id(0x52);
    let predecessor = fixed_id(0x53);
    let tree_a = fixed_id(0x61);
    let tree_b = fixed_id(0x62);
    let tree_c = fixed_id(0x63);
    let tree_d = fixed_id(0x64);
    let tree_e = fixed_id(0x65);
    let signature: &'static [u8] =
        b"-----BEGIN SIGNATURE-----\r\nabc123\r\n-----END SIGNATURE-----\r\n";
    let git_origin: &'static [u8] =
        b"tree 8c78e4dbafd0deac3a94f297ae82b3a4e9e049849699e01bc03f936f6c681c44\n\
        author Ada Lovelace <ada@example.com> 1700000000 +0530\n\
        committer Grace Hopper <grace@example.com> 1700000001 -0500\n\nsigned commit\n";
    vec![
        ("blob-empty", Object::Blob(&[])),
        ("blob-hello", Object::Blob(b"hello\n")),
        ("blob-binary", Object::Blob(&[0x00, 0xff, 0x80, 0x7f])),
        ("symlink", Object::Symlink(b"target/path")),
        ("symlink-binary", Object::Symlink(&[0xff, 0x00, 0xfe])),
        (
            "chunk-list-level0",
            Object::ChunkList(ChunkList {
                level: 0,
                total_size: 10,
                children: vec![(fixed_id(0x11), 3), (fixed_id(0x12), 7)],
            }),
        ),
        (
            "chunk-list-level1",
            Object::ChunkList(ChunkList {
                level: 1,
                total_size: 300,
                children: vec![(fixed_id(0x13), 100), (fixed_id(0x14), 200)],
            }),
        ),
        (
            "tree-entries",
            Object::Tree(Tree {
                entries: vec![
                    Entry {
                        name: "a.txt",
                        value: EntryValue::File {
                            id: fixed_id(0x21),
                            executable: false,
                            size: 6,
                        },
                        git_mode: None,
                    },
                    Entry {
                        name: "b.sh",
                        value: EntryValue::File {
                            id: fixed_id(0x22),
                            executable: true,
                            size: 20,
                        },
                        git_mode: None,
                    },
                    Entry {
                        name: "dir",
                        value: EntryValue::Tree(fixed_id(0x23)),
                        git_mode: None,
                    },
                    Entry {
                        name: "dirmode",
                        value: EntryValue::Tree(fixed_id(0x24)),
                        git_mode: Some(git_mode(&EntryValue::Tree(fixed_id(0x24)), b"40755")),
                    },
                    Entry {
                        name: "link",
                        value: EntryValue::Symlink(fixed_id(0x25)),
                        git_mode: None,
                    },
                    Entry {
                        name: "odd.txt",
                        value: EntryValue::File {
                            id: fixed_id(0x26),
                            executable: false,
                            size: 4,
                        },
                        git_mode: Some(git_mode(
                            &EntryValue::File {
                                id: fixed_id(0x26),
                                executable: false,
                                size: 4,
                            },
                            b"100664",
                        )),
                    },
                    Entry {
                        name: "sub",
                        value: EntryValue::GitSubmodule(&SUBMODULE20),
                        git_mode: None,
                    },
                    Entry {
                        name: "sub256",
                        value: EntryValue::GitSubmodule(&SUBMODULE32),
                        git_mode: None,
                    },
                ],
            }),
        ),
        (
            "commit-simple",
            Object::Commit(Commit {
                parents: vec![parent_a],
                predecessors: vec![],
                trees: vec![tree_a],
                labels: vec![],
                change_id,
                description: "initial commit\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-predecessors",
            Object::Commit(Commit {
                parents: vec![parent_a, parent_b],
                predecessors: vec![predecessor, fixed_id(0x54)],
                trees: vec![tree_a],
                labels: vec![],
                change_id: [0x55; 16],
                description: "a merge with predecessors\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-conflict-three-no-labels",
            Object::Commit(Commit {
                parents: vec![parent_a],
                predecessors: vec![predecessor],
                trees: vec![tree_a, tree_b, tree_c],
                labels: vec![],
                change_id: [0x56; 16],
                description: "three terms, no labels\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-conflict-three-labels",
            Object::Commit(Commit {
                parents: vec![parent_a, parent_b],
                predecessors: vec![],
                trees: vec![tree_a, tree_b, tree_c],
                labels: vec!["term-a", "term-b", "term-c"],
                change_id: [0x57; 16],
                description: "three terms, with labels\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-conflict-five-no-labels",
            Object::Commit(Commit {
                parents: vec![parent_a],
                predecessors: vec![],
                trees: vec![tree_a, tree_b, tree_c, tree_d, tree_e],
                labels: vec![],
                change_id: [0x58; 16],
                description: "five terms, no labels\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-conflict-five-labels",
            Object::Commit(Commit {
                parents: vec![parent_a, parent_b],
                predecessors: vec![predecessor],
                trees: vec![tree_a, tree_b, tree_c, tree_d, tree_e],
                labels: vec!["", "α", "middle", "δ", "last"],
                change_id: [0x59; 16],
                description: "five terms, with UTF-8 labels: café\n",
                author: author.clone(),
                committer: committer.clone(),
                git_origin: &[],
                signature: &[],
            }),
        ),
        (
            "commit-signed",
            Object::Commit(Commit {
                parents: vec![parent_a],
                predecessors: vec![predecessor],
                trees: vec![tree_a],
                labels: vec![],
                change_id: [0x5a; 16],
                description: "signed commit\n\nwith a body\n",
                author: person("Zoë Ünicode", "zoe@example.com", -1, 0),
                committer: committer.clone(),
                git_origin,
                signature,
            }),
        ),
    ]
}

/// The content of `tests/vectors/objects.json`, computed from the implementation.
pub fn objects_file() -> ObjectsFile {
    let objects = object_corpus()
        .into_iter()
        .map(|(name, object)| {
            let mut encoding = Vec::new();
            object.encode(&mut encoding);
            let kind = kind_of(&encoding).expect("a corpus encoding has a kind");
            let id = ObjectId::of(&encoding);
            ObjectVector {
                name: name.to_owned(),
                kind: kind_name(kind).to_owned(),
                encoding: hex(&encoding),
                id: hex_bytes(id.as_bytes()),
            }
        })
        .collect();
    ObjectsFile { objects }
}

/// A kind's name in the vectors file.
pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Blob => "blob",
        Kind::ChunkList => "chunk-list",
        Kind::Symlink => "symlink",
        Kind::Tree => "tree",
        Kind::Commit => "commit",
    }
}

/// Lowercase hex of arbitrary bytes.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes hex text of arbitrary length.
pub fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "even hex length");
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let pair = std::str::from_utf8(pair).expect("ascii hex");
        out.push(u8::from_str_radix(pair, 16).expect("hex digits"));
    }
    out
}

/// Decodes a 32-byte object id from hex.
pub fn object_id(text: &str) -> ObjectId {
    ObjectId::from_bytes(&unhex(text)).expect("32-byte id")
}

fn vectors_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors")
}

/// Reads `tests/vectors/chunking.json`.
pub fn load_chunking_json() -> ChunkingFile {
    let path = vectors_dir().join("chunking.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run `cargo run -p reef-objects --example write_vectors`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("chunking.json parses")
}

/// Reads `tests/vectors/objects.json`.
pub fn load_objects_json() -> ObjectsFile {
    let path = vectors_dir().join("objects.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run `cargo run -p reef-objects --example write_vectors`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("objects.json parses")
}
