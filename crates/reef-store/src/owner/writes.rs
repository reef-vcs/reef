//! The statements that commit, and how long each keeps its connection.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::Owner;
use crate::db::{ACQUIRE_TIMEOUT, DbError, Pool, Pooled};

/// What runs the writes, and the reads that are committed before they are acted
/// on. A commit waits for good while a synchronous standby is gone, and
/// Postgres goes on waiting after its client has left, so a connection closed
/// then would leave its server process behind. Each one runs in a task of its
/// own instead, which keeps the connection until Postgres answers or the record
/// shows that the database has moved on ([`Owner::moved_on`]), and together
/// they hold at most half the pool. Dropping this ends the tasks and closes
/// their connections.
pub(crate) struct Writes {
    pool: Pool,
    owner: Arc<Owner>,
    slots: Arc<Semaphore>,
    waiting: AtomicUsize,
    tasks: Mutex<JoinSet<()>>,
}

/// One write counted as waiting until dropped, also when its caller gives up.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn count(waiting: &'a AtomicUsize) -> Self {
        waiting.fetch_add(1, Ordering::Relaxed);
        Self(waiting)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Writes {
    /// The writes of a pool of `connections`.
    pub(crate) fn new(pool: Pool, owner: Arc<Owner>, connections: usize) -> Self {
        Self {
            pool,
            owner,
            slots: Arc::new(Semaphore::new((connections / 2).max(1))),
            waiting: AtomicUsize::new(0),
            tasks: Mutex::default(),
        }
    }

    /// How many writes wait for their half of the pool.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Runs what `write` makes of a connection, and waits for its answer. A
    /// caller that stops waiting, or whose write is given up, does not know the
    /// outcome.
    pub(crate) async fn run<T, F>(&self, write: impl FnOnce(Pooled) -> F) -> Result<T, DbError>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let slot = Arc::clone(&self.slots).acquire_owned();
        let waiting = Waiting::count(&self.waiting);
        let slot = timeout(ACQUIRE_TIMEOUT, slot).await;
        drop(waiting);
        let Ok(Ok(slot)) = slot else {
            return Err(DbError::Busy);
        };
        let client = self.pool.get().await?;
        let moved_on = self.owner.moved_on();
        let write = write(client);
        let (answer, answered) = oneshot::channel();
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
            while tasks.try_join_next().is_some() {}
            tasks.spawn(async move {
                tokio::select! {
                    // No one may be waiting for it.
                    done = write => drop(answer.send(done)),
                    // Dropping the write closes its connection. No cancel
                    // request is sent: Postgres would answer a waiting COMMIT
                    // with success.
                    () = moved_on => {}
                }
                drop(slot);
            });
        }
        answered
            .await
            .map_err(|_| DbError::Unreachable("the write was given up unanswered".to_owned()))
    }
}
