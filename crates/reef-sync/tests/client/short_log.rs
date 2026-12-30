//! A log that does not reach the repository's head never says that a lost
//! `UpdateRefs` did nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_sync::{RefUpdate, SyncError, Updated};
use tonic::Status;

use crate::fake::{REPOSITORY, Script, fail, ok, repository};
use crate::positions::open;
use crate::support::{bookmark, commit};

/// The two shapes of a call that must not be sent twice over a revert: a
/// move of `main`, and its creation.
pub(crate) fn shapes() -> [(Option<ObjectId>, ObjectId); 2] {
    let (old, new) = (commit(1).0, commit(2).0);
    [(Some(old), new), (None, new)]
}

pub(crate) fn hex(id: Option<ObjectId>) -> String {
    id.map(|id| id.hex()).unwrap_or_default()
}

/// A recorded operation that changed the bookmark `name`.
pub(crate) fn changed(
    sequence: u64,
    name: &str,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
) -> v1::StoreOperation {
    v1::StoreOperation {
        repository_id: REPOSITORY.to_owned(),
        sequence,
        kind: v1::StoreOperationKind::Refs.into(),
        ref_changes: vec![v1::RefChange {
            r#ref: Some(bookmark(name, None, None).key.wire()),
            old_commit_id: hex(old),
            new_commit_id: hex(new),
            visibility: v1::Visibility::Shared.into(),
        }],
        ..v1::StoreOperation::default()
    }
}

pub(crate) fn page(
    head_sequence: u64,
    operations: Vec<v1::StoreOperation>,
) -> v1::ListStoreOperationsResponse {
    v1::ListStoreOperationsResponse {
        operations,
        next_page_token: String::new(),
        head_sequence,
        epoch: 1,
    }
}

/// What a store says after it lost the answer to the first `UpdateRefs`,
/// given while the repository's head was 1.
struct Story {
    /// The head `GetRepository` answers from then on.
    head: u64,
    /// What each reading of the log answers; the last one repeats.
    reads: Vec<v1::ListStoreOperationsResponse>,
}

/// Runs the call against `story`, and returns how it ended and how many
/// times it was sent.
async fn told(
    (old, new): (Option<ObjectId>, ObjectId),
    story: Story,
) -> (Result<Updated, SyncError>, u64) {
    let sent = Arc::new(AtomicU64::new(0));
    let repositories = AtomicU64::new(0);
    let reads = AtomicU64::new(0);
    let count = Arc::clone(&sent);
    let head = story.head;
    let script = Script {
        // The first two answer the opening and the position before the call.
        get_repository: Box::new(move |_| {
            let before = repositories.fetch_add(1, Ordering::SeqCst) < 2;
            ok(repository(if before { 1 } else { head }))
        }),
        update_refs: Box::new(move |_| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return fail(Status::unavailable("lost"));
            }
            ok(v1::UpdateRefsResponse {
                operation: Some(changed(head + 1, "main", old, Some(new))),
                head_sequence: head + 1,
                epoch: 1,
            })
        }),
        list_store_operations: Box::new(move |_| {
            let read = usize::try_from(reads.fetch_add(1, Ordering::SeqCst)).expect("small");
            ok(story.reads[read.min(story.reads.len() - 1)].clone())
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let update: RefUpdate = bookmark("main", old, Some(new));
    let ended = repository.update_refs(&[update], "", "").await;
    (ended, sent.load(Ordering::SeqCst))
}

fn applied_at(ended: &Result<Updated, SyncError>) -> u64 {
    ended
        .as_ref()
        .expect("applied")
        .operation
        .as_ref()
        .expect("an operation")
        .sequence
}

fn unknown(ended: &Result<Updated, SyncError>) -> bool {
    matches!(ended, Err(SyncError::OutcomeUnknown { cause })
        if matches!(**cause, SyncError::NoProgress(_)))
}

fn elsewhere(sequence: u64) -> v1::StoreOperation {
    changed(sequence, "other", None, Some(commit(3).0))
}

#[tokio::test(start_paused = true)]
async fn a_log_that_stops_short_never_has_the_call_sent_again() {
    for shape in shapes() {
        let story = Story {
            head: 3,
            reads: vec![page(1, Vec::new())],
        };
        let (ended, sent) = told(shape, story).await;
        assert!(unknown(&ended), "{ended:?}");
        assert_eq!(sent, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_lags_is_read_again() {
    for (old, new) in shapes() {
        let story = Story {
            head: 3,
            reads: vec![
                page(1, Vec::new()),
                page(
                    3,
                    vec![
                        changed(2, "main", old, Some(new)),
                        changed(3, "main", Some(new), old),
                    ],
                ),
            ],
        };
        let (ended, sent) = told((old, new), story).await;
        assert_eq!(applied_at(&ended), 2);
        assert_eq!(sent, 1);

        let story = Story {
            head: 3,
            reads: vec![page(1, Vec::new()), page(3, vec![elsewhere(2)])],
        };
        let (ended, sent) = told((old, new), story).await;
        assert_eq!(applied_at(&ended), 4);
        assert_eq!(sent, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn an_operation_left_out_below_the_head_does_not_hold_the_call_back() {
    for shape in shapes() {
        let story = Story {
            head: 3,
            reads: vec![page(3, vec![elsewhere(3)])],
        };
        let (ended, sent) = told(shape, story).await;
        assert_eq!(applied_at(&ended), 4);
        assert_eq!(sent, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn an_operation_recorded_between_the_two_reads_is_no_harm() {
    for shape in shapes() {
        let story = Story {
            head: 2,
            reads: vec![page(3, vec![elsewhere(2), elsewhere(3)])],
        };
        let (ended, sent) = told(shape, story).await;
        assert_eq!(applied_at(&ended), 3);
        assert_eq!(sent, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_and_a_revert_landing_between_the_two_reads_are_seen() {
    for (old, new) in shapes() {
        let sent = Arc::new(AtomicU64::new(0));
        let repositories = AtomicU64::new(0);
        // Both land just after whichever of the two reads comes first.
        let landed = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicU64::new(0));
        let (count, flag) = (Arc::clone(&sent), Arc::clone(&landed));
        let read = Arc::clone(&reads);
        let script = Script {
            get_repository: Box::new(move |_| {
                if repositories.fetch_add(1, Ordering::SeqCst) < 2 {
                    return ok(repository(1));
                }
                ok(repository(if flag.swap(true, Ordering::SeqCst) {
                    3
                } else {
                    1
                }))
            }),
            update_refs: Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                fail(Status::unavailable("lost"))
            }),
            list_store_operations: Box::new(move |_| {
                read.fetch_add(1, Ordering::SeqCst);
                if !landed.swap(true, Ordering::SeqCst) {
                    return ok(page(1, Vec::new()));
                }
                ok(page(
                    3,
                    vec![
                        changed(2, "main", old, Some(new)),
                        changed(3, "main", Some(new), old),
                    ],
                ))
            }),
            ..Script::default()
        };
        let (_fake, repository) = open(script).await;
        let ended = repository
            .update_refs(&[bookmark("main", old, Some(new))], "", "")
            .await;
        assert_eq!(applied_at(&ended), 2);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // The head was asked first, so the one reading of the log had both.
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_log_that_says_nothing_of_its_reach_is_never_complete() {
    for shape in shapes() {
        let silent = v1::ListStoreOperationsResponse::default();
        let story = Story {
            head: 1,
            reads: vec![silent],
        };
        let (ended, sent) = told(shape, story).await;
        assert!(unknown(&ended), "{ended:?}");
        assert_eq!(sent, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn what_a_short_log_does_show_counts() {
    for (old, new) in shapes() {
        let ours = changed(2, "main", old, Some(new));
        for short in [
            page(2, vec![ours.clone()]),
            v1::ListStoreOperationsResponse {
                operations: vec![ours.clone()],
                ..v1::ListStoreOperationsResponse::default()
            },
        ] {
            let story = Story {
                head: 3,
                reads: vec![short],
            };
            let (ended, sent) = told((old, new), story).await;
            assert_eq!(applied_at(&ended), 2);
            assert_eq!(sent, 1);
        }
    }
}

/// Another writer moves the ref away and back, then this call lands, and the
/// log stops before it: the move it shows may not be the last word.
#[tokio::test(start_paused = true)]
async fn a_short_log_never_says_another_writer_moved_the_ref() {
    for (old, new) in shapes() {
        let theirs = Some(commit(3).0);
        let away = changed(2, "main", old, theirs);
        let back = changed(3, "main", theirs, old);
        let ours = changed(4, "main", old, Some(new));
        for short in [
            page(2, vec![away.clone()]),
            page(3, vec![away.clone(), back.clone()]),
        ] {
            let story = Story {
                head: 4,
                reads: vec![short],
            };
            let (ended, sent) = told((old, new), story).await;
            assert!(unknown(&ended), "{ended:?}");
            assert_eq!(sent, 1);
        }

        // Read again, the log reaches the call.
        let short = page(2, vec![away.clone()]);
        let story = Story {
            head: 4,
            reads: vec![short.clone(), short, page(4, vec![away, back, ours])],
        };
        let (ended, sent) = told((old, new), story).await;
        assert_eq!(applied_at(&ended), 4);
        assert_eq!(sent, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_page_behind_an_earlier_page_is_refused() {
    let script = Script {
        list_store_operations: Box::new(|request| {
            if request.page_token.is_empty() {
                ok(v1::ListStoreOperationsResponse {
                    next_page_token: "more".to_owned(),
                    ..page(5, vec![elsewhere(2)])
                })
            } else {
                ok(page(4, vec![elsewhere(3)]))
            }
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let error = repository
        .list_store_operations(1)
        .await
        .expect_err("went back");
    assert!(
        matches!(error, SyncError::StoreRolledBack { .. }),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_page_of_the_log_is_checked_like_any_answer() {
    let cases = [
        (page(3, vec![elsewhere(4)]), "after its head"),
        (
            v1::ListStoreOperationsResponse {
                epoch: 2,
                ..page(5, Vec::new())
            },
            "a restored store",
        ),
        (page(1, Vec::new()), "behind the cursor"),
    ];
    for (answer, name) in cases {
        let script = Script {
            get_repository: Box::new(|_| ok(repository(3))),
            list_store_operations: Box::new(move |_| ok(answer.clone())),
            ..Script::default()
        };
        let (_fake, repository) = open(script).await;
        let error = repository
            .list_store_operations(2)
            .await
            .expect_err("refused");
        let expected = match name {
            "after its head" => matches!(error, SyncError::Protocol(_)),
            "a restored store" => matches!(error, SyncError::StoreRestored { epoch: 2 }),
            _ => matches!(error, SyncError::StoreRolledBack { .. }),
        };
        assert!(expected, "{name}: {error:?}");
    }
}
