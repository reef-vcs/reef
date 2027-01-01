//! Unit tests of `MemoryStore`'s adapter over `reef-store-core`.

use std::time::Duration;

use reef_api::store::auth::Scope;
use reef_api::store::v1;

use crate::MemoryStore;
use crate::conformance::Tokens;
use crate::conformance::fixtures;
use crate::conformance::suite::{Suite, expect_error};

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

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_v1_path_is_not_implemented_and_an_undeclared_one_is_unknown() {
    let store = MemoryStore::builder()
        .token(READ, Scope::Read)
        .token(WRITE, Scope::Write)
        .token(WRITE_TWO, Scope::Write)
        .token(ADMIN, Scope::Admin)
        .start()
        .await
        .expect("store starts");
    let endpoint = store.endpoint();
    let suite = Suite::connect(&endpoint, &tokens(), Duration::from_secs(10))
        .await
        .expect("suite connects");

    let declared = reef_api::methods().next().expect("a reef.api.v1 method");
    let status = suite
        .call_unknown(declared, ADMIN)
        .await
        .expect_err("a declared reef.api.v1 path is not served yet");
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    let detail = reef_api::error::detail(&status).expect("ErrorDetail");
    assert_eq!(detail.kind, i32::from(reef_api::v1::ErrorKind::Unsupported));
    assert_eq!(detail.reason, reef_api::error::NOT_IMPLEMENTED);
    assert_eq!(
        detail.metadata.get("method").map(String::as_str),
        Some(declared)
    );

    let undeclared = "/reef.api.v1.NoSuchService/Nope";
    let status = suite
        .call_unknown(undeclared, ADMIN)
        .await
        .expect_err("an undeclared path is refused");
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    let detail = reef_api::error::detail(&status).expect("ErrorDetail");
    assert_eq!(detail.kind, i32::from(reef_api::v1::ErrorKind::Unsupported));
    assert_eq!(detail.reason, reef_api::error::UNKNOWN_METHOD);
    assert_eq!(
        detail.metadata.get("method").map(String::as_str),
        Some(undeclared)
    );
    store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_unreferenced_object_quota_refuses_then_clears_on_a_ref() {
    let store = MemoryStore::builder()
        .token(READ, Scope::Read)
        .token(WRITE, Scope::Write)
        .token(WRITE_TWO, Scope::Write)
        .token(ADMIN, Scope::Admin)
        .unreferenced_object_quota(2)
        .start()
        .await
        .expect("store starts");
    let endpoint = store.endpoint();
    let suite = Suite::connect(&endpoint, &tokens(), Duration::from_secs(10))
        .await
        .expect("suite connects");
    let repo = suite.fresh_repo("quota", "main").await.expect("repository");
    let (first, first_enc) = fixtures::empty_commit(1);
    let (second, second_enc) = fixtures::empty_commit(2);
    let (_third, third_enc) = fixtures::empty_commit(3);
    suite
        .put_objects(WRITE, &repo.id, vec![first_enc, second_enc], Vec::new())
        .await
        .expect("two unreferenced objects fit the quota");

    // With two stored objects reached by no ref, the quota refuses.
    let detail = expect_error(
        "PutObjects at the unreferenced-object quota",
        suite
            .put_objects(WRITE, &repo.id, vec![third_enc.clone()], Vec::new())
            .await,
        tonic::Code::ResourceExhausted,
        reef_api::v1::ErrorKind::Unavailable,
        "",
    )
    .expect("the quota refuses");
    assert_eq!(
        detail.metadata.get("limit").map(String::as_str),
        Some("unanchored_objects")
    );
    assert!(detail.metadata.contains_key("retry_after_ms"));

    // A ref to the first commit anchors it, so one unreferenced object is left
    // and a new upload fits again.
    suite
        .update_refs(
            WRITE,
            v1::UpdateRefsRequest {
                repository: repo.id.clone(),
                updates: vec![v1::RefUpdate {
                    r#ref: Some(v1::Ref {
                        name: Some(v1::r#ref::Name::Bookmark("main".to_owned())),
                    }),
                    expected_commit_id: String::new(),
                    new_commit_id: first.hex(),
                    visibility: 0,
                }],
                description: String::new(),
                agent: String::new(),
            },
        )
        .await
        .expect("ref creation");
    let response = suite
        .put_objects(WRITE, &repo.id, vec![third_enc], Vec::new())
        .await
        .expect("PutObjects after a ref frees quota");
    assert_eq!(response.ids.len(), 1);
    let _ = second;
    store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fetch_stream_limit_holds_a_place_while_the_stream_lives() {
    let store = MemoryStore::builder()
        .token(READ, Scope::Read)
        .token(WRITE, Scope::Write)
        .token(WRITE_TWO, Scope::Write)
        .token(ADMIN, Scope::Admin)
        .fetch_streams_per_token(1)
        .start()
        .await
        .expect("store starts");
    let endpoint = store.endpoint();
    let suite = Suite::connect(&endpoint, &tokens(), Duration::from_secs(10))
        .await
        .expect("suite connects");
    let repo = suite
        .fresh_repo("streams", "main")
        .await
        .expect("repository");
    // More than a stream's window, so that an unread stream stays open.
    let blobs: Vec<_> = (0..40_u8)
        .map(|nth| fixtures::blob(&vec![nth; 200 << 10]))
        .collect();
    for some in blobs.chunks(10) {
        let bytes = some.iter().map(|(_, bytes)| bytes.clone()).collect();
        suite
            .put_objects(WRITE, &repo.id, bytes, Vec::new())
            .await
            .expect("an upload");
    }
    let request = v1::FetchObjectsRequest {
        repository: repo.id.clone(),
        ids: blobs.iter().map(|(id, _)| id.as_bytes().to_vec()).collect(),
        closure: 0,
        path_prefixes: Vec::new(),
        have_ids: Vec::new(),
        resume_token: String::new(),
    };
    let first = suite
        .fetch_objects(READ, request.clone())
        .await
        .expect("a stream");
    let detail = expect_error(
        "a second stream of one token",
        suite.fetch_objects(READ, request.clone()).await.map(drop),
        tonic::Code::ResourceExhausted,
        reef_api::v1::ErrorKind::Unavailable,
        "",
    )
    .expect("the limit refuses");
    assert_eq!(
        detail.metadata.get("limit").map(String::as_str),
        Some("fetch_streams_per_token")
    );
    suite
        .fetch_objects(WRITE, request.clone())
        .await
        .expect("another token has its own");
    drop(first);
    let reopened = tokio::time::timeout(Duration::from_secs(5), async {
        while suite.fetch_objects(READ, request.clone()).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(reopened.is_ok(), "a dropped stream kept its place");
    store.shutdown().await;
}
