//! [`Owner`]: one replica's part in the fence. It renews the [`Lease`] from the
//! bucket, runs [`Beat`]s against Postgres and the bucket, and answers whether
//! this replica may write, and from which rows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyper::body::Bytes;
use tokio::time::{sleep, timeout};
use tokio_postgres::GenericClient;

use super::RECORD_LIMIT;
use super::beat::{Answer, Ask, Beat, Found, Outcome};
use super::lease::{Held, LEASE, Lease};
use super::record::{DbIdentity, Here, Id, OwnerRecord, Row};
use crate::bucket::{Attempts, BucketError, Client, Condition, Key, Owned, Slot};
use crate::clock::Clock;
use crate::config::OwnershipConfig;
use crate::db::meta::{self, Meta};
use crate::db::{Database, DbError, Pool, Session, commit};
use crate::locks::{LOCK_SPACE, OWNERSHIP_LOCK};

/// What the lock's session sets. The timeouts give up a stalled holder's lock.
/// No timeout ends a commit that waits on a standby, and the fence's safety
/// rests on none of them.
const LOCK_SETTINGS: &str = "-c statement_timeout=5s -c lock_timeout=2s \
     -c idle_session_timeout=20s -c idle_in_transaction_session_timeout=10s \
     -c synchronous_commit=on";

/// How often a write still unanswered looks at what has been heard.
const MOVED_ON_CHECK: Duration = Duration::from_secs(1);

/// The record's PUT and GET: one attempt, beside the replica's other requests.
/// The next renewal or beat makes another.
const RECORD_ATTEMPTS: Attempts<'static> = Attempts {
    timeout: RECORD_LIMIT,
    retries: 0,
    may_write: &|| true,
    slot: Slot::Fence,
};

/// Why a beat or a renewal ended early.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FenceError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Bucket(#[from] BucketError),
    #[error("no answer in time")]
    OutOfTime,
    /// A renewal read the record and not the row beside it.
    #[error("{0}")]
    Row(DbError),
    #[error("the system's random source failed")]
    Random,
}

impl From<tokio_postgres::Error> for FenceError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Db(error.into())
    }
}

/// Why the record the bucket answers with gives this replica no lease.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Refusal {
    Missing,
    Unreadable,
    /// It names another database.
    Another,
    /// It calls its bucket by another name than this one has.
    Elsewhere(String),
}

/// What one turn at the lock did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tick {
    /// The record holds the next generation.
    Advanced,
    /// The record names another database, or this server lacks its last
    /// commit.
    NotOwner,
    /// Another replica holds the lock.
    NotHolder,
    /// The beat failed or lost a race.
    Failed,
}

impl Tick {
    /// How long until the next turn.
    pub(crate) fn wait(self, beat: Duration, retry: Duration, poll: Duration) -> Duration {
        match self {
            Self::Advanced => beat,
            Self::Failed => retry,
            Self::NotOwner | Self::NotHolder => poll,
        }
    }
}

/// How long a whole turn of the heartbeat, a renewal's read of the row and one
/// step on the lock's session may take.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) turn: Duration,
    pub(crate) poll: Duration,
    pub(crate) statement: Duration,
}

/// The lock's session.
#[derive(Default)]
struct Holder {
    session: Option<Session>,
    holds: bool,
}

pub(crate) struct Owner {
    database: Database,
    pool: Pool,
    bucket: Arc<Client>,
    record_key: Key,
    here: Here,
    /// `ownership.system_identifier`, for reading a row.
    system_identifier: Option<u64>,
    /// Whether the last row read came from another database, so that it is
    /// said once.
    elsewhere: AtomicBool,
    clock: Arc<dyn Clock>,
    limits: Limits,
    lease: Mutex<Lease>,
    /// What was last said of the record, so that each change is said once.
    refused: Mutex<Option<Refusal>>,
    /// Whether the last row read did not cover the record, so that it is said
    /// once.
    behind: AtomicBool,
    holder: tokio::sync::Mutex<Holder>,
}

/// The database and bucket a replica was started on, and how the database is
/// asked who it is.
pub(crate) struct Home {
    pub(crate) here: Here,
    /// `ownership.system_identifier`, for a role that may not ask the server.
    pub(crate) system_identifier: Option<u64>,
}

/// What the database `row` came from is, to the fence.
pub(crate) fn identity(row: Row, database: &Database, config: &OwnershipConfig) -> DbIdentity {
    DbIdentity {
        system_identifier: row.system_identifier,
        database_oid: row.database_oid,
        instance: config
            .instance
            .clone()
            .unwrap_or_else(|| database.address()),
    }
}

/// The record in `body`; `None` for what is not one.
pub(crate) fn parse_record(body: &[u8]) -> Option<OwnerRecord> {
    serde_json::from_slice(body).ok()
}

/// The record's bytes.
pub(crate) fn record_body(record: &OwnerRecord) -> Bytes {
    // A struct of strings and integers always serializes.
    Bytes::from(serde_json::to_vec(record).unwrap_or_default())
}

impl Owner {
    pub(crate) fn new(
        database: Database,
        pool: Pool,
        bucket: Arc<Client>,
        record_key: Key,
        home: Home,
        clock: Arc<dyn Clock>,
        limits: Limits,
    ) -> Self {
        Self {
            database,
            pool,
            bucket,
            record_key,
            here: home.here,
            system_identifier: home.system_identifier,
            elsewhere: AtomicBool::new(false),
            clock,
            limits,
            lease: Mutex::default(),
            refused: Mutex::default(),
            behind: AtomicBool::new(false),
            holder: tokio::sync::Mutex::default(),
        }
    }

    fn lease(&self) -> MutexGuard<'_, Lease> {
        self.lease.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The record this replica may act under now. A request takes it before
    /// the statement whose row it judges.
    pub(crate) fn held(&self) -> Option<Held> {
        self.lease().held(&self.here, self.clock.boot_now())
    }

    /// How long the record has stood as it is, to this replica.
    pub(crate) fn record_unchanged(&self) -> Duration {
        self.lease().unchanged(self.clock.boot_now())
    }

    /// Whether what `held` allowed is still allowed. Asked before every attempt
    /// to write the bucket.
    pub(crate) fn still(&self, held: &Held) -> bool {
        self.lease().still(held, &self.here, self.clock.boot_now())
    }

    /// Reads the row, and which database answers.
    pub(crate) async fn read_row(
        &self,
        client: &impl GenericClient,
    ) -> Result<Option<Meta>, DbError> {
        let found = meta::read(client, self.system_identifier).await?;
        if let Some(found) = &found {
            self.saw(&found.row);
        }
        Ok(found)
    }

    /// Logs a change between reaching the database this replica was started
    /// on and reaching another.
    fn saw(&self, row: &Row) {
        let elsewhere = !row.is_of(&self.here.identity);
        if self.elsewhere.swap(elsewhere, Ordering::Relaxed) == elsewhere {
            return;
        }
        if elsewhere {
            tracing::warn!(
                database_oid = row.database_oid,
                system_identifier = row.system_identifier,
                "the database that answers is not the one this replica was started on; it \
                 writes nothing until it is restarted or reaches its own again"
            );
        } else {
            tracing::info!("this replica reaches the database it was started on again");
        }
    }

    /// Whether a transaction that read `row` is on the database this replica
    /// was started on, on a server that holds `held`'s commit. If not, no idle
    /// connection is trusted either; the caller closes its own.
    pub(crate) fn covers(&self, held: &Held, row: &Row) -> bool {
        if !row.is_of(&self.here.identity) {
            self.pool.drop_idle();
            return false;
        }
        let covers = held.covers(row);
        if covers {
            self.behind.store(false, Ordering::Relaxed);
        } else {
            self.fell_behind();
            self.pool.drop_idle();
        }
        covers
    }

    /// Resolves once the record has advanced two generations past the one
    /// this replica knows now, which a write is about to be sent under.
    ///
    /// A beat's commit waits for the standby as any commit does, and a standby
    /// acknowledges in log order. So a write still unanswered after two later
    /// beats were acknowledged is not on the server that beats. The record
    /// known now may be an old one, so a write on that server can be given up
    /// once, which costs its caller an answer. With the standby gone no beat is
    /// acknowledged: the record heard catches up once at most and then stands
    /// still, so later writes keep their slots and their server processes stay
    /// within them.
    pub(crate) fn moved_on(self: &Arc<Self>) -> impl Future<Output = ()> + use<> {
        let owner = self.clone();
        let sent = self.lease().generation(&self.here);
        async move {
            while sent
                .zip(owner.lease().generation(&owner.here))
                .is_none_or(|(sent, now)| now < sent + 2)
            {
                sleep(MOVED_ON_CHECK).await;
            }
        }
    }

    fn fell_behind(&self) {
        if !self.behind.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "the database server that answers lacks the ownership record's last commit: \
                 it is an old primary, or a database that was restored or rewound"
            );
        }
    }

    /// GETs the record, which renews the lease, and then sees that the pool is
    /// on a server that holds its commit.
    pub(crate) async fn renew(&self) -> Result<(), FenceError> {
        self.read_record().await?;
        if self.record_unchanged() >= LEASE {
            // Nobody beats. These sessions may be on a server the database has
            // left, where a dead holder's backend still has the lock.
            self.pool.drop_idle();
            // A turn in progress has the session; a later renewal drops it.
            if let Ok(mut holder) = self.holder.try_lock()
                && !holder.holds
            {
                holder.session = None;
            }
        }
        let Some(held) = self.held() else {
            return Ok(());
        };
        let check = async {
            let client = self.pool.get().await?;
            let found = self.read_row(&*client).await;
            let elsewhere = matches!(&found, Ok(Some(found)) if !self.covers(&held, &found.row));
            if !elsewhere {
                client.answered();
            }
            found.map(drop)
        };
        // A read that runs out of time closes its connection and every idle
        // one: they were made over the same path.
        let Ok(checked) = timeout(self.limits.poll, check).await else {
            self.pool.drop_idle();
            return Err(FenceError::Row(DbError::Unreachable(
                "no answer in time".to_owned(),
            )));
        };
        checked.map_err(FenceError::Row)
    }

    /// [`Owner::renew`], logging what failed; whether both were read.
    pub(crate) async fn renew_and_log(&self) -> bool {
        match self.renew().await {
            Ok(()) => return true,
            Err(FenceError::Row(error)) => tracing::warn!(
                error = %error,
                "the ownership lease was renewed, but the database's row could not be read"
            ),
            Err(error) => {
                tracing::warn!(error = %error, "the ownership lease was not renewed");
            }
        }
        false
    }

    /// Takes lock 3 if it is free, and beats once if this replica holds it,
    /// all within the turn's limit.
    pub(crate) async fn beat(&self) -> Tick {
        let mut holder = self.holder.lock().await;
        let tick = match timeout(self.limits.turn, self.turn(&mut holder)).await {
            Ok(Ok(tick)) => tick,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "the ownership heartbeat failed");
                Tick::Failed
            }
            // The model lets a beat stop at any point.
            Err(_) => {
                tracing::warn!("the ownership heartbeat ran out of time");
                Tick::Failed
            }
        };
        if matches!(tick, Tick::NotOwner | Tick::Failed) {
            // Closing the session gives up the lock, whatever state it is in,
            // and the next one reaches the server the address names now. The
            // pool's connections were made over the same path.
            holder.session = None;
            holder.holds = false;
            self.pool.drop_idle();
        }
        tick
    }

    async fn turn(&self, holder: &mut Holder) -> Result<Tick, FenceError> {
        if self.held().is_none() {
            self.read_record().await?;
            if self.held().is_none() {
                return Ok(Tick::NotOwner);
            }
        }
        let session = match &mut holder.session {
            Some(session) if !session.is_closed() => session,
            slot => {
                holder.holds = false;
                slot.insert(self.database.session(LOCK_SETTINGS).await?)
            }
        };
        if !holder.holds {
            let taken = self
                .step(session.query_one(
                    "SELECT pg_try_advisory_lock($1, $2)",
                    &[&LOCK_SPACE, &OWNERSHIP_LOCK],
                ))
                .await?;
            holder.holds = taken.get(0);
            if !holder.holds {
                return Ok(Tick::NotHolder);
            }
        }
        Ok(match self.drive(session).await? {
            Outcome::Advanced => Tick::Advanced,
            Outcome::Retry => Tick::Failed,
            Outcome::NotOwner => {
                // Where the beat's own read of the record ended the lease, that
                // has been said; else it is the row that lacks the record.
                if self.held().is_some() && !self.elsewhere.load(Ordering::Relaxed) {
                    self.fell_behind();
                }
                Tick::NotOwner
            }
        })
    }

    /// One step on the lock's session, which a silent session must not stretch
    /// into the whole turn.
    async fn step<T, E: Into<FenceError>>(
        &self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, FenceError> {
        timeout(self.limits.statement, work)
            .await
            .map_err(|_| FenceError::OutOfTime)?
            .map_err(Into::into)
    }

    /// Runs one beat, answering each thing it asks for.
    async fn drive(&self, session: &mut Session) -> Result<Outcome, FenceError> {
        let fresh = Id::random().map_err(|_| FenceError::Random)?;
        let (mut beat, mut ask) = Beat::start(self.here.clone(), fresh, self.clock.now_ms());
        loop {
            let answer = match ask {
                Ask::ReadRecord => Answer::Record(self.read_record().await?),
                Ask::ReadRow => Answer::Row(
                    self.step(self.read_row(&**session))
                        .await?
                        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?
                        .row,
                ),
                Ask::Commit { from, record } => {
                    let advance = async {
                        let tx = session.transaction().await?;
                        let moved =
                            meta::advance(&tx, from, record.generation, record.write_id).await?;
                        commit(tx).await?;
                        Ok::<_, DbError>(moved)
                    };
                    Answer::Committed(self.step(advance).await?)
                }
                Ask::Put { record, etag } => Answer::Put(self.put_record(&record, etag).await?),
                Ask::Done(outcome) => return Ok(outcome),
            };
            ask = beat.step(answer);
        }
    }

    /// GETs the record. Every answer renews the lease, or ends it, from when
    /// the GET was sent: before any wait for a slot.
    async fn read_record(&self) -> Result<Option<Found>, BucketError> {
        let sent = self.clock.boot_now();
        let answer = self
            .bucket
            .get_with(&self.record_key, None, RECORD_ATTEMPTS)
            .await?;
        let held_key = answer.is_some();
        let found = answer
            .and_then(|(body, etag)| parse_record(&body).map(|record| Found { record, etag }));
        let heard = self
            .lease()
            .hear(found.as_ref().map(|found| found.record.clone()), sent);
        if heard {
            self.say(match &found {
                None if held_key => Some(Refusal::Unreadable),
                None => Some(Refusal::Missing),
                Some(found) if found.record.identity != self.here.identity => {
                    Some(Refusal::Another)
                }
                Some(found) if !found.record.names(&self.here) => Some(Refusal::Elsewhere(
                    found.record.home.clone().unwrap_or_default(),
                )),
                Some(_) => None,
            });
        }
        Ok(found)
    }

    /// Logs a change in why the record gives no lease, or that it gives one
    /// again.
    fn say(&self, refusal: Option<Refusal>) {
        let mut said = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        if *said == refusal {
            return;
        }
        said.clone_from(&refusal);
        match refusal {
            Some(Refusal::Missing) => tracing::warn!(
                "the ownership record is missing from the bucket; this replica writes nothing \
                 until it is restored"
            ),
            Some(Refusal::Unreadable) => tracing::warn!(
                "meta/owner cannot be read as an ownership record; this replica writes nothing \
                 until it is restored"
            ),
            Some(Refusal::Another) => tracing::warn!(
                "the ownership record names another database; this replica writes nothing until \
                 it names this one"
            ),
            Some(Refusal::Elsewhere(recorded)) => tracing::warn!(
                "the ownership record says the store's files are at {recorded:?}, and this \
                 configuration reaches them as {:?}; this replica writes nothing. If both name \
                 one bucket, set bucket.instance = {recorded:?}. If this is a copy of the files, \
                 stop this replica",
                self.here.home
            ),
            None => tracing::info!("the ownership record names this database again"),
        }
    }

    /// PUTs `record` over the object with `etag`; whether the key holds this
    /// write. A PUT gives no lease.
    async fn put_record(&self, record: &OwnerRecord, etag: String) -> Result<bool, BucketError> {
        let write_id = record.write_id;
        let written = self
            .bucket
            .put_own_with(
                &self.record_key,
                record_body(record),
                Condition::IfMatch(etag),
                move |body| parse_record(body).is_some_and(|found| found.write_id == write_id),
                RECORD_ATTEMPTS,
            )
            .await?;
        Ok(matches!(written, Owned::Landed { .. }))
    }
}
