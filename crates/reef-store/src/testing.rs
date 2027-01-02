//! How this crate's tests reach inside a replica: a clock they move, the
//! loops' intervals, and [`Hooks`]. No hook is an RPC.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use prometheus_client::registry::Registry;
use reef_api::store::auth::ScopeAuthorizer;
use reef_objects::ObjectId;
use reef_store_core::fetch::Read;
use tokio::sync::Semaphore;

use crate::bucket::Bucket;
use crate::clock::{Clock, SystemClock};
use crate::config::Config;
use crate::db::{Database, DbError, Pooled, objects};
use crate::metrics::StoreMetrics;
use crate::owner::Tick;
pub use crate::server::Timings;
use crate::server::{Seams, ServerHandle};
pub use crate::store::Knobs;
use crate::store::{ObjectReader, Replica, StartError, Store, bucket_client};

/// The machine's clocks, moved forward by a test.
#[derive(Debug, Default)]
pub struct ManualClock {
    ahead_ms: AtomicU64,
}

impl ManualClock {
    /// Moves both clocks forward, as a sleep of the host does.
    pub fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.ahead_ms.fetch_add(ms, Ordering::Relaxed);
    }

    fn ahead(&self) -> Duration {
        Duration::from_millis(self.ahead_ms.load(Ordering::Relaxed))
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        let ahead = i64::try_from(self.ahead().as_millis()).unwrap_or(i64::MAX);
        SystemClock.now_ms().saturating_add(ahead)
    }

    fn boot_now(&self) -> Duration {
        SystemClock.boot_now() + self.ahead()
    }
}

impl Store {
    /// [`Store::open`] with the loops' intervals set.
    pub async fn open_with(
        config: &Config,
        bucket: Arc<dyn Bucket>,
        clock: Arc<dyn Clock>,
        knobs: Knobs,
    ) -> Result<Self, StartError> {
        let authorizer = Arc::new(ScopeAuthorizer);
        let mut registry = Registry::default();
        Self::start(config, bucket, clock, authorizer, knobs, &mut registry).await
    }

    /// The hooks into this replica.
    pub fn hooks(&self) -> Hooks<'_> {
        Hooks(self)
    }
}

impl Seams {
    /// Sets the server's intervals and limits.
    #[must_use]
    pub fn with_timings(mut self, timings: Timings) -> Self {
        self.timings = timings;
        self
    }
}

/// Reads objects as a tool that has only the database and the bucket does:
/// no lease and no replica. `repository` is its 16-hex id.
#[allow(
    clippy::expect_used,
    reason = "a test's helper: a panic is the failure report"
)]
pub async fn read_objects(
    config: &Config,
    bucket: Arc<dyn Bucket>,
    repository: &str,
    ids: &[ObjectId],
) -> Vec<(ObjectId, Option<Vec<u8>>)> {
    let database = Database::new(&config.database).expect("a database configuration");
    let pool = database.pool(2).expect("a pool");
    let mut registry = Registry::default();
    let reader = ObjectReader::new(
        pool,
        bucket_client(bucket, &mut registry),
        config.bucket.prefix.clone(),
        StoreMetrics::register(&mut registry),
    );
    let repository = repository.parse().expect("a repository id");
    let read = reader.read(repository, ids).await.expect("a read");
    read.into_iter()
        .map(|(id, bytes)| (id, bytes.map(|bytes| bytes.to_vec())))
        .collect()
}

/// The ids one query of a fetch's planning answers when it starts at `ids`,
/// or why Postgres ended it, which it does after `within`.
#[allow(
    clippy::expect_used,
    reason = "a test's helper: a panic is the failure report"
)]
pub async fn ancestors(
    config: &Config,
    repository: &str,
    ids: &[ObjectId],
    within: Duration,
) -> Result<Vec<ObjectId>, String> {
    let database = Database::new(&config.database).expect("a database configuration");
    let pool = database.pool(1).expect("a pool");
    let repository = repository.parse().expect("a repository id");
    let read = everything(ids);
    pool.read_in_transaction(async |client| {
        let mut found = Vec::new();
        objects::ancestors(client, repository, &read, within, |rows| {
            found.extend(rows.into_iter().map(|(id, _)| id));
            true
        })
        .await?;
        Ok(found)
    })
    .await
    .map_err(|error| error.to_string())
}

/// The Postgres sessions of one pooled connection's worth of a replica: the one
/// that ran a planning query whose caller wanted no more than its first rows,
/// and the one that ran the read after it.
#[allow(
    clippy::expect_used,
    reason = "a test's helper: a panic is the failure report"
)]
pub async fn sessions_around_a_stopped_query(
    config: &Config,
    repository: &str,
    ids: &[ObjectId],
) -> (i32, i32) {
    let database = Database::new(&config.database).expect("a database configuration");
    let pool = database.pool(1).expect("a pool");
    let repository = repository.parse().expect("a repository id");
    let session = async |client: &tokio_postgres::Client| -> Result<i32, DbError> {
        let row = client.query_one("SELECT pg_backend_pid()", &[]).await?;
        Ok(row.get(0))
    };
    let read = everything(ids);
    let stopped = pool
        .read_in_transaction(async |client| {
            let stopped = session(client).await?;
            let within = Duration::from_secs(6);
            objects::ancestors(client, repository, &read, within, |_| false).await?;
            Ok(stopped)
        })
        .await
        .expect("a query");
    (stopped, pool.read(session).await.expect("a query"))
}

/// A query for all that `ids` reach, as far as one goes.
fn everything(ids: &[ObjectId]) -> Read {
    Read {
        from: ids.to_vec(),
        floor: 0,
        limit: 10_000,
    }
}

/// Every pooled connection of one replica.
#[must_use]
pub struct TakenPool(Vec<Pooled>);

impl TakenPool {
    /// Returns them to the pool, as requests that are answered do. Dropped
    /// instead, they are closed.
    pub fn give_back(self) {
        self.0.into_iter().for_each(Pooled::answered);
    }
}

/// How one replica's fetch streams are framed, for the suite to change.
pub struct Framing(Arc<Replica>);

impl Framing {
    /// Limits the whole objects of a frame to `bytes`, or removes the limit.
    pub fn set_frame_bytes(&self, bytes: Option<usize>) {
        let bytes = bytes.unwrap_or(0);
        self.0.frame_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Ends the fetch streams that follow after `frames` frames, without
    /// `done`, or lets them run.
    pub fn cut_after(&self, frames: Option<u32>) {
        let frames = frames.map_or(usize::MAX, |frames| frames as usize);
        self.0.cut_after.store(frames, Ordering::Relaxed);
    }
}

impl ServerHandle {
    /// The places this server's fetch plans walk their trees in.
    #[must_use]
    pub fn walk_places(&self) -> Arc<Semaphore> {
        self.walks.clone()
    }
}

/// One replica's insides.
#[derive(Clone, Copy)]
pub struct Hooks<'a>(&'a Store);

impl Hooks<'_> {
    /// Takes lock 3 if it is free and beats once: `advanced`, `not_owner`,
    /// `not_holder` or `failed`.
    pub async fn beat(&self) -> &'static str {
        match self.0.replica.owner.beat().await {
            Tick::Advanced => "advanced",
            Tick::NotOwner => "not_owner",
            Tick::NotHolder => "not_holder",
            Tick::Failed => "failed",
        }
    }

    /// Renews the lease once, as the poll loop does; whether the record and
    /// the row were read.
    pub async fn poll(&self) -> bool {
        self.0.replica.owner.renew_and_log().await
    }

    /// Takes every pooled connection, as requests that do not answer do, and
    /// holds them until the answer is dropped.
    pub async fn take_the_pool(&self) -> TakenPool {
        let mut taken = Vec::new();
        // The last try waits out the acquire timeout with the pool empty.
        while let Ok(connection) = self.0.replica.pool.get().await {
            taken.push(connection);
        }
        TakenPool(taken)
    }

    /// The framing of this replica's fetch streams.
    pub fn framing(&self) -> Framing {
        Framing(self.0.replica.clone())
    }

    /// Whether this replica may write now.
    pub fn is_owner_valid(&self) -> bool {
        self.0.replica.owner.held().is_some()
    }
}
