//! The task behind each `WatchInbox` stream (#372, ADR 0091).
//!
//! Per repository it holds the board it last sent and the digest it last
//! sent. It takes the channel's one slot before it compares them with the
//! newest board, so while the client does not read it builds nothing, and
//! when the slot frees it sends the difference to the inbox as it is then:
//! a slow client misses intermediate states, never the latest (ADR 0037
//! decisions 8 and 9). The frames one difference is cut into wait here, at
//! most one inbox's worth.
//!
//! A digest with no mark starts a day ago, and a landing passing out of that
//! day records nothing, so the stream also wakes when the oldest one it
//! counts turns a day old (#732). A timer does not see a machine's sleep or
//! a clock being set, so each pass checks every such digest against the
//! clock, and the keepalive bounds how late the stream sees those.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use reef_api::v1::{self, WatchInboxResponse};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tonic::Status;

use super::watch::{Board, Watch};
use super::{Viewer, Window};
use crate::daemon::AppState;
use crate::inbox::board::{self, RepoBoard};
use crate::model::{RepoId, Timestamp};
use crate::subscribe::Slot;

/// The least time between a read and the next one a day's edge wakes the
/// stream for, so landings that turn a day old close together are read
/// together.
const EDGE_SPACING: Duration = Duration::from_secs(1);

/// One frame, or the error that ends the stream.
pub(crate) type Frame = Result<WatchInboxResponse, Status>;

/// What a stream follows.
pub(crate) struct Start {
    pub(crate) viewer: Viewer,
    /// The repositories the request named; `None` for every one, those
    /// registered later included.
    pub(crate) named: Option<Vec<RepoId>>,
    pub(crate) watch: Watch,
    pub(crate) slot: Slot,
    pub(crate) raise_epoch: String,
}

/// Starts the stream's task; its frames arrive on the receiver.
pub(crate) fn spawn(state: Arc<AppState>, start: Start) -> mpsc::Receiver<Frame> {
    let (tx, rx) = mpsc::channel(1);
    let marks = state.inbox.marks(&start.viewer);
    crate::old_ids::spawn(async move {
        let Start {
            viewer,
            named,
            watch,
            slot,
            raise_epoch,
        } = start;
        let _slot = slot;
        let mut session = Session {
            keepalive: state.config.subscribe.keepalive,
            state,
            viewer,
            named,
            watch,
            marks,
            sent: BTreeMap::new(),
            frames: VecDeque::new(),
            synced: false,
            raise_epoch,
        };
        let served = AssertUnwindSafe(session.serve(&tx)).catch_unwind().await;
        let error = match served {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error,
            Err(_) => {
                tracing::error!("inbox stream task panicked");
                Status::internal("the stream failed")
            }
        };
        // The client may not be reading; the stream ends either way.
        let _ = tokio::time::timeout(Duration::from_secs(1), tx.send(Err(error))).await;
    });
    rx
}

/// What a stream last sent of one repository.
struct Sent {
    board: Arc<RepoBoard>,
    landed: v1::LandedDigest,
    listed: bool,
    /// `None` for a digest the clock does not move.
    window: Option<Window>,
}

struct Session {
    state: Arc<AppState>,
    viewer: Viewer,
    named: Option<Vec<RepoId>>,
    watch: Watch,
    /// Changes when a mark moves that wakes this stream
    /// ([`super::watch::InboxWatch::marks`]).
    marks: watch::Receiver<()>,
    keepalive: Duration,
    sent: BTreeMap<RepoId, Sent>,
    /// The rest of one difference, cut into frames.
    frames: VecDeque<Vec<v1::InboxSectionChange>>,
    /// The first inbox has been sent whole.
    synced: bool,
    raise_epoch: String,
}

fn shutting_down() -> Status {
    Status::unavailable("the daemon is shutting down")
}

/// The board's task ended under a stream that still watches it: the daemon
/// is shutting down, or the task failed and the next watcher starts another.
fn board_ended(state: &AppState) -> Status {
    if state.shutdown.is_cancelled() {
        shutting_down()
    } else {
        Status::unavailable("the inbox stopped; watch it again")
    }
}

impl Session {
    async fn serve(&mut self, tx: &mpsc::Sender<Frame>) -> Result<(), Status> {
        // Each repository is sent as the board reads it, so one whose
        // thread is busy holds back no other; `synced` marks the frame
        // that completes the first inbox.
        let mut last_frame = Instant::now();
        let mut marks_moved = false;
        let mut first = true;
        // The board the frames in hand were cut from held the first inbox.
        let mut whole = false;
        let mut read = Instant::now();
        loop {
            let mut keepalive = false;
            if self.frames.is_empty() && !marks_moved && !first {
                let edge = self
                    .sent
                    .values()
                    .filter_map(|sent| sent.window?.until)
                    .min()
                    .map(|at| edge_wake(at, self.state.executor.now(), read));
                tokio::select! {
                    biased;
                    () = self.state.shutdown.cancelled() => return Err(shutting_down()),
                    () = tx.closed() => return Ok(()),
                    changed = self.watch.board.changed() => {
                        if changed.is_err() {
                            return Err(board_ended(&self.state));
                        }
                    }
                    changed = self.marks.changed() => {
                        if changed.is_err() {
                            return Err(shutting_down());
                        }
                        marks_moved = true;
                    }
                    () = tokio::time::sleep_until(edge.unwrap_or(read)), if edge.is_some() => {}
                    () = tokio::time::sleep_until(last_frame + self.keepalive) => keepalive = true,
                }
            }
            first = false;
            let permit = tokio::select! {
                biased;
                () = self.state.shutdown.cancelled() => return Err(shutting_down()),
                permit = tx.reserve() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return Ok(()),
                },
            };
            if self.frames.is_empty() {
                marks_moved |= self.marks.has_changed().unwrap_or(false);
                self.marks.borrow_and_update();
                let board = Arc::clone(&self.watch.board.borrow_and_update());
                whole = self.complete(&board);
                read = Instant::now();
                let changes = self.changes(&board, std::mem::take(&mut marks_moved)).await;
                self.frames = board::frames(changes).into();
            }
            let sections = self.frames.pop_front().unwrap_or_default();
            let synced = self.synced || (self.frames.is_empty() && whole);
            if sections.is_empty() && synced == self.synced && !keepalive {
                continue;
            }
            self.synced = synced;
            permit.send(Ok(WatchInboxResponse {
                sections,
                synced,
                raise_epoch: self.raise_epoch.clone(),
            }));
            last_frame = Instant::now();
        }
    }

    /// Whether `board` holds every repository this stream's first inbox
    /// shows: all once read, or each named one still registered.
    fn complete(&self, board: &Board) -> bool {
        let Some(named) = &self.named else {
            return board.ready;
        };
        let missing: Vec<&RepoId> = named
            .iter()
            .filter(|repo| !board.repos.contains_key(repo))
            .collect();
        missing.is_empty()
            || super::registered(&self.state)
                .is_ok_and(|registered| missing.iter().all(|repo| !registered.contains(repo)))
    }

    /// `repo`'s digest at `at` for this stream's viewer, with the window it
    /// stands in.
    async fn digest(
        &self,
        repo: RepoId,
        board: &RepoBoard,
        at: Timestamp,
    ) -> Result<(v1::LandedDigest, Option<Window>), Status> {
        #[cfg(feature = "testing")]
        self.state.inbox.digest_read(repo);
        let landed = super::digest(
            &self.state,
            repo,
            &self.viewer,
            None,
            Some(&board.subjects),
            at,
        )
        .await?;
        let window = super::window(&self.state.db, repo, &landed, at)?;
        Ok((landed, window))
    }

    /// Every followed repository's change since what this stream sent:
    /// its items and keys, and its digest when `marks_moved`, its board did
    /// or the digest's window ended. Sent state moves to `board` as each
    /// change is built.
    async fn changes(&mut self, board: &Board, marks_moved: bool) -> Vec<v1::InboxSectionChange> {
        let mut changes = Vec::new();
        let at = self.state.executor.now();
        for (repo, now) in &board.repos {
            if self
                .named
                .as_ref()
                .is_some_and(|named| !named.contains(repo))
            {
                continue;
            }
            let sent = self.sent.get(repo);
            // A digest that failed is read again on the next pass (a
            // keepalive's at the latest), not only when the board moves.
            if !marks_moved
                && sent.is_some_and(|sent| {
                    sent.board.rev == now.rev
                        && sent.board.error == now.error
                        && sent.window.is_none_or(|window| window.holds(at))
                })
            {
                continue;
            }
            let (items, left) = board::diff(sent.map(|sent| &*sent.board), now);
            let digest = self.digest(*repo, now, at).await;
            let (landed, window, digest_error) = match digest {
                Ok((landed, window)) => (landed, window, None),
                Err(error) => (
                    sent.map(|sent| sent.landed.clone()).unwrap_or_default(),
                    None,
                    Some(super::inbox_error(&error)),
                ),
            };
            let error = now.error.clone().or(digest_error);
            let listed = sent.is_some_and(|sent| sent.listed);
            let listing = if !listed && now.read {
                v1::InboxListing::End
            } else {
                v1::InboxListing::Unspecified
            };
            let unchanged = listing == v1::InboxListing::Unspecified
                && sent.is_some_and(|sent| {
                    items.is_empty()
                        && left.is_empty()
                        && sent.board.needs_you_now_total == now.needs_you_now_total
                        && sent.board.watching_total == now.watching_total
                        && sent.board.error == error
                        && sent.landed == landed
                });
            if !unchanged {
                changes.push(v1::InboxSectionChange {
                    repo_id: repo.as_hex(),
                    items,
                    left,
                    needs_you_now_total: now.needs_you_now_total,
                    watching_total: now.watching_total,
                    landed: Some(landed.clone()),
                    error: error.clone(),
                    removed: false,
                    listing: listing.into(),
                    raised_through: now.raised_through,
                });
            }
            let mut held = Arc::clone(now);
            if held.error != error {
                // A digest that failed is this stream's error, not the board's.
                let mut own = (*held).clone();
                own.error = error;
                held = Arc::new(own);
            }
            self.sent.insert(
                *repo,
                Sent {
                    board: held,
                    landed,
                    listed: listed || now.read,
                    window,
                },
            );
        }
        let gone: Vec<RepoId> = self
            .sent
            .keys()
            .filter(|repo| !board.repos.contains_key(repo))
            .copied()
            .collect();
        for repo in gone {
            if let Some(sent) = self.sent.remove(&repo) {
                changes.push(v1::InboxSectionChange {
                    repo_id: repo.as_hex(),
                    left: sent.board.items.keys().cloned().collect(),
                    removed: true,
                    ..v1::InboxSectionChange::default()
                });
            }
        }
        changes
    }
}

/// When to wake for a day's edge at `edge`, `wall` being the time now and
/// `read` when the stream last read.
fn edge_wake(edge: Timestamp, wall: Timestamp, read: Instant) -> Instant {
    let left = Duration::from_millis(edge.0.saturating_sub(wall.0).max(0).unsigned_abs());
    (Instant::now() + left).max(read + EDGE_SPACING)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::testing::TestDaemon;

    fn board(repo: RepoId, n: u64) -> Arc<Board> {
        let key = format!("help:{}:{n}", repo.as_hex());
        let item = v1::InboxItem {
            key: key.clone(),
            repo_id: repo.as_hex(),
            bucket: v1::InboxBucket::NeedsYouNow.into(),
            ..v1::InboxItem::default()
        };
        let repo_board = RepoBoard {
            rev: n + 1,
            items: BTreeMap::from([(key.clone(), item)]),
            needs_you_now_total: 1,
            watching_total: 0,
            keys: BTreeSet::from([key]),
            error: None,
            subjects: Arc::default(),
            restale_at: None,
            read: true,
            raised_through: 0,
            settled: true,
        };
        Arc::new(Board {
            repos: BTreeMap::from([(repo, Arc::new(repo_board))]),
            ready: true,
        })
    }

    // #732: standing on the edge, or past it, a stream does not spin.
    #[tokio::test(start_paused = true)]
    async fn a_days_edge_wakes_a_stream_no_sooner_than_the_spacing() {
        let read = Instant::now();
        let wake = |edge| edge_wake(Timestamp(edge), Timestamp(50_000), read) - read;
        assert_eq!(wake(50_000), EDGE_SPACING);
        assert_eq!(wake(20_000), EDGE_SPACING);
        assert_eq!(wake(80_000), Duration::from_secs(30));
    }

    // ADR 0037 decisions 8 and 9 for the inbox: a client that reads nothing
    // while the board moves 200 times holds the stream to one built frame,
    // and once it reads it gets the latest board, never the history.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_stops_reading_gets_the_latest_board() {
        let (daemon, repo) =
            TestDaemon::with_synthetic_repo(reef_testing::synth::Preset::Small).await;
        let state = Arc::clone(daemon.handle.state());
        let repo: RepoId = repo.id.parse().unwrap();
        let (publish, read) = watch::channel(board(repo, 0));
        let start = Start {
            viewer: Viewer::Nobody,
            named: None,
            watch: Watch::of(read),
            slot: state.subscriptions.admit(usize::MAX).unwrap(),
            raise_epoch: String::new(),
        };
        let mut frames = spawn(Arc::clone(&state), start);
        let first = frames.recv().await.unwrap().unwrap();
        assert!(first.synced);
        assert_eq!(first.sections[0].items.len(), 1);
        for n in 1..=200 {
            publish.send_replace(board(repo, n));
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut held: Vec<String> = first.sections[0]
            .items
            .iter()
            .map(|i| i.key.clone())
            .collect();
        let mut count = 0;
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), frames.recv()).await
        {
            let frame = frame.unwrap();
            count += 1;
            for section in frame.sections {
                held.retain(|key| !section.left.contains(key));
                held.extend(section.items.into_iter().map(|item| item.key));
            }
        }
        assert!(count <= 2, "{count} frames for 200 boards read late");
        assert_eq!(held, [format!("help:{}:200", repo.as_hex())]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_first_read_is_no_listing() {
        let (daemon, repo) =
            TestDaemon::with_synthetic_repo(reef_testing::synth::Preset::Small).await;
        let state = Arc::clone(daemon.handle.state());
        let repo: RepoId = repo.id.parse().unwrap();
        let error = v1::InboxError {
            reason: "BUSY".to_owned(),
            message: "busy".to_owned(),
        };
        let failed = Arc::new(Board {
            repos: BTreeMap::from([(repo, Arc::new(RepoBoard::failed(None, error)))]),
            ready: true,
        });
        let (publish, read) = watch::channel(failed);
        let start = Start {
            viewer: Viewer::Nobody,
            named: None,
            watch: Watch::of(read),
            slot: state.subscriptions.admit(usize::MAX).unwrap(),
            raise_epoch: "epoch".to_owned(),
        };
        let mut frames = spawn(Arc::clone(&state), start);
        let first = frames.recv().await.unwrap().unwrap();
        assert_eq!(first.raise_epoch, "epoch");
        let section = &first.sections[0];
        assert_eq!(section.listing(), v1::InboxListing::Unspecified);
        assert!(section.error.is_some() && section.items.is_empty());

        publish.send_replace(board(repo, 1));
        let next = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let section = &next.sections[0];
        assert_eq!(section.listing(), v1::InboxListing::End);
        assert_eq!(section.items.len(), 1);

        publish.send_replace(board(repo, 2));
        let later = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(later.sections[0].listing(), v1::InboxListing::Unspecified);
    }
}
