//! The store conformance suite against `MemoryStore` (R4.01, ADR 0127
//! decisions 8, 9 and 16).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_api::store::auth::Scope;
use reef_store_testing::MemoryStore;
use reef_store_testing::conformance::{CASES, Tokens, run};

const READ: &str = "reef_0000000000000001_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS";
const WRITE: &str = "reef_0000000000000002_WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW";
const WRITE_TWO: &str = "reef_0000000000000003_XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2X";
const ADMIN: &str = "reef_0000000000000004_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[tokio::test(flavor = "multi_thread")]
async fn conformance_against_memory_store() {
    let store = MemoryStore::builder()
        .token(READ, Scope::Read)
        .token(WRITE, Scope::Write)
        .token(WRITE_TWO, Scope::Write)
        .token(ADMIN, Scope::Admin)
        .start()
        .await
        .unwrap();
    let endpoint = store.endpoint().with_control(store.control());
    let tokens = Tokens {
        read: READ.to_owned(),
        write: WRITE.to_owned(),
        write_two: WRITE_TWO.to_owned(),
        admin: ADMIN.to_owned(),
    };
    let report = run(&endpoint, &tokens).await;
    for case in &report.cases {
        println!("{}: {}", case.name, case.outcome);
    }
    let names: Vec<&str> = report.cases.iter().map(|case| case.name).collect();
    assert_eq!(names, CASES, "the suite names exactly its 13 cases");
    assert_eq!(report.failed(), 0, "failed cases: {:?}", report.failures());
    assert_eq!(report.skipped(), 0, "skipped cases: {:?}", report.skips());
    assert_eq!(report.passed(), CASES.len());
    assert!(report.is_green());
    store.shutdown().await;
}
