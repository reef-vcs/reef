//! The store conformance suite against a served store, over the cases whose
//! every call it serves (ADR 0129 decision 17). Each later part adds the cases
//! it can answer.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::sync::Arc;

use reef_api::store::auth::Scope;
use reef_store::testing::ManualClock;
use reef_store::{Seams, Server};
use reef_store_testing::conformance::{Endpoint, Options, Tokens, run_only};
use support::TestServices;
use support::client;
use support::control::ServerControl;
use support::store::TestStore;

const OBJECT_CASES: [&str; 8] = [
    "streams_resume",
    "large_objects_in_parts",
    "partial_uploads_are_per_caller",
    "a_have_skips_an_equal_file",
    "a_resume_after_an_upload_leaves_nothing_out",
    "a_resume_after_a_lost_tree_leaves_nothing_out",
    "a_corrupt_object_is_listed_before_a_token_passes_it",
    "commits_over_the_limits_are_refused",
];

#[tokio::test(flavor = "multi_thread")]
async fn object_cases_pass() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = Arc::new(TestStore::start(&services).await);
    let tokens = Tokens {
        read: client::token(&store.config, Scope::Read).await,
        write: client::token(&store.config, Scope::Write).await,
        write_two: client::token(&store.config, Scope::Write).await,
        admin: client::token(&store.config, Scope::Admin).await,
    };
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default();
    seams.clock = clock.clone();
    let server = Server::start(&store.config, seams).await.unwrap();
    server.store().hooks().poll().await;
    let url = format!("https://{}", server.api_addr());
    let framing = server.store().hooks().framing();
    let endpoint = Endpoint::new(url, server.pin()).with_control(Arc::new(ServerControl {
        clock,
        framing: Some(framing),
        store: Some(store.clone()),
    }));

    let report = run_only(&endpoint, &tokens, &Options::default(), &OBJECT_CASES).await;
    for case in &report.cases {
        println!("{}: {}", case.name, case.outcome);
    }
    let passed: Vec<&str> = report.cases.iter().map(|case| case.name).collect();
    assert_eq!(passed, OBJECT_CASES);
    assert_eq!(report.failed(), 0, "failed: {:?}", report.failures());
    assert_eq!(report.skipped(), 0, "skipped: {:?}", report.skips());
    server.shutdown().await;
}
