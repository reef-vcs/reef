//! How this crate's tests reach inside a replica: a clock they move, the
//! loops' intervals, and [`Hooks`]. No hook is an RPC.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::bucket::Bucket;
use crate::clock::{Clock, SystemClock};
use crate::config::Config;
use crate::owner::Tick;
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
        Self::start(config, bucket, clock, knobs).await
    }

    /// The hooks into this replica.
    pub fn hooks(&self) -> Hooks<'_> {
        Hooks(self)
    }
}

/// One replica's insides.
#[derive(Clone, Copy)]
pub struct Hooks<'a>(&'a Store);

impl Hooks<'_> {
    /// Takes lock 3 if it is free and beats once: `advanced`, `lapsed`,
    /// `recovered`, `not_owner`, `not_holder` or `failed`.
    pub async fn beat(&self) -> &'static str {
        match self.0.replica.owner.beat().await {
            Tick::Advanced => "advanced",
            Tick::Lapsed => "lapsed",
            Tick::Recovered => "recovered",
            Tick::NotOwner => "not_owner",
            Tick::NotHolder => "not_holder",
            Tick::Failed => "failed",
        }
    }

    /// Reads the generation once; whether it was read.
    pub async fn poll(&self) -> bool {
        let polled = self.0.replica.owner.poll().await;
        if let Err(error) = &polled {
            tracing::warn!(error = %error, "the ownership poll failed");
        }
        polled.is_ok()
    }

    /// Has this replica take the backend with `pid` that started at `started`
    /// for the one that held the lock in a session it gave up.
    pub async fn give_up_backend(&self, pid: i32, started: SystemTime) {
        self.0.replica.owner.give_up_backend(pid, started).await;
    }

    /// Whether this replica may write now.
    pub fn is_owner_valid(&self) -> bool {
        self.0.replica.owner.is_valid()
    }
}
