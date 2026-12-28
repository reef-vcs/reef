//! Test 8 of R4.03 PR 4, brief decision 3: 200,000 seeded mutations of the object vectors and
//! the round-trip corpus, asserting that `decode` never panics and that every accepted input
//! re-encodes to itself.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test binary: a panic is the failure report"
)]

mod common;

use common::{content, load_objects_json, object_corpus, unhex, vector_specs};
use rand::{RngExt as _, SeedableRng as _};
use rand_chacha::ChaCha8Rng;
use reef_objects::id::Kind;
use reef_objects::object::{Object, decode, kind_of};

const MUTATIONS: usize = 200_000;
const SEED: u64 = 0x0403_2026_1225_5EED;

/// A tree whose entries carry zero-padded modes, so mutations reach the digits.
fn padded_mode_tree() -> Vec<u8> {
    let mut tree = vec![0x04, 2];
    tree.extend_from_slice(b"\x01a\x84");
    tree.extend_from_slice(&[0x24; 32]);
    tree.extend_from_slice(b"\x06040000");
    tree.extend_from_slice(b"\x05a.txt\x81");
    tree.extend_from_slice(&[0x21; 32]);
    tree.extend_from_slice(b"\x06\x070100644");
    assert!(decode(&tree).is_ok(), "the padded-mode seed decodes");
    tree
}

fn mutation_corpus() -> Vec<Vec<u8>> {
    let mut corpus = Vec::new();
    for vector in load_objects_json().objects {
        corpus.push(unhex(&vector.encoding));
    }
    corpus.push(padded_mode_tree());
    for (_name, object) in object_corpus() {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        if !encoding.is_empty() {
            corpus.push(encoding);
        }
    }
    // Every chunking vector contributes its chunk lists, and its first blob (or the empty blob);
    // list encodings are the largest inputs `decode` will see from real files.
    for spec in vector_specs() {
        let data = content(&spec.rule);
        let mut lists = Vec::new();
        let mut first_blob: Option<Vec<u8>> = None;
        {
            let mut writer =
                reef_objects::chunk::FileWriter::new(|_id, encoding: &[u8]| -> Result<(), ()> {
                    match kind_of(encoding).map_err(|_| ())? {
                        Kind::ChunkList => lists.push(encoding.to_vec()),
                        Kind::Blob => {
                            if first_blob.is_none() {
                                first_blob = Some(encoding.to_vec());
                            }
                        }
                        _ => return Err(()),
                    }
                    Ok(())
                });
            writer.write(&data).unwrap();
            let _ = writer.finish().unwrap();
        }
        corpus.extend(lists);
        if let Some(blob) = first_blob {
            corpus.push(blob);
        }
    }
    corpus.retain(|bytes| !bytes.is_empty());
    assert!(
        corpus.len() > 10,
        "the mutation corpus has {} entries",
        corpus.len()
    );
    corpus
}

#[test]
fn decode_mutations() {
    let corpus = mutation_corpus();
    let mut rng = ChaCha8Rng::seed_from_u64(SEED);
    let mut accepted = 0usize;
    for round in 0..MUTATIONS {
        let mut bytes = corpus[round % corpus.len()].clone();
        match rng.random_range(0..4) {
            0 => {
                if bytes.is_empty() {
                    bytes.push(rng.random());
                } else {
                    let at = rng.random_range(0..bytes.len());
                    let bit = rng.random_range(0..8);
                    bytes[at] ^= 1 << bit;
                }
            }
            1 => {
                let at = rng.random_range(0..=bytes.len());
                let value: u8 = if rng.random_range(0..2) == 0 {
                    rng.random()
                } else {
                    [0, 1, 2, 3, 4, 5, 0x7f, 0x80, 0xff][rng.random_range(0..9)]
                };
                bytes.insert(at, value);
            }
            2 => {
                if !bytes.is_empty() {
                    let at = rng.random_range(0..bytes.len());
                    bytes.remove(at);
                }
            }
            _ => {
                if !bytes.is_empty() {
                    let length = rng.random_range(0..bytes.len());
                    bytes.truncate(length);
                }
            }
        }

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode(&bytes)));
        let outcome = outcome.unwrap_or_else(|_| {
            panic!(
                "round {round}: decode panicked on {} bytes: {bytes:02x?}",
                bytes.len()
            )
        });
        if let Ok(object) = outcome {
            accepted += 1;
            let mut reencoded = Vec::new();
            Object::encode(&object, &mut reencoded);
            assert_eq!(
                reencoded, bytes,
                "round {round}: an accepted input did not re-encode to itself"
            );
        }
    }
    assert!(
        accepted > 0,
        "no mutation decodes; the corpus is not exercising valid inputs"
    );
}
