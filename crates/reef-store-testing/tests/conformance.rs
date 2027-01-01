//! The store conformance suite against `MemoryStore` (R4.01, ADR 0127
//! decisions 8, 9 and 16).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_api::store::auth::Scope;
use reef_store_testing::MemoryStore;
use reef_store_testing::conformance::{CASES, Endpoint, Tokens, run};

const READ: &str = "reef_0000000000000001_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS";
const WRITE: &str = "reef_0000000000000002_WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW";
const WRITE_TWO: &str = "reef_0000000000000003_XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2X";
const ADMIN: &str = "reef_0000000000000004_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn tokens() -> Tokens {
    Tokens {
        read: READ.to_owned(),
        write: WRITE.to_owned(),
        write_two: WRITE_TWO.to_owned(),
        admin: ADMIN.to_owned(),
    }
}

async fn start_store() -> MemoryStore {
    MemoryStore::builder()
        .token(READ, Scope::Read)
        .token(WRITE, Scope::Write)
        .token(WRITE_TWO, Scope::Write)
        .token(ADMIN, Scope::Admin)
        .start()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn conformance_against_memory_store() {
    let store = start_store().await;
    let endpoint = store.endpoint().with_control(store.control());
    let report = run(&endpoint, &tokens()).await;
    for case in &report.cases {
        println!("{}: {}", case.name, case.outcome);
    }
    let names: Vec<&str> = report.cases.iter().map(|case| case.name).collect();
    assert_eq!(names, CASES, "the suite names exactly its 23 cases");
    assert_eq!(report.failed(), 0, "failed cases: {:?}", report.failures());
    assert_eq!(report.skipped(), 0, "skipped cases: {:?}", report.skips());
    assert_eq!(report.passed(), CASES.len());
    assert!(report.is_green());
    store.shutdown().await;
}

/// Without hooks the hook-free assertions still run, and only the
/// hook-dependent parts of the nine affected cases report skipped.
#[tokio::test(flavor = "multi_thread")]
async fn conformance_without_hooks_runs_hook_free_assertions() {
    let store = start_store().await;
    let wired = store.endpoint();
    let endpoint = Endpoint::new(wired.url, wired.pin);
    let report = run(&endpoint, &tokens()).await;
    for case in &report.cases {
        println!("{}: {}", case.name, case.outcome);
    }
    assert_eq!(report.failed(), 0, "failed cases: {:?}", report.failures());
    assert_eq!(report.skipped(), 9, "skipped cases: {:?}", report.skips());
    assert_eq!(report.passed(), 14);
    assert!(!report.is_green());
    let skipped: Vec<&str> = report.skips().iter().map(|(name, _)| *name).collect();
    assert_eq!(
        skipped,
        [
            "every_reason_is_reachable",
            "streams_resume",
            "subscriptions",
            "retained_until_is_a_day_ahead",
            "anchored_outlives_its_ref_by_the_window",
            "a_reader_may_confirm",
            "a_resume_after_an_upload_leaves_nothing_out",
            "a_resume_after_a_lost_tree_leaves_nothing_out",
            "a_corrupt_object_is_listed_before_a_token_passes_it",
        ]
    );
    store.shutdown().await;
}
