//! Test 5 of R4.03 PR 4: the same file however it is read (ADR 0128 decision 3, brief
//! decision 9).

mod common;

use common::{compute_content, compute_sliced, content, vector_specs};
use rand::{RngExt as _, SeedableRng as _};
use rand_chacha::ChaCha8Rng;

const READ_SIZES: [usize; 6] = [1, 7, 4_096, 65_535, 262_144, 1_048_576];
const RANDOM_SLICINGS: usize = 3;

#[test]
fn the_same_file_however_it_is_read() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x510C_1E00_0000_0403);
    for spec in vector_specs() {
        let data = content(&spec.rule);
        let expected = compute_content(&data);
        assert_eq!(expected.file_size, data.len() as u64, "{}", spec.name);
        assert_eq!(
            expected.chunks.iter().map(|(len, _)| len).sum::<u64>(),
            data.len() as u64,
            "{}",
            spec.name
        );
        assert!(!expected.chunks.is_empty(), "{}", spec.name);
        for &size in &READ_SIZES {
            if size == 1 && spec.name == "seeded-100mib" {
                // Brief decision 9: read size 1 is skipped on the 100 MiB vector.
                continue;
            }
            let got = compute_sliced(&data, || size);
            assert_eq!(got, expected, "{} at read size {size}", spec.name);
        }
        for round in 0..RANDOM_SLICINGS {
            let got = compute_sliced(&data, || rng.random_range(1..=400_000));
            assert_eq!(got, expected, "{} at random slicing {round}", spec.name);
        }
    }
}
