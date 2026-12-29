//! A store that breaks the protocol is refused, not believed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_sync::{RefKey, Repository, SyncError};
use tokio::time::Instant;
use tonic::Status;

use crate::fake::{Fake, REPOSITORY, Reply, Script, fail, ok, store_info};
use crate::positions::open;
use crate::support::{bookmark, commit, connect, credential, large_commit, remote, ticker};

fn large() -> Vec<u8> {
    large_commit().1
}

/// A `PutObjects` part answered with `received` bytes held.
fn holds(received: u64) -> Script {
    Script {
        put_objects: Box::new(move |request| {
            ok(v1::PutObjectsResponse {
                parts: vec![v1::PartResult {
                    id: request.parts[0].id.clone(),
                    received,
                    state: 0,
                }],
                ..v1::PutObjectsResponse::default()
            })
        }),
        ..Script::default()
    }
}

fn checks(states: Vec<i32>) -> Script {
    Script {
        check_objects: Box::new(move |_| {
            ok(v1::CheckObjectsResponse {
                states: states.clone(),
                ..v1::CheckObjectsResponse::default()
            })
        }),
        ..Script::default()
    }
}

fn operation(sequence: u64, repository: &str) -> v1::StoreOperation {
    v1::StoreOperation {
        repository_id: repository.to_owned(),
        sequence,
        kind: v1::StoreOperationKind::Refs.into(),
        ..v1::StoreOperation::default()
    }
}

/// Every page of the log holds what `page` says, and names a next one.
fn log(page: impl Fn(u64) -> Vec<v1::StoreOperation> + Send + Sync + 'static) -> Script {
    let pages = AtomicU64::new(0);
    Script {
        list_store_operations: Box::new(move |_| {
            ok(v1::ListStoreOperationsResponse {
                operations: page(pages.fetch_add(1, Ordering::SeqCst)),
                next_page_token: "more".to_owned(),
            })
        }),
        ..Script::default()
    }
}

fn listed_ref(name: &str) -> v1::RefState {
    v1::RefState {
        r#ref: Some(RefKey::Bookmark(name.to_owned()).wire()),
        commit_id: commit(1).0.hex(),
        visibility: v1::Visibility::Shared.into(),
        ..v1::RefState::default()
    }
}

fn refs(listed: Vec<v1::RefState>, token: &'static str) -> Script {
    Script {
        list_refs: Box::new(move |_| {
            ok(v1::ListRefsResponse {
                refs: listed.clone(),
                head_sequence: 1,
                epoch: 1,
                next_page_token: token.to_owned(),
            })
        }),
        ..Script::default()
    }
}

#[derive(Clone, Copy)]
enum Call {
    Check,
    Put,
    PutLarge,
    ListRefs,
    ListOperations,
    Update,
}

async fn run(call: Call, repository: &Repository) -> Result<(), SyncError> {
    let ids = [commit(1).0, commit(2).0];
    match call {
        Call::Check => repository.check_objects(&ids).await.map(drop),
        Call::Put => repository.put_objects(&[commit(1).1]).await.map(drop),
        Call::PutLarge => repository.put_objects(&[large()]).await.map(drop),
        Call::ListRefs => repository.list_refs(&[], &[]).await.map(drop),
        Call::ListOperations => repository.list_store_operations(1).await.map(drop),
        Call::Update => repository
            .update_refs(&[bookmark("main", None, Some(ids[0]))], "", "")
            .await
            .map(drop),
    }
}

fn cases() -> Vec<(&'static str, Call, Script)> {
    let size = large().len() as u64;
    let put = |ids: Vec<Vec<u8>>, states: Vec<i32>| Script {
        put_objects: Box::new(move |_| {
            ok(v1::PutObjectsResponse {
                ids: ids.clone(),
                states: states.clone(),
                ..v1::PutObjectsResponse::default()
            })
        }),
        ..Script::default()
    };
    let other: ObjectId = commit(2).0;
    vec![
        ("too few states", Call::Check, checks(vec![3])),
        ("too many states", Call::Check, checks(vec![3, 3, 3])),
        ("an unspecified state", Call::Check, checks(vec![0, 3])),
        ("an unknown state", Call::Check, checks(vec![9, 3])),
        (
            "another object's id",
            Call::Put,
            put(vec![other.as_bytes().to_vec()], vec![3]),
        ),
        ("no ids", Call::Put, put(Vec::new(), Vec::new())),
        (
            "a stored object missing",
            Call::Put,
            put(vec![commit(1).0.as_bytes().to_vec()], vec![1]),
        ),
        // Whole parts, past the end of the 2.5 MiB object.
        ("received beyond the size", Call::PutLarge, holds(3 << 20)),
        ("received between two parts", Call::PutLarge, holds(5)),
        (
            "everything received, not stored",
            Call::PutLarge,
            holds(size),
        ),
        (
            "a ref listed twice",
            Call::ListRefs,
            refs(vec![listed_ref("main"), listed_ref("main")], ""),
        ),
        (
            "a ref of no name",
            Call::ListRefs,
            refs(vec![v1::RefState::default()], ""),
        ),
        (
            "an empty page before more",
            Call::ListRefs,
            refs(Vec::new(), "more"),
        ),
        (
            "a log that does not advance",
            Call::ListOperations,
            log(|_| vec![operation(2, REPOSITORY)]),
        ),
        (
            "a log that never ends",
            Call::ListOperations,
            log(|page| {
                (0..1000)
                    .map(|n| operation(page * 1000 + n + 2, REPOSITORY))
                    .collect()
            }),
        ),
        (
            "an empty page of operations before more",
            Call::ListOperations,
            log(|_| Vec::new()),
        ),
        (
            "another repository's operation",
            Call::ListOperations,
            log(|_| vec![operation(2, "00000000000000bb")]),
        ),
        (
            "another call's operation",
            Call::Update,
            Script {
                update_refs: Box::new(|_| {
                    ok(v1::UpdateRefsResponse {
                        operation: Some(operation(2, REPOSITORY)),
                        head_sequence: 2,
                        epoch: 1,
                    })
                }),
                ..Script::default()
            },
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn an_answer_the_protocol_does_not_allow_is_refused() {
    ticker();
    for (name, call, script) in cases() {
        let fake = Fake::start(script).await;
        let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
        let error = run(call, &repository).await.expect_err(name);
        assert!(matches!(error, SyncError::Protocol(_)), "{name}: {error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_partial_upload_that_never_grows_is_given_up() {
    // A client that takes this for progress never stops: the store ends it.
    let parts = AtomicU64::new(0);
    let script = Script {
        put_objects: Box::new(move |request| {
            if parts.fetch_add(1, Ordering::SeqCst) < 1000 {
                (holds(0).put_objects)(request)
            } else {
                fail(Status::internal("asked for too long"))
            }
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let started = Instant::now();
    let error = repository.put_objects(&[large()]).await.expect_err("stuck");
    assert!(matches!(error, SyncError::NoProgress(_)), "{error:?}");
    assert!(started.elapsed() <= Duration::from_secs(150));
}

#[tokio::test(start_paused = true)]
async fn an_answer_over_the_message_limit_is_refused() {
    let script = Script {
        check_objects: Box::new(|_| {
            ok(v1::CheckObjectsResponse {
                states: vec![3; 5 << 20],
                ..v1::CheckObjectsResponse::default()
            })
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let error = repository
        .check_objects(&[commit(1).0])
        .await
        .expect_err("too large");
    assert!(
        matches!(&error, SyncError::Refused(r) if r.message.contains("length")),
        "{error:?}"
    );
}

fn advertising(change: fn(&mut v1::GetStoreInfoResponse)) -> Script {
    Script {
        store_info: Box::new(move |_| {
            let mut info = store_info();
            change(&mut info);
            ok(info)
        }),
        ..Script::default()
    }
}

#[tokio::test(start_paused = true)]
async fn advertised_limits_never_exceed_the_protocols_and_never_vanish() {
    ticker();
    let honest = Fake::start(Script::default()).await;
    let protocol = connect(&honest.url, &honest.pin).await.info().limits;
    let greedy = Fake::start(advertising(|info| {
        info.max_object_bytes = u32::MAX;
        info.max_part_bytes = u32::MAX;
        info.max_batch_bytes = u32::MAX;
        info.max_batch_entries = u32::MAX;
        info.max_check_ids = u32::MAX;
    }))
    .await;
    assert_eq!(
        connect(&greedy.url, &greedy.pin).await.info().limits,
        protocol
    );
    let zeroes: [fn(&mut v1::GetStoreInfoResponse); 6] = [
        |info| info.max_object_bytes = 0,
        |info| info.max_part_bytes = 0,
        |info| info.max_batch_bytes = 0,
        |info| info.max_batch_entries = 0,
        |info| info.max_check_ids = 0,
        |info| info.object_formats = vec![2],
    ];
    for zero in zeroes {
        let fake = Fake::start(advertising(zero)).await;
        let remote = remote(&fake.url, &fake.pin);
        let error = reef_sync::Store::connect(&remote, &credential(&remote))
            .await
            .expect_err("unusable limits");
        assert!(matches!(error, SyncError::Protocol(_)), "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_small_check_limit_is_obeyed() {
    let mut script = advertising(|info| info.max_check_ids = 2);
    script.check_objects = Box::new(|request| {
        assert!(request.ids.len() <= 2);
        ok(v1::CheckObjectsResponse {
            states: vec![1; request.ids.len()],
            ..v1::CheckObjectsResponse::default()
        })
    });
    let (_fake, repository) = open(script).await;
    let ids: Vec<ObjectId> = (0..5).map(|n| commit(n).0).collect();
    let states = repository.check_objects(&ids).await.expect("checked");
    assert_eq!(states.len(), 5);
}

#[tokio::test(start_paused = true)]
async fn a_store_that_never_answers_is_given_up() {
    let script = Script {
        check_objects: Box::new(|_| Reply {
            delay: Duration::from_hours(24),
            answer: Ok(v1::CheckObjectsResponse::default()),
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let started = Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(600),
        repository.check_objects(&[commit(1).0]),
    )
    .await
    .expect("given up, not waited for");
    assert!(
        matches!(answer, Err(SyncError::Unavailable(_))),
        "{answer:?}"
    );
    assert!(started.elapsed() <= Duration::from_secs(180));
}

#[tokio::test(start_paused = true)]
async fn a_silent_subscription_ends() {
    let script = Script {
        subscribe: Box::new(|_| ok(Vec::new())),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let mut subscription = repository
        .subscribe(None, &[], &[])
        .await
        .expect("subscribed");
    let next = tokio::time::timeout(Duration::from_secs(600), subscription.next())
        .await
        .expect("ended, not waited for");
    assert!(matches!(next, Err(SyncError::Unavailable(_))), "{next:?}");
}

#[tokio::test(start_paused = true)]
async fn frames_out_of_order_are_refused() {
    for operations in [vec![3, 2], vec![2, 2], vec![9]] {
        let script = Script {
            subscribe: Box::new(move |_| {
                ok(vec![v1::SubscribeStoreOperationsResponse {
                    operations: operations
                        .iter()
                        .map(|&sequence| operation(sequence, REPOSITORY))
                        .collect(),
                    head_sequence: 5,
                    epoch: 1,
                    live: true,
                    ..v1::SubscribeStoreOperationsResponse::default()
                }])
            }),
            ..Script::default()
        };
        let (_fake, repository) = open(script).await;
        let mut subscription = repository
            .subscribe(Some(1), &[], &[])
            .await
            .expect("subscribed");
        let error = subscription.next().await.expect_err("out of order");
        assert!(matches!(error, SyncError::Protocol(_)), "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refusal_that_cannot_be_retried_is_asked_once() {
    let asked = std::sync::Arc::new(AtomicU64::new(0));
    let count = std::sync::Arc::clone(&asked);
    let script = Script {
        check_objects: Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            fail(Status::internal("broken"))
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let error = repository
        .check_objects(&[commit(1).0])
        .await
        .expect_err("refused");
    assert!(matches!(error, SyncError::Refused(_)), "{error:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
