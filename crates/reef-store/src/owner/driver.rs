//! [`Owner`]: one replica's part in the fence. It runs [`Beat`]s against
//! Postgres and the bucket, polls the generation, and answers whether this
//! replica may write.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyper::body::Bytes;
use tokio::time::timeout;

use super::Ownership;
use super::beat::{Answer, Ask, Beat, Found, Outcome};
use super::record::{DbIdentity, Id, OwnerRecord, Row};
use crate::bucket::{Attempts, BucketError, Client, Condition, Key, Owned};
use crate::clock::Clock;
use crate::config::OwnershipConfig;
use crate::db::{Database, DbError, Pool, Session, commit, meta};
use crate::locks::{LOCK_SPACE, OWNERSHIP_LOCK};

/// What the lock's session sets. The timeouts give up a stalled holder's
/// lock. No timeout ends a commit that waits on a standby, and the fence's
/// safety rests on none of them.
const LOCK_SETTINGS: &str = "-c statement_timeout=5s -c lock_timeout=2s \
     -c idle_session_timeout=20s -c idle_in_transaction_session_timeout=10s \
     -c synchronous_commit=on";
/// The record's PUT and GET: one attempt. The next beat writes the same
/// pending pair again.
const RECORD_ATTEMPTS: Attempts<'static> = Attempts {
    timeout: Duration::from_secs(5),
    retries: 0,
    may_write: &|| true,
};

/// Why a beat ended without an outcome.
#[derive(Debug, thiserror::Error)]
enum BeatError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Bucket(#[from] BucketError),
    #[error("the turn ran out of time")]
    OutOfTime,
    #[error("the system's random source failed")]
    Random,
}

impl From<tokio_postgres::Error> for BeatError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Db(error.into())
    }
}

/// What one turn at the lock did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tick {
    /// The generation advanced.
    Advanced,
    /// A lost step 4 was committed.
    Recovered,
    /// The record names another database.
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
            // The recovered advance may give no validity; the next one does.
            Self::Recovered => Duration::ZERO,
            Self::Failed => retry,
            Self::NotOwner | Self::NotHolder => poll,
        }
    }
}

/// The lock's session, and why this replica is not competing for it.
#[derive(Default)]
struct Holder {
    session: Option<Session>,
    holds: bool,
    /// Set after a beat found the record naming another database: the
    /// database's `owner_id` then. Only a new one is worth another try.
    stopped_for: Option<Id>,
}

/// How long a whole turn of the heartbeat and a whole poll may take. Each
/// bounds every await inside it, so that none needs a limit of its own.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) turn: Duration,
    pub(crate) poll: Duration,
}

pub(crate) struct Owner {
    database: Database,
    pool: Pool,
    bucket: Arc<Client>,
    record_key: Key,
    identity: DbIdentity,
    clock: Arc<dyn Clock>,
    limits: Limits,
    seen: Mutex<Ownership>,
    holder: tokio::sync::Mutex<Holder>,
}

/// What tells this database from a copy of it (ADR 0129 decision 8).
pub(crate) async fn identity(
    database: &Database,
    pool: &Pool,
    config: &OwnershipConfig,
) -> Result<DbIdentity, DbError> {
    let client = pool.get().await?;
    let system_identifier = if let Some(identifier) = config.system_identifier {
        identifier
    } else {
        let row = client
            .query_one("SELECT system_identifier FROM pg_control_system()", &[])
            .await?;
        row.get::<_, i64>(0).cast_unsigned()
    };
    let row = client
        .query_one(
            "SELECT oid FROM pg_database WHERE datname = current_database()",
            &[],
        )
        .await?;
    client.answered();
    Ok(DbIdentity {
        system_identifier,
        database_oid: row.get(0),
        instance: config
            .instance
            .clone()
            .unwrap_or_else(|| database.address()),
    })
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
        identity: DbIdentity,
        clock: Arc<dyn Clock>,
        limits: Limits,
    ) -> Self {
        Self {
            database,
            pool,
            bucket,
            record_key,
            identity,
            clock,
            limits,
            seen: Mutex::default(),
            holder: tokio::sync::Mutex::default(),
        }
    }

    fn seen(&self) -> MutexGuard<'_, Ownership> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this replica may write now.
    pub(crate) fn is_valid(&self) -> bool {
        self.seen().is_valid(self.clock.boot_now())
    }

    /// The highest generation seen, and the time: what a write takes before
    /// it sends the statement that [`Owner::admit`] judges.
    pub(crate) fn before_write(&self) -> (Option<u64>, Duration) {
        (self.seen().generation(), self.clock.boot_now())
    }

    /// Whether a write may commit, given what its transaction read.
    pub(crate) fn admit(&self, (before, sent): (Option<u64>, Duration), row: &Row) -> bool {
        let now = self.clock.boot_now();
        self.seen()
            .admit(before, row.generation, row.pending.is_some(), sent, now)
    }

    fn observe(&self, row: &Row, sent: Duration) {
        self.seen()
            .observe(row.generation, row.pending.is_some(), sent);
    }

    /// Reads the generation once, within the poll's limit. A poll that runs
    /// out of time drops its connection, which closes it.
    pub(crate) async fn poll(&self) -> Result<(), DbError> {
        let poll = async {
            let client = self.pool.get().await?;
            let sent = self.clock.boot_now();
            let found = meta::read(&*client).await;
            client.answered();
            if let Some(found) = found? {
                self.observe(&found.row, sent);
            }
            Ok(())
        };
        timeout(self.limits.poll, poll)
            .await
            .unwrap_or_else(|_| Err(DbError::Unreachable("no answer to the poll".to_owned())))
    }

    /// Takes lock 3 if it is free, and beats once if this replica holds it,
    /// all within the turn's limit.
    pub(crate) async fn beat(&self) -> Tick {
        let mut holder = self.holder.lock().await;
        let turn = async {
            let tick = self.turn(&mut holder).await?;
            if matches!(tick, Tick::NotOwner | Tick::Failed) {
                release(&mut holder).await;
            }
            Ok(tick)
        };
        let error = match timeout(self.limits.turn, turn).await {
            Ok(Ok(tick)) => return tick,
            Ok(Err(error)) => error,
            // The model lets a beat stop at any point.
            Err(_) => BeatError::OutOfTime,
        };
        tracing::warn!(error = %error, "the ownership heartbeat failed");
        // Closing the session gives up the lock, whatever state it is in.
        holder.session = None;
        holder.holds = false;
        Tick::Failed
    }

    async fn turn(&self, holder: &mut Holder) -> Result<Tick, BeatError> {
        if let Some(stopped) = holder.stopped_for {
            let client = self.pool.get().await?;
            let found = meta::read(&*client).await;
            client.answered();
            match found? {
                Some(found) if found.row.owner_id == stopped => return Ok(Tick::NotOwner),
                _ => holder.stopped_for = None,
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
            let taken = session
                .query_one(
                    "SELECT pg_try_advisory_lock($1, $2)",
                    &[&LOCK_SPACE, &OWNERSHIP_LOCK],
                )
                .await?;
            holder.holds = taken.get(0);
            if !holder.holds {
                return Ok(Tick::NotHolder);
            }
        }
        let mut owner_id = None;
        let outcome = self.drive(session, &mut owner_id).await?;
        Ok(match outcome {
            Outcome::Advanced => Tick::Advanced,
            Outcome::Recovered => Tick::Recovered,
            Outcome::Retry => Tick::Failed,
            Outcome::NotOwner => {
                tracing::warn!(
                    "the ownership record names another database; this replica stops advancing"
                );
                holder.stopped_for = owner_id;
                Tick::NotOwner
            }
        })
    }

    /// Runs one beat, answering each thing it asks for.
    async fn drive(
        &self,
        session: &mut Session,
        owner_id: &mut Option<Id>,
    ) -> Result<Outcome, BeatError> {
        let fresh = Id::random().map_err(|_| BeatError::Random)?;
        let now_ms = self.clock.now_ms();
        let (mut beat, mut ask) = Beat::start(self.identity.clone(), fresh, now_ms);
        loop {
            let answer = match ask {
                Ask::ReadRecord => Answer::Record(self.read_record().await?),
                Ask::ReadRow => {
                    let sent = self.clock.boot_now();
                    let found = meta::read(&**session)
                        .await?
                        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?;
                    self.observe(&found.row, sent);
                    *owner_id = Some(found.row.owner_id);
                    Answer::Row(found.row)
                }
                Ask::Prepare {
                    owner_id,
                    pending,
                    seen,
                } => {
                    let tx = session.transaction().await?;
                    let prepared = meta::prepare(&tx, owner_id, pending, seen).await?;
                    commit(tx).await?;
                    Answer::Prepared(prepared)
                }
                Ask::Put { record, etag } => Answer::Put(self.put_record(&record, etag).await?),
                Ask::Finish { owner_id, pending } => {
                    let sent = self.clock.boot_now();
                    let tx = session.transaction().await?;
                    let finished = meta::finish(&tx, owner_id, pending).await?;
                    commit(tx).await?;
                    if finished {
                        self.seen().observe(pending.generation, false, sent);
                    }
                    Answer::Finished(finished)
                }
                Ask::Done(outcome) => return Ok(outcome),
            };
            ask = beat.step(answer);
        }
    }

    async fn read_record(&self) -> Result<Option<Found>, BucketError> {
        let found = self
            .bucket
            .get_with(&self.record_key, None, RECORD_ATTEMPTS)
            .await?;
        Ok(found.and_then(|(body, etag)| parse_record(&body).map(|record| Found { record, etag })))
    }

    /// PUTs `record` over the object with `etag`; whether the key holds this
    /// write.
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

/// Gives up the lock, if held.
async fn release(holder: &mut Holder) {
    if holder.holds
        && let Some(session) = &holder.session
    {
        let unlocked = session
            .execute(
                "SELECT pg_advisory_unlock($1, $2)",
                &[&LOCK_SPACE, &OWNERSHIP_LOCK],
            )
            .await;
        if unlocked.is_err() {
            holder.session = None;
        }
    }
    holder.holds = false;
}
