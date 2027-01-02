//! A store that breaks the protocol is refused, not believed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_store_core::names::hash_hex;
use reef_sync::{AttestationQuery, NewAttestation, RefKey, Repository, SyncError};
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

/// A log of one page holding `operation`.
fn one_page(operation: v1::StoreOperation) -> Script {
    Script {
        list_store_operations: Box::new(move |_| {
            ok(v1::ListStoreOperationsResponse {
                operations: vec![operation.clone()],
                next_page_token: String::new(),
                head_sequence: operation.sequence,
                epoch: 1,
            })
        }),
        ..Script::default()
    }
}

/// Every page of the log holds what `page` says, and names a next one.
fn log(page: impl Fn(u64) -> Vec<v1::StoreOperation> + Send + Sync + 'static) -> Script {
    let pages = AtomicU64::new(0);
    Script {
        list_store_operations: Box::new(move |_| {
            let operations = page(pages.fetch_add(1, Ordering::SeqCst));
            let head_sequence = operations.last().map_or(1, |op| op.sequence);
            ok(v1::ListStoreOperationsResponse {
                operations,
                next_page_token: "more".to_owned(),
                head_sequence,
                epoch: 1,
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
    ListNamedRefs,
    ListAttestations,
    ListAttestationsById,
    PutAttestations,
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
        Call::ListNamedRefs => repository
            .list_refs(&["main".to_owned()], &[])
            .await
            .map(drop),
        Call::ListAttestations => repository
            .list_attestations(AttestationQuery::default())
            .await
            .map(drop),
        Call::ListAttestationsById => repository
            .list_attestations(AttestationQuery {
                ids: vec!["0".repeat(64)],
                ..AttestationQuery::default()
            })
            .await
            .map(drop),
        Call::PutAttestations => repository
            .put_attestations(&[NewAttestation {
                attestation: attestation(b"sent"),
                change_ids: Vec::new(),
            }])
            .await
            .map(drop),
    }
}

fn attestation(envelope: &[u8]) -> v1::Attestation {
    v1::Attestation {
        envelope: envelope.to_vec(),
        ..v1::Attestation::default()
    }
}

fn stored(sequence: u64, attestation: v1::Attestation) -> v1::StoredAttestation {
    v1::StoredAttestation {
        attestation: Some(attestation),
        sequence,
        ..v1::StoredAttestation::default()
    }
}

fn linked_to(change_id: &str) -> v1::StoredAttestation {
    v1::StoredAttestation {
        change_ids: vec![change_id.to_owned()],
        ..stored(1, attestation(b"one"))
    }
}

fn attestations(listed: Vec<v1::StoredAttestation>) -> Script {
    Script {
        list_attestations: Box::new(move |_| {
            ok(v1::ListAttestationsResponse {
                attestations: listed.clone(),
                next_page_token: String::new(),
            })
        }),
        ..Script::default()
    }
}

fn acknowledged(envelope: &[u8], attestation: Option<v1::Attestation>) -> v1::StoredAttestation {
    v1::StoredAttestation {
        attestation,
        id: hash_hex(envelope),
        sequence: 1,
        ..v1::StoredAttestation::default()
    }
}

fn acknowledging(rows: Vec<v1::StoredAttestation>) -> Script {
    Script {
        put_attestations: Box::new(move |_| {
            ok(v1::PutAttestationsResponse {
                stored: rows.clone(),
            })
        }),
        ..Script::default()
    }
}

#[expect(clippy::too_many_lines, reason = "one table of answers")]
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
            "a description over the limit",
            Call::ListOperations,
            one_page(v1::StoreOperation {
                description: "d".repeat(1025),
                ..operation(2, REPOSITORY)
            }),
        ),
        (
            "an agent over the limit",
            Call::ListOperations,
            one_page(v1::StoreOperation {
                agent: "a".repeat(257),
                ..operation(2, REPOSITORY)
            }),
        ),
        (
            "a witness over the limit",
            Call::ListAttestations,
            attestations(vec![stored(
                1,
                v1::Attestation {
                    witnesses: vec![v1::Witness {
                        envelope: vec![0; 4097],
                        public_key: Vec::new(),
                    }],
                    ..attestation(b"one")
                },
            )]),
        ),
        (
            "an empty change id",
            Call::ListAttestations,
            attestations(vec![linked_to("")]),
        ),
        (
            "a change id that is not one",
            Call::ListAttestations,
            attestations(vec![linked_to(&"g".repeat(32))]),
        ),
        (
            "attestations out of sequence",
            Call::ListAttestations,
            attestations(vec![
                stored(2, attestation(b"one")),
                stored(2, attestation(b"two")),
            ]),
        ),
        (
            "an attestation that was not asked for",
            Call::ListAttestationsById,
            attestations(vec![stored(1, attestation(b"one"))]),
        ),
        (
            "a ref that was not asked for",
            Call::ListNamedRefs,
            refs(vec![listed_ref("other")], ""),
        ),
        (
            "an acknowledgement of another attestation",
            Call::PutAttestations,
            // It echoes what was sent and names another id.
            acknowledging(vec![acknowledged(b"other", Some(attestation(b"sent")))]),
        ),
        (
            "an acknowledgement of nothing",
            Call::PutAttestations,
            acknowledging(Vec::new()),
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
        // An update that was sent may have been applied, whatever came back.
        let error = match (call, error) {
            (Call::Update, SyncError::OutcomeUnknown { cause }) => *cause,
            (_, error) => error,
        };
        assert!(matches!(error, SyncError::Protocol(_)), "{name}: {error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_acknowledgement_is_read_for_its_ids_alone() {
    ticker();
    // With no attestation, and with one that is not what was sent.
    for unasked in [None, Some(attestation(b"other"))] {
        let fake = Fake::start(acknowledging(vec![acknowledged(b"sent", unasked)])).await;
        let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
        let ids = repository
            .put_attestations(&[NewAttestation {
                attestation: attestation(b"sent"),
                change_ids: Vec::new(),
            }])
            .await
            .expect("acknowledged");
        assert_eq!(ids, [hash_hex(b"sent")]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_store_that_leaves_out_change_ids_is_too_old() {
    ticker();
    let [kept, dropped] = ["1".repeat(32), "2".repeat(32)];
    // A store before revision 4 answers with what it linked: nothing, or what
    // an earlier writer did.
    for answered in [Vec::new(), vec![kept.clone()]] {
        let stored = v1::StoredAttestation {
            change_ids: answered,
            ..acknowledged(b"sent", None)
        };
        let fake = Fake::start(acknowledging(vec![stored])).await;
        let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
        let error = repository
            .put_attestations(&[NewAttestation {
                attestation: attestation(b"sent"),
                change_ids: vec![kept.clone(), dropped.clone()],
            }])
            .await
            .expect_err("no link for one of the ids");
        assert!(matches!(error, SyncError::StoreTooOld), "{error:?}");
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

#[tokio::test(start_paused = true)]
async fn another_name_than_the_one_created_is_refused() {
    ticker();
    let fake = Fake::start(Script {
        create_repository: Box::new(|_| {
            ok(v1::CreateRepositoryResponse {
                repository: crate::fake::repository(0).repository,
                ..v1::CreateRepositoryResponse::default()
            })
        }),
        ..Script::default()
    })
    .await;
    let store = connect(&fake.url, &fake.pin).await;
    let error = store
        .create_repository("another", "")
        .await
        .expect_err("not the one asked for");
    assert!(
        matches!(error, SyncError::WrongRepository { .. }),
        "{error:?}"
    );
}

/// Lists pages of 3 MiB, one after another, without end.
fn endless(answered: std::sync::Arc<AtomicU64>) -> Script {
    let big = || "x".repeat(3 << 20);
    let (ops, listed, sealed) = (
        std::sync::Arc::clone(&answered),
        std::sync::Arc::clone(&answered),
        answered,
    );
    Script {
        list_store_operations: Box::new(move |_| {
            let sequence = ops.fetch_add(1, Ordering::SeqCst) + 2;
            ok(v1::ListStoreOperationsResponse {
                operations: vec![v1::StoreOperation {
                    attributes: [("big".to_owned(), big())].into(),
                    ..operation(sequence, REPOSITORY)
                }],
                next_page_token: more(sequence),
                head_sequence: sequence,
                epoch: 1,
            })
        }),
        list_refs: Box::new(move |_| {
            let page = listed.fetch_add(1, Ordering::SeqCst);
            ok(v1::ListRefsResponse {
                refs: vec![v1::RefState {
                    owner_identity_id: big(),
                    ..listed_ref(&format!("ref-{page}"))
                }],
                head_sequence: 1,
                epoch: 1,
                next_page_token: more(page),
            })
        }),
        list_attestations: Box::new(move |_| {
            let sequence = sealed.fetch_add(1, Ordering::SeqCst) + 1;
            ok(v1::ListAttestationsResponse {
                attestations: vec![stored(
                    sequence,
                    v1::Attestation {
                        public_key: big().into_bytes(),
                        ..attestation(b"one")
                    },
                )],
                next_page_token: more(sequence),
            })
        }),
        ..Script::default()
    }
}

/// Ends the endless listing where a client without a bound would otherwise
/// fill the memory.
fn more(page: u64) -> String {
    if page < 120 {
        "more".to_owned()
    } else {
        String::new()
    }
}

#[tokio::test(start_paused = true)]
async fn a_listing_that_grows_without_end_is_cut_off_by_its_bytes() {
    ticker();
    for call in [Call::ListOperations, Call::ListRefs, Call::ListAttestations] {
        let answered = std::sync::Arc::new(AtomicU64::new(0));
        let fake = Fake::start(endless(std::sync::Arc::clone(&answered))).await;
        let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
        let error = run(call, &repository).await.expect_err("too large");
        assert!(
            matches!(&error, SyncError::Protocol(why) if why.contains("too large")),
            "{error:?}"
        );
        assert!(answered.load(Ordering::SeqCst) <= 90);
    }
}

#[tokio::test(start_paused = true)]
async fn details_that_are_not_base64_are_dropped() {
    ticker();
    // In the headers of a refusal.
    let fake = Fake::start(Script {
        check_objects: Box::new(|_| fail(Status::not_found("no such thing"))),
        poisoned: Some("/CheckObjects"),
        ..Script::default()
    })
    .await;
    let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
    let error = repository
        .check_objects(&[commit(1).0])
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, SyncError::Refused(refusal) if refusal.code == tonic::Code::NotFound),
        "{error:?}"
    );

    // In the trailers of an answer.
    let fake = Fake::start(Script {
        poisoned: Some("/CheckObjects"),
        ..checks(vec![3])
    })
    .await;
    let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
    repository
        .check_objects(&[commit(1).0])
        .await
        .expect("answered");

    // In the trailers of a stream.
    let fake = Fake::start(Script {
        subscribe: Box::new(|_| {
            ok(vec![v1::SubscribeStoreOperationsResponse {
                head_sequence: 1,
                epoch: 1,
                ..v1::SubscribeStoreOperationsResponse::default()
            }])
        }),
        subscribe_ends: true,
        poisoned: Some("/SubscribeStoreOperations"),
        ..Script::default()
    })
    .await;
    let repository = crate::positions::open_with(&fake, std::sync::Arc::default()).await;
    let mut subscription = repository
        .subscribe(None, &[], &[])
        .await
        .expect("subscribed");
    assert!(subscription.next().await.expect("a frame").is_some());
    assert!(subscription.next().await.expect("the end").is_none());
}
