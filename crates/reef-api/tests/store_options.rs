//! R4.01 PR 1 test 2: the store package's build check refuses a
//! `reef.store.v1` method without `(reef.api.v1.access)` or without an
//! `idempotency_level` of `NO_SIDE_EFFECTS` or `IDEMPOTENT` (ADR 0127
//! decision 4), and names every offending method.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

include!("../build_support.rs");

fn fixture() -> prost_reflect::DescriptorPool {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixtures = root.join("tests/fixtures");
    let mut compiler = protox::Compiler::new([root.join("proto"), fixtures]).unwrap();
    compiler
        .include_imports(true)
        .include_source_info(false)
        .open_files(["store_missing_idempotency.proto"])
        .unwrap();
    compiler.descriptor_pool()
}

#[test]
fn a_method_without_idempotency_fails() {
    let error = check_store_methods(&fixture()).unwrap_err();
    assert!(
        error.contains("/reef.store.v1.MissingIdempotencyService/HasAccess"),
        "{error}"
    );
    assert!(error.contains("NO_SIDE_EFFECTS"), "{error}");
}

#[test]
fn a_method_without_access_fails() {
    let error = check_store_methods(&fixture()).unwrap_err();
    assert!(
        error.contains("/reef.store.v1.MissingIdempotencyService/NoAccess"),
        "{error}"
    );
    assert!(error.contains("(reef.api.v1.access)"), "{error}");
}
