//! [`Owner`]: one replica's part in the fence. It runs [`Beat`]s against
//! Postgres and the bucket, polls the generation, and answers whether this
//! replica may write.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use hyper::body::Bytes;
use tokio::time::timeout;

use super::beat::{Answer, Ask, Beat, Found, Outcome, names};
use super::record::{DbIdentity, Id, OwnerRecord};
use super::{Ownership, RECORD_LIMIT, Reading, VALIDITY};
use crate::bucket::{Attempts, BucketError, Client, Condition, Key, Owned, Slot};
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
/// A backend of the server, told from a later one that has its process id.
#[derive(Clone, Copy)]
struct Backend {
    pid: i32,
    started: SystemTime,
}

impl Backend {
    /// From a row of `pid` and `backend_start`; `None` where the role is not
    /// shown them.
    fn shown(row: &tokio_postgres::Row) -> Option<Self> {
        Some(Self {
            pid: row.try_get::<_, Option<i32>>(0).ok()??,
            started: row.try_get::<_, Option<SystemTime>>(1).ok()??,
        })
    }
}

/// Whether it has been said that a lost lock session cannot be ended: once in
/// a replica's life.
#[derive(Default)]
struct Said(bool);

impl Said {
    /// A session was lost, and the server refused to end it.
    fn not_ended(&mut self, why: &str) {
        if !std::mem::replace(&mut self.0, true) {
            tracing::warn!(
                error = why,
                "a lost ownership session of this replica cannot be ended here; its lock \
                 comes free after idle_session_timeout"
            );
        }
    }

    /// None is lost yet, and this one could not be ended if it were.
    fn could_not_end(&mut self, why: &str) {
        if !std::mem::replace(&mut self.0, true) {
            tracing::warn!(
                error = why,
                "if this replica loses its ownership session, it cannot end it; the lock then \
                 comes free after idle_session_timeout"
            );
        }
    }
}

/// The record's PUT and GET: one attempt, in the fence's own slot. The next
/// beat writes the same pending pair again.
const RECORD_ATTEMPTS: Attempts<'static> = Attempts {
    timeout: RECORD_LIMIT,
    retries: 0,
    may_write: &|| true,
    slot: Slot::Fence,
};

/// Why a beat ended without an outcome.
#[derive(Debug, thiserror::Error)]
enum BeatError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Bucket(#[from] BucketError),
    #[error("no answer in time")]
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
    /// The generation advanced, and this replica is not owner-valid from it.
    Lapsed,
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
            // An advance dated before an outage, or a recovered one, may give
            // no validity; the next one does.
            Self::Recovered | Self::Lapsed => Duration::ZERO,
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
    /// The backend that last took the lock, until it is given up or another
    /// takes it.
    locked_by: Option<Backend>,
    said: Said,
    /// Set after a beat found the record naming another database. It competes
    /// again once the record names this one.
    stopped: bool,
    /// Set by a turn that answered [`Tick::Lapsed`], for the next.
    hurried: bool,
}

/// How long a whole turn of the heartbeat and a whole poll may take, which
/// bounds every await inside them, and how long one step on the lock's session
/// may take, which keeps a silent session from using up a turn.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) turn: Duration,
    pub(crate) poll: Duration,
    pub(crate) statement: Duration,
}

pub(crate) struct Owner {
    database: Database,
    pool: Pool,
    bucket: Arc<Client>,
    record_key: Key,
    identity: DbIdentity,
    clock: Arc<dyn Clock>,
    /// When this replica started.
    started: Duration,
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
            started: clock.boot_now(),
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
    pub(crate) fn admit(&self, (before, sent): (Option<u64>, Duration), read: &meta::Meta) -> bool {
        let now = self.clock.boot_now();
        self.seen().admit(before, read.reading(), sent, now)
    }

    fn observe(&self, reading: Reading, sent: Duration) {
        self.seen().observe(reading, sent);
    }

    /// A server the database has left, an old primary that still runs, takes
    /// connections and answers them, and `target_session_attrs` is asked only
    /// of a new one. So a replica that may not write connects again, unless it
    /// is too new to have seen an advance.
    fn connect_again(&self) {
        let now = self.clock.boot_now();
        if now < self.started + VALIDITY || self.seen().is_valid(now) {
            return;
        }
        self.pool.drop_idle();
        // A turn in progress has the session; a later poll drops it.
        if let Ok(mut holder) = self.holder.try_lock()
            && !holder.holds
        {
            holder.session = None;
        }
    }

    /// Reads the generation once, within the poll's limit. A poll that runs
    /// out of time closes its connection and every idle one: they were made
    /// over the same path, and each would cost a later poll its limit.
    pub(crate) async fn poll(&self) -> Result<(), DbError> {
        self.connect_again();
        let poll = async {
            let client = self.pool.get().await?;
            let sent = self.clock.boot_now();
            let found = meta::read(&*client).await;
            client.answered();
            if let Some(found) = found? {
                self.observe(found.reading(), sent);
            }
            Ok(())
        };
        timeout(self.limits.poll, poll).await.unwrap_or_else(|_| {
            self.pool.drop_idle();
            Err(DbError::Unreachable("no answer to the poll".to_owned()))
        })
    }

    /// Takes lock 3 if it is free, and beats once if this replica holds it,
    /// all within the turn's limit.
    pub(crate) async fn beat(&self) -> Tick {
        let mut holder = self.holder.lock().await;
        let turn = async {
            let tick = self.turn(&mut holder).await?;
            if matches!(tick, Tick::NotOwner | Tick::Failed) {
                self.release(&mut holder).await;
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
        let hurried = std::mem::take(&mut holder.hurried);
        if holder.stopped && !self.record_names_this().await? {
            return Ok(Tick::NotOwner);
        }
        let session = match &mut holder.session {
            Some(session) if !session.is_closed() => session,
            slot => {
                holder.holds = false;
                slot.insert(self.database.session(LOCK_SETTINGS).await?)
            }
        };
        if !holder.holds {
            // Kept until the lock is taken: a backend still busy is left, and
            // may hold the lock idle by a later turn.
            if let Some(abandoned) = holder.locked_by
                && let Err(error) = self.end(session, abandoned).await?
            {
                holder.said.not_ended(&DbError::from(error).to_string());
            }
            let backend = match self.backend(session).await? {
                Ok(backend) => Some(backend),
                Err(why) => {
                    holder.said.could_not_end(&why);
                    None
                }
            };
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
            holder.locked_by = backend;
        }
        let outcome = self.drive(session).await?;
        let was_stopped = std::mem::replace(&mut holder.stopped, outcome == Outcome::NotOwner);
        Ok(match outcome {
            // One beat is hurried, so that a cause that stays cannot make the
            // loop spin.
            Outcome::Advanced if !hurried && !self.is_valid() => {
                holder.hurried = true;
                Tick::Lapsed
            }
            Outcome::Advanced => Tick::Advanced,
            Outcome::Recovered => Tick::Recovered,
            Outcome::Retry => Tick::Failed,
            Outcome::NotOwner => {
                if !was_stopped {
                    tracing::warn!(
                        "the ownership record names another database; this replica stops \
                         advancing until it names this one"
                    );
                }
                Tick::NotOwner
            }
        })
    }

    #[cfg(feature = "testing")]
    pub(crate) async fn give_up_backend(&self, pid: i32, started: SystemTime) {
        self.holder.lock().await.locked_by = Some(Backend { pid, started });
    }

    /// Whether the record names this database, read without the lock. It says
    /// only that competing is worth it: validity comes from advances alone.
    async fn record_names_this(&self) -> Result<bool, BeatError> {
        let client = self.pool.get().await?;
        let found = meta::read(&*client).await;
        client.answered();
        let Some(meta) = found? else {
            return Ok(false);
        };
        Ok(self
            .read_record()
            .await?
            .is_some_and(|found| names(&found.record, &meta.row, &self.identity)))
    }

    /// The backend of `session`, by which it is ended if it is lost with the
    /// lock, or why it could not be.
    async fn backend(&self, session: &Session) -> Result<Result<Backend, String>, BeatError> {
        let read = self
            .answered(session.query_opt(
                "SELECT pid, backend_start, state FROM pg_stat_activity
                 WHERE pid = pg_backend_pid()",
                &[],
            ))
            .await?;
        Ok(match read {
            // With `track_activities` off, no session is ever shown as idle.
            Ok(Some(row)) if row.try_get(2).ok() == Some("disabled") => {
                Err("track_activities is off for this session".to_owned())
            }
            Ok(row) => row
                .as_ref()
                .and_then(Backend::shown)
                .ok_or_else(|| "pg_stat_activity does not show this session".to_owned()),
            Err(error) => Err(DbError::from(error).to_string()),
        })
    }

    /// Ends a session of this replica's that was given up while it held the
    /// lock, if it still waits for a request. A server that got its last one,
    /// behind a peer that passes no answer back, would hold the lock for
    /// another `idle_session_timeout`. A session that is still busy, as with a
    /// commit that waits on a standby, is left to finish.
    ///
    /// This only helps the lock come free sooner, so the server's refusal is
    /// handed back and fails no turn.
    async fn end(
        &self,
        session: &Session,
        abandoned: Backend,
    ) -> Result<Result<u64, tokio_postgres::Error>, BeatError> {
        self.answered(session.execute(
            "SELECT pg_terminate_backend(pid, 500) FROM pg_stat_activity
             WHERE pid = $1 AND backend_start = $2 AND state LIKE 'idle%'",
            &[&abandoned.pid, &abandoned.started],
        ))
        .await
    }

    /// What `work` on the lock's session answered; no answer in the step's
    /// limit fails the turn.
    async fn answered<T>(&self, work: impl Future<Output = T>) -> Result<T, BeatError> {
        timeout(self.limits.statement, work)
            .await
            .map_err(|_| BeatError::OutOfTime)
    }

    /// One step on the lock's session.
    async fn step<T, E: Into<BeatError>>(
        &self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, BeatError> {
        self.answered(work).await?.map_err(Into::into)
    }

    /// Gives up the lock, if held.
    async fn release(&self, holder: &mut Holder) {
        if holder.holds
            && let Some(session) = &holder.session
        {
            let unlocked = self
                .step(session.execute(
                    "SELECT pg_advisory_unlock($1, $2)",
                    &[&LOCK_SPACE, &OWNERSHIP_LOCK],
                ))
                .await;
            if unlocked.is_ok() {
                holder.locked_by = None;
            } else {
                holder.session = None;
            }
        }
        holder.holds = false;
    }

    /// Runs one beat, answering each thing it asks for.
    async fn drive(&self, session: &mut Session) -> Result<Outcome, BeatError> {
        let fresh = Id::random().map_err(|_| BeatError::Random)?;
        let now_ms = self.clock.now_ms();
        let (mut beat, mut ask) = Beat::start(self.identity.clone(), fresh, now_ms);
        loop {
            let answer = match ask {
                Ask::ReadRecord => Answer::Record(self.read_record().await?),
                Ask::ReadRow => {
                    let sent = self.clock.boot_now();
                    let found = self
                        .step(meta::read(&**session))
                        .await?
                        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?;
                    self.observe(found.reading(), sent);
                    Answer::Row(found.row)
                }
                Ask::Prepare {
                    owner_id,
                    pending,
                    seen,
                } => {
                    let prepare = async {
                        let tx = session.transaction().await?;
                        let prepared = meta::prepare(&tx, owner_id, pending, seen).await?;
                        commit(tx).await?;
                        Ok::<_, DbError>(prepared)
                    };
                    Answer::Prepared(self.step(prepare).await?)
                }
                Ask::Put { record, etag } => Answer::Put(self.put_record(&record, etag).await?),
                Ask::Finish { owner_id, pending } => {
                    let sent = self.clock.boot_now();
                    let finish = async {
                        let tx = session.transaction().await?;
                        let finished = meta::finish(&tx, owner_id, pending).await?;
                        commit(tx).await?;
                        Ok::<_, DbError>(finished)
                    };
                    let finished = self.step(finish).await?;
                    if let Some(server) = finished {
                        let reading = Reading {
                            server,
                            generation: pending.generation,
                            pending: false,
                        };
                        self.observe(reading, sent);
                    }
                    Answer::Finished(finished.is_some())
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
