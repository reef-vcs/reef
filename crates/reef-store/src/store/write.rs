//! One write transaction of the owner's on a repository.

use std::sync::Arc;

use futures::future::BoxFuture;
use prometheus_client::metrics::histogram::Histogram;
use reef_store_core::errors::unavailable;
use reef_store_core::names::RepoId;
use tokio::time::Instant;
use tokio_postgres::Transaction;
use tonic::Status;

use super::{RETRY_AFTER_MS, Replica, not_owner};
use crate::db::{DbError, Pooled, commit, objects};
use crate::owner::Owner;

/// Why a transaction was rolled back.
pub(super) enum Fault {
    Db(DbError),
    Refused(Status),
    /// What it was to build on is gone: the call reads again and repeats.
    Again,
}

impl From<DbError> for Fault {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

impl From<tokio_postgres::Error> for Fault {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Db(error.into())
    }
}

impl From<Status> for Fault {
    fn from(status: Status) -> Self {
        Self::Refused(status)
    }
}

impl Replica {
    /// Commits what `work` does in a transaction that holds `repo`'s fence,
    /// shared, on a database that holds the ownership record's last commit,
    /// again once on a new connection where the first reached one that does
    /// not. It runs as every write does ([`crate::owner::Writes::run`]): a
    /// task of its own keeps the connection until the commit is answered, and
    /// only so many may wait on the database at once. `None` when `work`
    /// answered [`Fault::Again`].
    pub(super) async fn write<T, W>(&self, repo: RepoId, work: W) -> Result<Option<T>, Status>
    where
        T: Send + 'static,
        W: for<'a> Fn(&'a Transaction<'_>) -> BoxFuture<'a, Result<T, Fault>>
            + Send
            + Sync
            + 'static,
    {
        let work = Arc::new(work);
        for _ in 0..2 {
            let (owner, work) = (self.owner.clone(), work.clone());
            let seconds = self.metrics.transaction_seconds.clone();
            let done = self
                .writes
                .run(move |client| fenced(client, owner, repo, work, seconds))
                .await
                .map_err(|error| self.failed(error))?;
            match done {
                Ok(Some(value)) => return Ok(Some(value)),
                // Its connection and the idle ones are closed, so the next is
                // to the server the address names now.
                Ok(None) => {}
                Err(Fault::Again) => return Ok(None),
                Err(Fault::Db(error)) => return Err(self.failed(error)),
                Err(Fault::Refused(status)) => return Err(status),
            }
        }
        Err(not_owner())
    }

    /// [`Replica::write`] for work that never asks to be repeated.
    pub(super) async fn write_once<T, W>(&self, repo: RepoId, work: W) -> Result<T, Status>
    where
        T: Send + 'static,
        W: for<'a> Fn(&'a Transaction<'_>) -> BoxFuture<'a, Result<T, Fault>>
            + Send
            + Sync
            + 'static,
    {
        self.write(repo, work)
            .await?
            .ok_or_else(|| unavailable(RETRY_AFTER_MS))
    }
}

/// One attempt of [`Replica::write`]; `Ok(None)` where the connection's server
/// lacks the record's commit.
async fn fenced<T, W>(
    mut client: Pooled,
    owner: Arc<Owner>,
    repo: RepoId,
    work: Arc<W>,
    seconds: Histogram,
) -> Result<Option<T>, Fault>
where
    W: for<'a> Fn(&'a Transaction<'_>) -> BoxFuture<'a, Result<T, Fault>>,
{
    let held = owner.held().ok_or_else(|| Fault::Refused(not_owner()))?;
    let started = Instant::now();
    let done = async {
        let tx = client.transaction().await?;
        let meta = owner
            .read_row(&tx)
            .await?
            .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?;
        if !owner.covers(&held, &meta.row) {
            return Ok(None);
        }
        objects::fence(&tx, repo).await?;
        let value = work(&tx).await?;
        commit(tx).await?;
        Ok(Some(value))
    }
    .await;
    seconds.observe(started.elapsed().as_secs_f64());
    if !matches!(done, Ok(None)) {
        client.answered();
    }
    done
}
