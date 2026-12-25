//! Builds the `FastCDC` gear table from its derive-key context (ADR 0128 decision 3, brief
//! decision 5). The table is part of every file's identity, so it is generated from the
//! record's context rather than pasted, and `tests/vectors.rs` pins its values.

#![allow(
    clippy::expect_used,
    reason = "a build script has no caller to return an error to; a failure panics"
)]

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

/// `GEAR_CONTEXT` in `src/chunk.rs`; both are pinned by the vector test.
const GEAR_CONTEXT: &str = "reef-vcs 2026-12-24 fastcdc gear v1";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let mut table = String::from("[\n");
    for byte in 0u8..=255 {
        let derived = blake3::derive_key(GEAR_CONTEXT, &[byte]);
        let mut first = [0u8; 8];
        first.copy_from_slice(&derived[..8]);
        let value = u64::from_le_bytes(first);
        let digits = format!("{value:016x}");
        let _ = writeln!(
            table,
            "    0x{}_{}_{}_{},",
            &digits[0..4],
            &digits[4..8],
            &digits[8..12],
            &digits[12..16]
        );
    }
    table.push_str("]\n");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    fs::write(out_dir.join("gear.rs"), table).expect("writing gear.rs");
}
