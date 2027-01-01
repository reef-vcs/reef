//! How this crate's tests reach inside a replica: a clock they move, the
//! loops' intervals, and [`Hooks`]. No hook is an RPC.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use prometheus_client::registry::Registry;
use reef_api::store::auth::ScopeAuthorizer;

use crate::bucket::Bucket;
use crate::clock::{Clock, SystemClock};
use crate::config::Config;
use crate::db::Pooled;
use crate::owner::Tick;
use crate::server::Seams;
pub use crate::server::Timings;
pub use crate::store::Knobs;
use crate::store::{StartError, Store};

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

    /// Whether this replica may write now.
    pub fn is_owner_valid(&self) -> bool {
        self.0.replica.owner.held().is_some()
    }
}
