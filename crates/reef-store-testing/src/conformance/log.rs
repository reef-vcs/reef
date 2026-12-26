//! The `subscriptions` case (ADR 0127 decision 13).

use std::time::{Duration, Instant};

use reef_api::store::v1;
use tokio::time::timeout;

use crate::conformance::fixtures;
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, need, ok};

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

/// `subscriptions`: replay after a sequence then live, filters, a keepalive
/// within 15 s, `TOO_FAR_BEHIND` beyond 10,000, and `STORE_RESTORED` after a
/// restore.
pub(crate) async fn subscriptions(suite: &Suite) -> Result<(), CaseError> {
    let control = suite.control()?;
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

    // Replay after a sequence, then live.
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

    // A keepalive arrives within 15 s.
    {
        let mut stream = ok(
            "SubscribeStoreOperations for keepalive",
            suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        ..Default::default()
                    },
                )
                .await,
        )?;
        let started = Instant::now();
        if !control.keepalive_now() {
            return Err(CaseError::skipped("the store declined keepalive_now"));
        }
        let keepalive = frame(suite, &mut stream).await?;
        ensure(
            started.elapsed() <= Duration::from_secs(15),
            format!("a keepalive took {:?}", started.elapsed()),
        )?;
        ensure(
            keepalive.operations.is_empty(),
            format!(
                "a keepalive carried {} operations",
                keepalive.operations.len()
            ),
        )?;
    }

    // TOO_FAR_BEHIND beyond 10,000 operations, and exactly 10,000 allowed.
    let snapshot = control
        .snapshot()
        .ok_or_else(|| CaseError::skipped("the store declined snapshot"))?;
    let seeded = control.seed_operations(
        &repo.id,
        u32::try_from(crate::memory::MAX_BEHIND).unwrap_or(u32::MAX),
    );
    ensure(seeded, "the store declined seed_operations")
        .map_err(|_| CaseError::skipped("the store declined seed_operations"))?;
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
        head > crate::memory::MAX_BEHIND,
        format!("the seeded head is only {head}"),
    )?;
    expect_error(
        "SubscribeStoreOperations 10,001 behind",
        suite
            .subscribe_store_operations(
                read,
                v1::SubscribeStoreOperationsRequest {
                    repository: repo.id.clone(),
                    after_sequence: Some(head - crate::memory::MAX_BEHIND - 1),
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
                    after_sequence: Some(head - crate::memory::MAX_BEHIND),
                    change_ids: Vec::new(),
                    bookmarks: Vec::new(),
                    epoch: None,
                },
            )
            .await,
    )?;
    drop(allowed);

    // STORE_RESTORED after a restore.
    ensure(control.restore(snapshot), "the store declined restore")
        .map_err(|_| CaseError::skipped("the store declined restore"))?;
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
    Ok(())
}
