//! The repository thread's loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Instant;

use reef_lib::error::ErrorChain;
use reef_lib::jj::{CheckedTrees, ReadonlyRepo, Repo, UserSettings, out_of_pack_slots};
use tokio::sync::oneshot;

use super::{RegistryError, RepoHandle, RepoHead, backend_kind_u8};
use crate::model::RepositoryRecord;
use crate::subscribe::OpEvents;

/// A job: runs on the thread with the repository and replies by itself.
pub(super) type Job = Box<dyn FnOnce(&mut RepoHead) + Send>;

/// What a [`RepoHandle`] sends its thread.
pub(super) enum Message {
    /// Run a job.
    Job(Job),
    /// Report through `paused`, then block until `resumed` is disconnected
    /// or signalled, or `until` passes.
    Pause {
        resumed: mpsc::Receiver<()>,
        until: Instant,
        paused: oneshot::Sender<()>,
    },
    /// Stop after the messages before this one.
    Shutdown,
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Job(_) => "Job",
            Self::Pause { .. } => "Pause",
            Self::Shutdown => "Shutdown",
        })
    }
}

/// A running repository thread.
#[derive(Debug)]
pub(super) struct RepoThread {
    pub(super) handle: RepoHandle,
    /// The repository as loaded when the thread started.
    pub(super) tip: Arc<ReadonlyRepo>,
    join: JoinHandle<()>,
}

impl RepoThread {
    /// Starts the thread and waits for it to load the repository.
    pub(super) fn spawn(
        record: &RepositoryRecord,
        settings: UserSettings,
        events: Option<Arc<OpEvents>>,
    ) -> Result<RepoThread, RegistryError> {
        let id = record.id;
        let (tx, rx) = mpsc::channel();
        let (loaded_tx, loaded) = mpsc::channel();
        let root = record.root.clone();
        let record = record.clone();
        let generation = Arc::new(AtomicU64::new(0));
        let shared = Arc::clone(&generation);
        let backend_kind = Arc::new(AtomicU8::new(0));
        let shared_kind = Arc::clone(&backend_kind);
        let join = std::thread::Builder::new()
            .name(format!("reef-repo-{id}"))
            .spawn(move || {
                let span = tracing::info_span!("repo_thread", repo = %id);
                let _entered = span.enter();
                let repo = match pollster::block_on(Repo::open(&record.root, &settings)) {
                    Ok(repo) => repo,
                    Err(error) => {
                        let _ = loaded_tx.send(Err(error));
                        return;
                    }
                };
                shared_kind.store(
                    backend_kind_u8(repo.backend_kind()),
                    std::sync::atomic::Ordering::Relaxed,
                );
                let _ = loaded_tx.send(Ok(repo.readonly()));
                let head = RepoHead {
                    id,
                    root: record.root,
                    colocated: record.colocated,
                    settings,
                    repo,
                    checked_trees: CheckedTrees::default(),
                    dirty: false,
                    reopen: None,
                    generation: shared,
                    backend_kind: shared_kind,
                    events,
                };
                run(head, &rx);
            })
            .map_err(|source| RegistryError::Spawn { id, source })?;
        match loaded.recv() {
            Ok(Ok(tip)) => Ok(RepoThread {
                handle: RepoHandle {
                    id,
                    tx,
                    generation,
                    backend_kind,
                },
                tip,
                join,
            }),
            Ok(Err(source)) => {
                let _ = join.join();
                Err(RegistryError::Open { id, root, source })
            }
            // The thread panicked while loading; `join` re-raises nothing
            // here, the panic was already reported by the hook.
            Err(_) => {
                let _ = join.join();
                Err(RegistryError::Spawn {
                    id,
                    source: std::io::Error::other("the repository thread panicked while loading"),
                })
            }
        }
    }

    /// Asks the thread to stop after the messages already sent.
    pub(super) fn stop(&self) {
        // Fails only if the thread has already stopped.
        let _ = self.handle.tx.send(Message::Shutdown);
    }

    /// Waits for the thread to end.
    pub(super) fn join(self) {
        let id = self.handle.id;
        drop(self.handle);
        if self.join.join().is_err() {
            tracing::error!(repo = %id, "repository thread panicked");
        }
    }
}

fn run(mut head: RepoHead, rx: &mpsc::Receiver<Message>) {
    tracing::debug!(root = %head.root.display(), "repository thread started");
    // Ends on `Shutdown`, or when every handle is gone.
    for message in rx {
        match message {
            Message::Job(job) => {
                let before = head.position();
                if head.dirty {
                    // A reload failed after the previous job; try again so
                    // this job does not start from a stale operation.
                    reload(&mut head);
                }
                reread_packs(&mut head);
                // `call` catches the job's own panic; this guards the loop
                // against anything else.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut head)));
                if ran.is_err() {
                    head.note_panicked();
                }
                if head.dirty {
                    reload(&mut head);
                }
                head.notify_if_moved(&before);
            }
            Message::Pause {
                resumed,
                until,
                paused,
            } => {
                if paused.send(()).is_err() {
                    // The caller gave up before the pause began.
                    continue;
                }
                tracing::info!("repository thread paused");
                let wait = until.saturating_duration_since(Instant::now());
                match resumed.recv_timeout(wait) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                        tracing::info!("repository thread resumed");
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        tracing::warn!(
                            waited_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                            "repository thread pause hit its deadline; resuming"
                        );
                    }
                }
            }
            Message::Shutdown => break,
        }
    }
    tracing::debug!("repository thread stopped");
}

/// [`Repo::reread_packs`] before a job. It takes the store's lock, so a
/// lock that a panic off this thread poisoned panics here: the repository
/// is reopened, as after a job's own panic. It is also reopened once there
/// are more packs than its store has room for, whoever added them.
fn reread_packs(head: &mut RepoHead) {
    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pollster::block_on(head.repo.reread_packs())
    }));
    match read {
        Ok(Ok(())) => {}
        Ok(Err(error)) if out_of_pack_slots(&error) => {
            head.note_packs_outgrown();
            reload(head);
        }
        Ok(Err(error)) => {
            tracing::error!(error = %ErrorChain(&error), "cannot list the git packs again");
        }
        Err(_) => {
            tracing::error!("listing the git packs again panicked; reopening the repository");
            head.note_panicked();
            reload(head);
        }
    }
}

fn reload(head: &mut RepoHead) {
    if let Err(error) = pollster::block_on(head.reload()) {
        // Stays dirty; the next job retries first.
        tracing::error!(error = %ErrorChain(&error), "reload at head failed");
    }
}
