//! [`Store`]: one replica, over its database and its bucket, with
//! `RepositoryService`'s three calls as plain methods. `ObjectService`'s are
//! the replica's own, which take a repository the authorizer granted.

mod access;
mod error;
mod fetch;
mod objects;
mod parts;
mod reader;
mod write;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prometheus_client::registry::Registry;
use reef_api::store::auth::{AuthError, Authorizer, Caller};
use reef_api::store::v1;
use reef_api::v1::Access;
use reef_error::{Classify, ErrorKind};
use reef_store_core::errors::{unavailable, unavailable_cause};
use reef_store_core::limits::{
    MAX_BATCH_BYTES, MAX_BATCH_ENTRIES, MAX_CHECK_IDS, MAX_OBJECT, MAX_PART,
};
use reef_store_core::names::{RepoId, RepositoryRef};
use reef_store_core::repository::{create_operation, decide_create, name_taken, validate_create};
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_postgres::error::SqlState;
use tonic::Status;

use crate::bucket::{Bucket, BucketError, BucketMetrics, Client, Key};
use crate::clock::Clock;
use crate::config::{Config, QuotaConfig};
use crate::db::ledger::Kind;
use crate::db::repos::{self, Repository};
use crate::db::{self, Database, DbError, Pool, commit, meta, migrate};
use crate::kept::{CatchUp, Kept};
use crate::keys::Keks;
use crate::ledger::{Ledger, LedgerError};
use crate::metrics::StoreMetrics;
use crate::owner::record::{DbIdentity, Here, OwnerRecord, Row};
use crate::owner::{
    self, BEAT, Home, Limits, Owner, POLL, POLL_LIMIT, RETRY, STEP_LIMIT, TURN_LIMIT, Tick, Writes,
};
pub(crate) use access::Granted;
pub use error::StartError;
pub(crate) use reader::ObjectReader;

/// How many objects over 1 MiB a replica assembles at once. One keeps its
/// place while it is verified, committed and walked, about 150 MiB for the
/// widest, a tree of 16 MiB.
const ASSEMBLIES: usize = 2;
/// How many completeness walks a replica runs at once; the next one waits.
/// With [`ASSEMBLIES`] and fetches beside them, about 570 MiB were in use at
/// most. What the process keeps on top depends on the allocator, and is not
/// measured on Linux (ADR 0129's amendment of PR 3b).
const WALKS: usize = 2;

/// What a refused caller waits before it tries again.
pub(crate) const RETRY_AFTER_MS: u64 = 1000;

const GET_STORE_INFO: &str = "/reef.store.v1.RepositoryService/GetStoreInfo";
const CREATE_REPOSITORY: &str = "/reef.store.v1.RepositoryService/CreateRepository";
const GET_REPOSITORY: &str = "/reef.store.v1.RepositoryService/GetRepository";

/// The intervals of a replica's two loops. Production's are the defaults; a
/// test sets its own, or runs no loop and beats and polls by hand.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(feature = "testing"), allow(unreachable_pub))]
pub struct Knobs {
    /// Between two heartbeats that advance.
    pub beat: Duration,
    /// After a heartbeat that failed.
    pub retry: Duration,
    /// Between two renewals of the lease, and two tries for the lock.
    pub poll: Duration,
    /// Whether the replica runs the loops.
    pub background: bool,
    /// The longest one turn of the heartbeat may take.
    pub turn_limit: Duration,
    /// The longest a renewal's read of the row may take.
    pub poll_limit: Duration,
    /// The longest one step on the lock's session may take.
    pub statement_limit: Duration,
}

impl Default for Knobs {
    fn default() -> Self {
        Self {
            beat: BEAT,
            retry: RETRY,
            poll: POLL,
            background: true,
            turn_limit: TURN_LIMIT,
            poll_limit: POLL_LIMIT,
            statement_limit: STEP_LIMIT,
        }
    }
}

/// `ms` since the epoch, as Postgres takes it.
pub(crate) fn system_time(ms: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// The client every bucket request of a command or a replica goes through.
pub(crate) fn bucket_client(bucket: Arc<dyn Bucket>, registry: &mut Registry) -> Arc<Client> {
    Arc::new(Client::new(bucket, BucketMetrics::register(registry)))
}

pub(crate) fn record_key(prefix: &str) -> Result<Key, BucketError> {
    Key::new(format!("{prefix}meta/owner"))
        .ok_or_else(|| BucketError::Setup(format!("no key can start with {prefix:?}")))
}

/// The ownership record in the bucket, with its `ETag`.
pub(crate) async fn read_record(
    bucket: &Client,
    prefix: &str,
) -> Result<Option<OwnerRecord>, StartError> {
    let Some((body, _)) = bucket.get(&record_key(prefix)?, None).await? else {
        return Ok(None);
    };
    owner::parse_record(&body)
        .map(Some)
        .ok_or_else(|| StartError::Record("meta/owner is not an ownership record".to_owned()))
}

/// Refuses where `record` calls its bucket by another name than `home`: the
/// files are reached by another address, or are a copy.
pub(crate) fn check_home(record: &OwnerRecord, home: &str) -> Result<(), StartError> {
    match &record.home {
        Some(recorded) if !record.home_is(home) => Err(StartError::OtherHome {
            recorded: recorded.clone(),
            configured: home.to_owned(),
        }),
        _ => Ok(()),
    }
}

/// Refuses where `record` names this database but for `ownership.instance`.
pub(crate) fn check_instance(
    record: &OwnerRecord,
    row: Row,
    identity: &DbIdentity,
) -> Result<(), StartError> {
    if !owner::renamed(record, &row, identity) {
        return Ok(());
    }
    Err(StartError::OtherInstance {
        recorded: record.identity.instance.clone(),
        configured: identity.instance.clone(),
        system_identifier: identity.system_identifier,
        database_oid: identity.database_oid,
    })
}

/// The ownership record in the bucket, and what it has to name for this
/// replica to act under it. A record of another store is refused, and one
/// that calls the bucket by another name.
async fn whose_bucket(
    bucket: &Client,
    config: &Config,
    database: &Database,
    row: Row,
) -> Result<(Option<OwnerRecord>, Here), StartError> {
    let record = read_record(bucket, &config.bucket.prefix).await?;
    if let Some(record) = &record
        && record.store_id != row.store_id
    {
        return Err(StartError::OtherStore(format!("store {}", record.store_id)));
    }
    let here = Here {
        identity: owner::identity(row, database, &config.ownership),
        home: config.bucket.home(),
    };
    if let Some(record) = &record {
        check_home(record, &here.home)?;
    }
    Ok((record, here))
}

/// A replica's loop ended, which none does by itself.
#[derive(Debug, thiserror::Error)]
#[error(
    "a loop of this replica ended, so it cannot keep its ownership and has to be restarted: {0}"
)]
pub struct LoopEnded(pub(crate) String);

impl LoopEnded {
    /// The exit code of a server that stops for it, so that whatever runs the
    /// server starts another.
    pub fn exit_code(&self) -> u8 {
        1
    }
}

impl Classify for LoopEnded {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

/// What a replica's requests share.
pub(crate) struct Replica {
    pub(crate) pool: Pool,
    pub(crate) owner: Arc<Owner>,
    ledger: Ledger,
    pub(crate) writes: Arc<Writes>,
    pub(crate) clock: Arc<dyn Clock>,
    authorizer: Arc<dyn Authorizer>,
    pub(crate) bucket: Arc<Client>,
    /// Where the ownership record is in the bucket.
    pub(crate) record_key: Key,
    /// The keys that open what the database holds sealed.
    pub(crate) keks: Arc<Keks>,
    /// What a listener needs of the database outside the pool.
    pub(crate) database: Database,
    reader: ObjectReader,
    /// `bucket.prefix`.
    prefix: String,
    quota: QuotaConfig,
    assemblies: Arc<Semaphore>,
    walks: Arc<Semaphore>,
    /// A test's frame bound for fetch streams, 0 for none, and the frames
    /// after which it cuts them, `usize::MAX` for never.
    pub(crate) frame_bytes: AtomicUsize,
    pub(crate) cut_after: AtomicUsize,
    pub(crate) metrics: StoreMetrics,
    /// The bucket's notes, and the ids of the tokens it held them of at
    /// start.
    pub(crate) kept: Kept,
    pub(crate) noted: Arc<HashSet<String>>,
}

/// One replica of the store. Dropping it stops its loops.
pub struct Store {
    pub(crate) replica: Arc<Replica>,
    loops: Mutex<JoinSet<()>>,
}

impl Store {
    /// Opens a replica over an initialized store: migrates, checks the keys,
    /// the bucket and whose the bucket is, and starts the loops. `authorizer`
    /// is asked about every call.
    pub async fn open(
        config: &Config,
        bucket: Arc<dyn Bucket>,
        clock: Arc<dyn Clock>,
        authorizer: Arc<dyn Authorizer>,
    ) -> Result<Self, StartError> {
        let knobs = Knobs::default();
        Self::start(
            config,
            bucket,
            clock,
            authorizer,
            knobs,
            &mut Registry::default(),
        )
        .await
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one replica's checks and parts, in the order they have to pass and exist"
    )]
    pub(crate) async fn start(
        config: &Config,
        bucket: Arc<dyn Bucket>,
        clock: Arc<dyn Clock>,
        authorizer: Arc<dyn Authorizer>,
        knobs: Knobs,
        registry: &mut Registry,
    ) -> Result<Self, StartError> {
        config.validate()?;
        let keks = Keks::load(&config.signing.kek_files)?;
        let database = Database::new(&config.database)?;
        let pool = database.pool(config.database.max_connections)?;

        // A database with no store is left as it is, with no table made in it.
        if !pool
            .read(async |client| db::has_store(client).await)
            .await?
        {
            return Err(StartError::NoSigningKey);
        }
        if config.database.migrate_on_start {
            migrate::run(&database, system_time(clock.now_ms())).await?;
        } else {
            pool.read(async |client| Ok(migrate::require_all(client).await))
                .await??;
        }

        let (found, signing) = pool
            .read(async |client| {
                let found = meta::read(client, config.ownership.system_identifier).await;
                let signing = db::keys::current(client).await;
                Ok((found?, signing?))
            })
            .await?;
        let found = found.ok_or(StartError::NoSigningKey)?;
        if let Some(signing) = &signing {
            keks.open(&signing.key_id, &signing.sealed)
                .map_err(StartError::KekMissing)?;
        }

        let prefix = config.bucket.prefix.clone();
        let bucket = bucket_client(bucket, registry);
        let metrics = StoreMetrics::register(registry);
        bucket.probe_conditional_writes(&prefix).await?;
        let (record, here) = whose_bucket(&bucket, config, &database, found.row).await?;
        let renamed = record.as_ref().map_or(Ok(()), |record| {
            check_instance(record, found.row, &here.identity)
        });
        if signing.is_none() {
            // `init` did not finish. It refuses another instance, so sending
            // the operator to it would send them back here.
            renamed?;
            return Err(StartError::NoSigningKey);
        }
        // A replica over a finished store still serves what the ledger holds.
        if let Err(error) = renamed {
            tracing::warn!(error = %error, "this replica will not take ownership");
        }
        let owner = Arc::new(Owner::new(
            database.clone(),
            pool.clone(),
            bucket.clone(),
            record_key(&prefix)?,
            Home {
                here: here.clone(),
                system_identifier: config.ownership.system_identifier,
            },
            clock.clone(),
            Limits {
                turn: knobs.turn_limit,
                poll: knobs.poll_limit,
                statement: knobs.statement_limit,
            },
        ));
        let writes = Arc::new(Writes::new(
            pool.clone(),
            owner.clone(),
            config.database.max_connections,
        ));
        // Before anything is served: a list that cannot be read starts nothing.
        let kept = Kept::new(bucket.clone(), prefix.clone());
        let noted = Arc::new(kept.revoked_tokens().await?);
        let keks = Arc::new(keks);
        let record_key = record_key(&prefix)?;
        let reader = ObjectReader::new(
            pool.clone(),
            bucket.clone(),
            prefix.clone(),
            metrics.clone(),
        );
        let ledger = Ledger::new(
            pool.clone(),
            writes.clone(),
            bucket.clone(),
            prefix.clone(),
            owner.clone(),
        );
        let mut loops = JoinSet::new();
        if knobs.background {
            loops.spawn(heartbeat_loop(owner.clone(), knobs));
            loops.spawn(poll_loop(owner.clone(), knobs.poll));
            // Beside what is served: an older store has a note to write for
            // each token it ever revoked.
            let catch_up = CatchUp {
                kept: kept.clone(),
                pool: pool.clone(),
                record_key: record_key.clone(),
                here: here.clone(),
                keks: keks.clone(),
                clock: clock.clone(),
                system_identifier: config.ownership.system_identifier,
            };
            loops.spawn(catch_up.run());
        }
        Ok(Self {
            replica: Arc::new(Replica {
                pool,
                owner,
                ledger,
                writes,
                clock,
                authorizer,
                bucket,
                record_key,
                keks,
                database,
                reader,
                prefix,
                quota: config.quota,
                assemblies: Arc::new(Semaphore::new(ASSEMBLIES)),
                walks: Arc::new(Semaphore::new(WALKS)),
                frame_bytes: AtomicUsize::new(0),
                cut_after: AtomicUsize::new(usize::MAX),
                metrics,
                kept,
                noted,
            }),
            loops: Mutex::new(loops),
        })
    }

    /// Returns when one of this replica's loops has ended, as after a panic
    /// in it. The replica goes on answering reads and may never write again,
    /// so whatever serves it has to stop. It does not return while the loops
    /// run. For one caller.
    pub async fn stopped(&self) -> LoopEnded {
        match self.loops.lock().await.join_next().await {
            Some(Err(error)) => LoopEnded(error.to_string()),
            Some(Ok(())) => LoopEnded("it returned".to_owned()),
            None => std::future::pending().await,
        }
    }

    /// Runs `work` beside the replica's loops, so that [`Store::stopped`]
    /// returns when it ends.
    pub(crate) fn run_loop(&mut self, work: impl Future<Output = ()> + Send + 'static) {
        self.loops.get_mut().spawn(work);
    }

    /// Ends the loops and closes the pool.
    pub(crate) async fn close(&self) {
        self.loops.lock().await.abort_all();
        self.replica.pool.close();
    }

    /// `GetStoreInfo`.
    #[tracing::instrument(skip_all, fields(method = "GetStoreInfo", token_id = %caller.token_id))]
    pub async fn store_info(&self, caller: &Caller) -> Result<v1::GetStoreInfoResponse, Status> {
        let replica = &*self.replica;
        replica.on_store(caller, GET_STORE_INFO)?;
        let read = replica.pool.read(async |client| {
            let found = replica.owner.read_row(client).await;
            let signing = db::keys::current(client).await;
            Ok((found?, signing?))
        });
        let (found, signing) = read.await.map_err(|error| replica.failed(error))?;
        let found = found
            .ok_or_else(|| replica.failed(DbError::Corrupt("store_meta has no row".to_owned())))?;
        let signing = signing
            .ok_or_else(|| replica.failed(DbError::Corrupt("no current signing key".to_owned())))?;
        let limit = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        Ok(v1::GetStoreInfoResponse {
            store_revision: reef_api::STORE_REVISION,
            api_revision: reef_api::API_REVISION,
            object_formats: vec![1],
            max_object_bytes: limit(MAX_OBJECT),
            max_batch_bytes: limit(MAX_BATCH_BYTES),
            max_check_ids: limit(MAX_CHECK_IDS),
            version: format!("reef-store {}", env!("CARGO_PKG_VERSION")),
            max_part_bytes: limit(MAX_PART),
            max_batch_entries: limit(MAX_BATCH_ENTRIES),
            epoch: found.epoch,
            signing_public_key: signing.public_key,
            signing_key_id: signing.key_id,
        })
    }

    /// `GetRepository`. A replica that is not the owner answers it too, for
    /// positions the ledger already holds.
    #[tracing::instrument(skip_all, fields(method = "GetRepository", token_id = %caller.token_id))]
    pub async fn get_repository(
        &self,
        caller: &Caller,
        request: v1::GetRepositoryRequest,
    ) -> Result<v1::GetRepositoryResponse, Status> {
        let replica = &*self.replica;
        let granted = replica
            .repository(caller, &request.repository, GET_REPOSITORY)
            .await?;
        Ok(v1::GetRepositoryResponse {
            repository: Some(replica.show(&granted).await?),
        })
    }

    /// `CreateRepository`, which only the owner answers.
    #[tracing::instrument(
        skip_all,
        fields(method = "CreateRepository", token_id = %caller.token_id)
    )]
    pub async fn create_repository(
        &self,
        caller: &Caller,
        request: v1::CreateRepositoryRequest,
    ) -> Result<v1::CreateRepositoryResponse, Status> {
        let replica = &*self.replica;
        // Before the name is looked up, so that who may not create learns
        // nothing about it.
        replica.on_store(caller, CREATE_REPOSITORY)?;
        validate_create(&request)?;
        let mut retried = false;
        let (found, operation) = loop {
            match replica.try_create(caller, &request).await? {
                Attempt::Existing(found) => break (found, None),
                Attempt::Created(found, operation) => break (found, Some(*operation)),
                Attempt::Again => {}
                // Its connection and the idle ones are closed, so the next is
                // to the server the address names now.
                Attempt::OldServer if !retried => retried = true,
                Attempt::OldServer => return Err(not_owner()),
            }
        };
        let existed = operation.is_none();
        if !existed {
            tracing::info!(
                target: "reef_store::audit",
                method = CREATE_REPOSITORY,
                token_id = %caller.token_id,
                repository_id = %found.id,
                "created a repository"
            );
        }
        let format = found.object_format;
        let granted = replica
            .grant(found, caller, Access::Read, CREATE_REPOSITORY)
            .map_err(|error| match error {
                AuthError::Hidden => name_taken(&request.name),
                error => error.status(),
            })?;
        if existed {
            // Another format is refused, and only to who may see this one.
            decide_create(Some(format), &request)?;
        }
        // A retry after a failed ledger PUT finds the repository here, so it
        // keys it before it answers.
        Ok(v1::CreateRepositoryResponse {
            repository: Some(replica.show(&granted).await?),
            operation,
            already_existed: existed,
        })
    }
}

/// What one transaction of `CreateRepository` did.
enum Attempt {
    Existing(Repository),
    Created(Repository, Box<v1::StoreOperation>),
    /// The name or the id was taken meanwhile.
    Again,
    /// The connection's server lacks the record's commit.
    OldServer,
}

impl Replica {
    /// The status of a request the database failed, which is counted.
    pub(super) fn failed(&self, error: DbError) -> Status {
        database(&self.metrics, error)
    }

    /// The repository as a response shows it, once the ledger holds its heads.
    async fn show(&self, granted: &Granted) -> Result<v1::Repository, Status> {
        let found = granted.repository();
        if found.blocked {
            return Err(ledger(&self.metrics, LedgerError::Blocked));
        }
        let now = system_time(self.clock.now_ms());
        for (kind, position) in [
            (Kind::Log, found.head_sequence),
            (Kind::Attestations, found.attestation_sequence),
        ] {
            self.ledger
                .ensure(found.id, kind, found.epoch, position, now)
                .await
                .map_err(|error| ledger(&self.metrics, error))?;
        }
        Ok(v1::Repository {
            id: found.id.to_string(),
            name: found.name.clone(),
            object_format: found.object_format,
            created_at: Some(found.created_at.into()),
            head_sequence: found.head_sequence,
            attestation_sequence: found.attestation_sequence,
            epoch: found.epoch,
            default_bookmark: found.default_bookmark.clone(),
        })
    }

    async fn try_create(
        &self,
        caller: &Caller,
        request: &v1::CreateRepositoryRequest,
    ) -> Result<Attempt, Status> {
        let (owner, clock) = (self.owner.clone(), self.clock.clone());
        let (caller, request) = (caller.clone(), request.clone());
        let metrics = self.metrics.clone();
        self.writes
            .run(|mut client| async move {
                let started = Instant::now();
                let attempt =
                    create_on(&mut client, &owner, &*clock, &metrics, &caller, &request).await;
                metrics
                    .transaction_seconds
                    .observe(started.elapsed().as_secs_f64());
                if !matches!(attempt, Ok(Attempt::OldServer)) {
                    client.answered();
                }
                attempt
            })
            .await
            .map_err(|error| self.failed(error))?
    }
}

/// One transaction of `CreateRepository`, on `client`.
async fn create_on(
    client: &mut tokio_postgres::Client,
    owner: &Owner,
    clock: &dyn Clock,
    metrics: &StoreMetrics,
    caller: &Caller,
    request: &v1::CreateRepositoryRequest,
) -> Result<Attempt, Status> {
    let database = |error| database(metrics, error);
    let held = owner.held().ok_or_else(not_owner)?;
    let tx = client
        .transaction()
        .await
        .map_err(|error| database(error.into()))?;
    let meta = owner
        .read_row(&tx)
        .await
        .map_err(database)?
        .ok_or_else(|| database(DbError::Corrupt("store_meta has no row".to_owned())))?;
    if !owner.covers(&held, &meta.row) {
        return Ok(Attempt::OldServer);
    }
    let existing = repos::find(&tx, RepositoryRef::Name(&request.name))
        .await
        .map_err(database)?;
    if let Some(existing) = existing {
        return Ok(Attempt::Existing(existing));
    }
    // A name that is free may still be asked for in a format nobody serves.
    decide_create(None, request)?;
    let mut random = [0_u8; 8];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| unavailable(RETRY_AFTER_MS))?;
    let id = RepoId(u64::from_be_bytes(random));
    let now_ms = clock.now_ms();
    let now = system_time(now_ms);
    let recorded_at = prost_types::Timestamp::from(now);
    let (operation, chain) = create_operation(&id.to_string(), recorded_at, caller);
    let new = repos::New {
        id,
        name: &request.name,
        default_bookmark: &request.default_bookmark,
        epoch: meta.epoch,
        operation: &operation,
        chain,
        now,
    };
    match repos::insert(&tx, &new).await {
        Ok(true) => {}
        Ok(false) => return Ok(Attempt::Again),
        // 64 random bits met an id in use.
        Err(error) if error.has_code(&SqlState::UNIQUE_VIOLATION) => {
            return Ok(Attempt::Again);
        }
        Err(error) => return Err(database(error)),
    }
    commit(tx).await.map_err(database)?;
    Ok(Attempt::Created(
        Repository {
            id,
            name: request.name.clone(),
            object_format: request.object_format,
            default_bookmark: request.default_bookmark.clone(),
            created_at: now,
            epoch: meta.epoch,
            head_sequence: 1,
            attestation_sequence: 0,
            blocked: false,
        },
        Box::new(operation),
    ))
}

fn not_owner() -> Status {
    unavailable_cause("not_owner", RETRY_AFTER_MS)
}

#[allow(clippy::needless_pass_by_value, reason = "it is `map_err`'s function")]
fn database(metrics: &StoreMetrics, error: DbError) -> Status {
    metrics.db_errors.inc();
    tracing::warn!(error = %error, "a request failed on the database");
    if matches!(error, DbError::Busy) {
        return unavailable_cause("writes_waiting", RETRY_AFTER_MS);
    }
    unavailable(if error.is_contention() {
        100
    } else {
        RETRY_AFTER_MS
    })
}

fn ledger(metrics: &StoreMetrics, error: LedgerError) -> Status {
    match error {
        LedgerError::Blocked => unavailable_cause("repository_blocked", RETRY_AFTER_MS),
        LedgerError::NotOwner => not_owner(),
        LedgerError::Moved => unavailable(RETRY_AFTER_MS),
        LedgerError::Db(error) => database(metrics, error),
        LedgerError::Bucket(error) => {
            tracing::warn!(error = %error, "a request failed on the bucket");
            unavailable(RETRY_AFTER_MS)
        }
    }
}

async fn heartbeat_loop(owner: Arc<Owner>, knobs: Knobs) {
    loop {
        let started = Instant::now();
        let tick = owner.beat().await;
        let wait = tick.wait(knobs.beat, knobs.retry, knobs.poll);
        if tick == Tick::Advanced {
            // Counted from when this beat started, so that a slow PUT does not
            // also push the next one back.
            sleep_until(started + wait).await;
        } else {
            sleep(wait).await;
        }
    }
}

async fn poll_loop(owner: Arc<Owner>, every: Duration) {
    loop {
        let started = Instant::now();
        owner.renew_and_log().await;
        sleep_until(started + every).await;
    }
}
