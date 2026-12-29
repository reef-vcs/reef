//! The `subscriptions` and `log_reach` cases (ADR 0127 decision 13).

use std::time::{Duration, Instant};

use reef_api::store::v1;
use tokio::time::timeout;

use crate::conformance::fixtures;
use crate::conformance::limits;
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, finish, need, ok};

async fn update_bookmark(
    suite: &Suite,
    repo: &str,
    bookmark: &str,
    expected: &str,
    new: &str,
) -> Result<v1::UpdateRefsResponse, tonic::Status> {
    suite
        .update_refs(
            &suite.tokens.write,
            v1::UpdateRefsRequest {
                repository: repo.to_owned(),
                updates: vec![v1::RefUpdate {
                    r#ref: Some(v1::Ref {
                        name: Some(v1::r#ref::Name::Bookmark(bookmark.to_owned())),
                    }),
                    expected_commit_id: expected.to_owned(),
                    new_commit_id: new.to_owned(),
                    visibility: 0,
                }],
                description: String::new(),
                agent: String::new(),
            },
        )
        .await
}

/// The next frame, or a failure after 16 s.
async fn frame(
    suite: &Suite,
    stream: &mut tonic::Streaming<v1::SubscribeStoreOperationsResponse>,
) -> Result<v1::SubscribeStoreOperationsResponse, CaseError> {
    match timeout(Duration::from_secs(16), suite.next_frame(stream)).await {
        Ok(result) => need(result?, "the subscription ended before a frame"),
        Err(_) => Err(CaseError::failed("no subscription frame within 16 s")),
    }
}

/// Writes whose operations are over 4 MiB together are listed in pages a
/// client can decode (`messages_fit`).
pub(crate) async fn large_log_fits(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("large-log", "").await?;
    let (commit, encoding) = fixtures::empty_commit(0x04);
    ok(
        "PutObjects of one commit",
        suite
            .put_objects(&suite.tokens.write, &repo.id, vec![encoding], Vec::new())
            .await,
    )?;
    // 14 operations of 1,000 names of 238 bytes are about 4.2 MiB. Ten are
    // some 5 KiB over a page, so a store that cuts later than that puts ten
    // on one.
    let filler = "x".repeat(229);
    let mut written = Vec::new();
    for call in 0..14 {
        let updates = (0..1_000)
            .map(|name| v1::RefUpdate {
                r#ref: Some(v1::Ref {
                    name: Some(v1::r#ref::Name::Bookmark(format!(
                        "{call:03}-{name:04}-{filler}"
                    ))),
                }),
                expected_commit_id: String::new(),
                new_commit_id: commit.hex(),
                visibility: 0,
            })
            .collect();
        let response = ok(
            "UpdateRefs of 1,000 long names",
            suite
                .update_refs(
                    &suite.tokens.write,
                    v1::UpdateRefsRequest {
                        repository: repo.id.clone(),
                        updates,
                        description: String::new(),
                        agent: String::new(),
                    },
                )
                .await,
        )?;
        written.push(need(response.operation, "UpdateRefs answered no operation")?.sequence);
    }

    // From the start, and from where ten are left, so that a store whose
    // page holds nine of them has one over.
    let before_first = written.first().map_or(0, |first: &u64| first - 1);
    for (after_sequence, expected) in [(before_first, &written[..]), (written[3], &written[4..])] {
        let mut listed = Vec::new();
        let mut page_token = String::new();
        loop {
            let page = ok(
                "ListStoreOperations of a log over 4 MiB",
                suite
                    .list_store_operations(
                        &suite.tokens.read,
                        v1::ListStoreOperationsRequest {
                            repository: repo.id.clone(),
                            after_sequence,
                            page_size: 0,
                            page_token,
                        },
                    )
                    .await,
            )?;
            ensure(
                !page.operations.is_empty(),
                "a page of the large log is empty",
            )?;
            let bytes: usize = page
                .operations
                .iter()
                .map(prost::Message::encoded_len)
                .sum();
            ensure(
                bytes <= limits::MAX_BATCH_BYTES,
                format!("a page of the log holds {bytes} bytes of operations"),
            )?;
            listed.extend(page.operations.iter().map(|op| op.sequence));
            page_token = page.next_page_token;
            if page_token.is_empty() {
                break;
            }
            ensure(
                listed.last() == Some(&page.head_sequence),
                "a cut page does not reach exactly its last operation",
            )?;
            ensure(listed.len() < expected.len(), "the listing does not end")?;
        }
        ensure(
            listed == expected,
            format!("the pages list {listed:?}, not {expected:?}"),
        )?;
    }
    Ok(())
}

/// `subscriptions`: replay after a sequence then live, filters, a keepalive
/// within 15 s from the store clock, `TOO_FAR_BEHIND` beyond 10,000 at
/// subscribe time and mid-stream, and `STORE_RESTORED` after a restore.
pub(crate) async fn subscriptions(suite: &Suite) -> Result<(), CaseError> {
    let read = &suite.tokens.read;
    let write = &suite.tokens.write;
    let repo = suite.fresh_repo("subs", "main").await?;
    let epoch = ok("GetStoreInfo", suite.get_store_info(read).await)?.epoch;
    let (c1, enc1) = fixtures::empty_commit(0x01);
    let (c2, enc2) = fixtures::empty_commit(0x02);
    ok(
        "PutObjects of two commits",
        suite
            .put_objects(write, &repo.id, vec![enc1, enc2], Vec::new())
            .await,
    )?;
    let one = ok(
        "UpdateRefs a",
        update_bookmark(suite, &repo.id, "a", "", &c1.hex()).await,
    )?;
    let two = ok(
        "UpdateRefs b",
        update_bookmark(suite, &repo.id, "b", "", &c2.hex()).await,
    )?;
    ensure(
        one.operation.is_some() && two.operation.is_some(),
        "preparing the subscription log recorded no operation",
    )?;

    // Replay after a sequence, then live. Hook-free.
    {
        let mut stream = ok(
            "SubscribeStoreOperations replay",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: Some(1),
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: Some(epoch),
                    },
                )
                .await,
        )?;
        let replay = frame(suite, &mut stream).await?;
        let sequences: Vec<u64> = replay.operations.iter().map(|op| op.sequence).collect();
        ensure(
            !replay.live && sequences == vec![2, 3] && replay.head_sequence == 3,
            format!(
                "replay frame live={} sequences={sequences:?} head={}",
                replay.live, replay.head_sequence
            ),
        )?;
        ensure(
            replay.epoch == epoch,
            format!("replay epoch {} is not {epoch}", replay.epoch),
        )?;
        let moved = ok(
            "UpdateRefs a to c2",
            update_bookmark(suite, &repo.id, "a", &c1.hex(), &c2.hex()).await,
        )?;
        let live_sequence = need(moved.operation, "the live update recorded nothing")?.sequence;
        let live = frame(suite, &mut stream).await?;
        ensure(
            live.live
                && live
                    .operations
                    .iter()
                    .any(|op| op.sequence == live_sequence)
                && live.head_sequence >= live_sequence,
            format!(
                "live frame live={} sequences={:?} head={}",
                live.live,
                live.operations
                    .iter()
                    .map(|op| op.sequence)
                    .collect::<Vec<_>>(),
                live.head_sequence
            ),
        )?;
    }

    // Filters: a bookmark update outside the filter is not delivered.
    // Hook-free.
    {
        let head = need(
            ok("GetRepository", suite.get_repository(read, &repo.id).await)?.repository,
            "GetRepository returned no repository",
        )?
        .head_sequence;
        let mut stream = ok(
            "SubscribeStoreOperations with a bookmark filter",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: Some(head),
                        change_ids: Vec::new(),
                        bookmarks: vec!["a".to_owned()],
                        epoch: None,
                    },
                )
                .await,
        )?;
        let ignored = ok(
            "UpdateRefs b",
            update_bookmark(suite, &repo.id, "b", &c2.hex(), &c1.hex()).await,
        )?;
        let ignored_sequence =
            need(ignored.operation, "the ignored update recorded nothing")?.sequence;
        let kept = ok(
            "UpdateRefs a",
            update_bookmark(suite, &repo.id, "a", &c2.hex(), &c1.hex()).await,
        )?;
        let kept_sequence = need(kept.operation, "the filtered update recorded nothing")?.sequence;
        let mut seen = Vec::new();
        let mut found = false;
        let deadline = Instant::now() + Duration::from_secs(16);
        while Instant::now() < deadline {
            let frame = match timeout(Duration::from_secs(2), suite.next_frame(&mut stream)).await {
                Ok(Ok(Some(frame))) => frame,
                Ok(Ok(None)) => return Err(CaseError::failed("the filtered subscription ended")),
                Ok(Err(status)) => return Err(status),
                Err(_) => continue,
            };
            for op in &frame.operations {
                seen.push(op.sequence);
                if op.sequence == ignored_sequence {
                    return Err(CaseError::failed(
                        "a filtered subscription delivered an update outside its filter",
                    ));
                }
                if op.sequence == kept_sequence {
                    found = true;
                    ensure(frame.live, "the filtered live frame has live=false")?;
                }
            }
            if found {
                break;
            }
        }
        ensure(
            found,
            format!("the filtered subscription never delivered {kept_sequence} (saw {seen:?})"),
        )?;
    }

    let mut skips = Vec::new();
    let Ok(control) = suite.control() else {
        skips.push("the store offers no test control hooks".to_owned());
        return finish(&skips);
    };

    // The 15 s keepalive interval itself: idle subscription, advance the
    // store clock 15 s with no operations, expect an empty frame.
    {
        let mut stream = ok(
            "SubscribeStoreOperations for keepalive",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: None,
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await,
        )?;
        if control.advance_clock(Duration::from_secs(15)) {
            match timeout(Duration::from_secs(5), suite.next_frame(&mut stream)).await {
                Ok(Ok(Some(frame))) => {
                    ensure(
                        frame.operations.is_empty(),
                        format!(
                            "the 15 s keepalive carried {} operations",
                            frame.operations.len()
                        ),
                    )?;
                    ensure(frame.live, "the 15 s keepalive has live=false")?;
                }
                Ok(Ok(None)) => {
                    return Err(CaseError::failed(
                        "the keepalive subscription ended before a frame",
                    ));
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(CaseError::failed(
                        "no keepalive frame within 5 s after the store clock advanced 15 s",
                    ));
                }
            }
        } else {
            skips.push("the store declined advance_clock for the keepalive".to_owned());
        }
    }

    // A busy store: writing to another repository must not reset this
    // subscriber's keepalive clock. Advance 10 s, write repository B, then
    // advance 5 s; A's stream still sends its keepalive at the 15 s boundary.
    {
        let other = suite.fresh_repo("subs-other", "").await?;
        let mut stream = ok(
            "SubscribeStoreOperations on A while B is busy",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: None,
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await,
        )?;
        let mut advanced = control.advance_clock(Duration::from_secs(10));
        if advanced {
            let (_, blob_enc) = fixtures::blob(b"another repository");
            ok(
                "PutObjects into another repository",
                suite
                    .put_objects(write, &other.id, vec![blob_enc], Vec::new())
                    .await,
            )?;
            advanced = control.advance_clock(Duration::from_secs(5));
        }
        if advanced {
            match timeout(Duration::from_secs(5), suite.next_frame(&mut stream)).await {
                Ok(Ok(Some(frame))) => {
                    ensure(
                        frame.operations.is_empty(),
                        format!(
                            "the busy-store keepalive carried {} operations",
                            frame.operations.len()
                        ),
                    )?;
                    ensure(frame.live, "the busy-store keepalive has live=false")?;
                }
                Ok(Ok(None)) => {
                    return Err(CaseError::failed(
                        "the busy-store keepalive subscription ended before a frame",
                    ));
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(CaseError::failed(
                        "no keepalive frame on an idle repository while another repository was written",
                    ));
                }
            }
        } else {
            skips.push("the store declined advance_clock for the busy keepalive".to_owned());
        }
    }

    let Some(snapshot) = control.snapshot() else {
        skips.push("the store declined snapshot".to_owned());
        return finish(&skips);
    };

    // Live TOO_FAR_BEHIND: an idle subscription stays at its cursor, then
    // more than 10,000 operations are recorded.
    let mut live = ok(
        "SubscribeStoreOperations for live TOO_FAR_BEHIND",
        suite
            .subscribe_store_operations(
                read,
                v1::SubscribeStoreOperationsRequest {
                    repository: repo.id.clone(),
                    after_sequence: None,
                    change_ids: Vec::new(),
                    bookmarks: Vec::new(),
                    epoch: None,
                },
            )
            .await,
    )?;
    if control.seed_operations(
        &repo.id,
        u32::try_from(limits::MAX_BEHIND + 1).unwrap_or(u32::MAX),
    ) {
        let status = match timeout(Duration::from_secs(5), suite.next_frame_status(&mut live)).await
        {
            Ok(Err(status)) => status,
            Ok(Ok(Some(frame))) => {
                return Err(CaseError::failed(format!(
                    "a live subscription delivered a frame (live={}) instead of TOO_FAR_BEHIND",
                    frame.live
                )));
            }
            Ok(Ok(None)) => {
                return Err(CaseError::failed(
                    "the live subscription ended without TOO_FAR_BEHIND",
                ));
            }
            Err(_) => {
                return Err(CaseError::failed(
                    "a live subscription did not send TOO_FAR_BEHIND within 5 s",
                ));
            }
        };
        expect_error(
            "SubscribeStoreOperations more than 10,000 behind (live)",
            Err::<(), _>(status),
            tonic::Code::FailedPrecondition,
            reef_api::v1::ErrorKind::Conflict,
            reef_api::error::TOO_FAR_BEHIND,
        )?;

        // Subscribe time: beyond 10,000 operations is refused, exactly 10,000
        // allowed.
        let head = need(
            ok(
                "GetRepository after seeding",
                suite.get_repository(read, &repo.id).await,
            )?
            .repository,
            "GetRepository returned no repository",
        )?
        .head_sequence;
        ensure(
            head > limits::MAX_BEHIND,
            format!("the seeded head is only {head}"),
        )?;
        expect_error(
            "SubscribeStoreOperations 10,001 behind",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: Some(head - limits::MAX_BEHIND - 1),
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await
                .map(|_| ()),
            tonic::Code::FailedPrecondition,
            reef_api::v1::ErrorKind::Conflict,
            reef_api::error::TOO_FAR_BEHIND,
        )?;
        let allowed = ok(
            "SubscribeStoreOperations exactly 10,000 behind",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: Some(head - limits::MAX_BEHIND),
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await,
        )?;
        drop(allowed);
    } else {
        drop(live);
        skips.push("the store declined seed_operations".to_owned());
    }

    // A live subscription across a restore ends with STORE_RESTORED, and a
    // subscription naming the old epoch is refused.
    {
        let mut live_restore = ok(
            "SubscribeStoreOperations before restore",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: None,
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await,
        )?;
        if control.restore(snapshot) {
            let new_epoch = ok(
                "GetStoreInfo after restore",
                suite.get_store_info(read).await,
            )?
            .epoch;
            ensure(
                new_epoch == epoch + 1,
                format!(
                    "the epoch after a restore is {new_epoch}, not {}",
                    epoch + 1
                ),
            )?;
            expect_error(
                "SubscribeStoreOperations naming the old epoch",
                suite
                    .subscribe_store_operations(
                        read,
                        v1::SubscribeStoreOperationsRequest {
                            repository: repo.id.clone(),
                            after_sequence: Some(1),
                            change_ids: Vec::new(),
                            bookmarks: Vec::new(),
                            epoch: Some(epoch),
                        },
                    )
                    .await
                    .map(|_| ()),
                tonic::Code::FailedPrecondition,
                reef_api::v1::ErrorKind::Conflict,
                reef_api::error::STORE_RESTORED,
            )?;
            let status = match timeout(
                Duration::from_secs(5),
                suite.next_frame_status(&mut live_restore),
            )
            .await
            {
                Ok(Err(status)) => status,
                Ok(Ok(Some(frame))) => {
                    return Err(CaseError::failed(format!(
                        "a live subscription delivered a frame (epoch {}) after a restore instead of STORE_RESTORED",
                        frame.epoch
                    )));
                }
                Ok(Ok(None)) => {
                    return Err(CaseError::failed(
                        "a live subscription ended after a restore without STORE_RESTORED",
                    ));
                }
                Err(_) => {
                    return Err(CaseError::failed(
                        "a live subscription did not end with STORE_RESTORED within 5 s after a restore",
                    ));
                }
            };
            expect_error(
                "a live subscription across a restore",
                Err::<(), _>(status),
                tonic::Code::FailedPrecondition,
                reef_api::v1::ErrorKind::Conflict,
                reef_api::error::STORE_RESTORED,
            )?;
        } else {
            skips.push("the store declined restore".to_owned());
        }
    }
    finish(&skips)
}

/// Every page of `repo`'s log after `after_sequence`, one operation a page.
async fn pages(
    suite: &Suite,
    repo: &str,
    after_sequence: u64,
) -> Result<Vec<v1::ListStoreOperationsResponse>, CaseError> {
    let mut pages: Vec<v1::ListStoreOperationsResponse> = Vec::new();
    let mut page_token = String::new();
    loop {
        let page = ok(
            "ListStoreOperations",
            suite
                .list_store_operations(
                    &suite.tokens.read,
                    v1::ListStoreOperationsRequest {
                        repository: repo.to_owned(),
                        after_sequence,
                        page_size: 1,
                        page_token: page_token.clone(),
                    },
                )
                .await,
        )?;
        page_token.clone_from(&page.next_page_token);
        pages.push(page);
        ensure(pages.len() <= 100, "the listing does not end")?;
        if page_token.is_empty() {
            return Ok(pages);
        }
    }
}

/// `log_reach`: every page of the log carries the store's epoch and how far
/// it reaches: no further than the next page's first operation, and on the
/// last page as far as the repository's head.
pub(crate) async fn log_reach(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("reach", "main").await?;
    let (commit, encoding) = fixtures::empty_commit(0x03);
    ok(
        "PutObjects of one commit",
        suite
            .put_objects(&suite.tokens.write, &repo.id, vec![encoding], Vec::new())
            .await,
    )?;
    for bookmark in ["a", "b", "c"] {
        ok(
            "UpdateRefs",
            update_bookmark(suite, &repo.id, bookmark, "", &commit.hex()).await,
        )?;
    }
    let now = ok(
        "GetRepository",
        suite.get_repository(&suite.tokens.read, &repo.id).await,
    )?;
    let now = need(now.repository, "GetRepository answered no repository")?;

    let listed = pages(suite, &repo.id, 0).await?;
    ensure(
        listed.len() >= 3,
        "three updates are on fewer than three pages",
    )?;
    for page in &listed {
        ensure(
            page.epoch == now.epoch,
            format!("a page's epoch is {}, not {}", page.epoch, now.epoch),
        )?;
        let last = page.operations.last().map_or(0, |op| op.sequence);
        ensure(
            page.head_sequence >= last,
            "a page reaches less far than its own operations",
        )?;
    }
    for pair in listed.windows(2) {
        let next = need(pair[1].operations.first(), "a later page is empty")?;
        ensure(
            pair[0].head_sequence < next.sequence,
            "a page claims to reach an operation that only a later page lists",
        )?;
    }
    let last = need(listed.last(), "no pages")?;
    ensure(
        last.head_sequence == now.head_sequence,
        format!(
            "the last page reaches {}, not the head {}",
            last.head_sequence, now.head_sequence
        ),
    )?;

    let past = pages(suite, &repo.id, now.head_sequence).await?;
    ensure(
        matches!(past.as_slice(), [page] if page.operations.is_empty()
            && page.head_sequence == now.head_sequence
            && page.epoch == now.epoch),
        "a listing after the head does not say that it reaches the head",
    )
}
