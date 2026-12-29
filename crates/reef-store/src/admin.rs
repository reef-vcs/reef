//! The operator's commands: `migrate`, `init` and `key`.

use std::sync::Arc;

use hyper::body::Bytes;
use prometheus_client::registry::Registry;
use reef_evidence::{KeyId, SigningKey};
use serde::{Deserialize, Serialize};
use tokio_postgres::{GenericClient, Transaction};
use zeroize::Zeroizing;

use crate::bucket::{Bucket, Client, Condition, Key, Owned};
use crate::clock::Clock;
use crate::config::Config;
use crate::db::keys::SigningKeyRow;
use crate::db::{self, Database, DbError, commit, meta, migrate as migrations};
use crate::keys::{self, Keks, KeyError};
use crate::locks::{FIRST_START_LOCK, LOCK_SPACE, OWNERSHIP_LOCK};
use crate::owner::record::{DbIdentity, Id, OwnerRecord, Pending, Row};
use crate::owner::{self, record_body};
use crate::store::{
    StartError, bucket_client, check_instance, read_record, record_key, system_time,
};

/// The retention window a new store starts with: 14 days.
const RETENTION_SECS: i64 = 14 * 24 * 60 * 60;
/// The session `init` holds its locks on: it waits as long as it must.
const SESSION: &str = "-c statement_timeout=0 -c lock_timeout=0 \
     -c idle_in_transaction_session_timeout=0";

/// The body of `meta/epoch`: the store's floor, outside the database, so that
/// a restore cannot lower it.
#[derive(Debug, Serialize, Deserialize)]
struct EpochMarker {
    epoch: u64,
    write_id: Id,
}

/// What `init` leaves behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Initialized {
    /// The store's id, 32 hex digits.
    pub store_id: String,
    /// The current signing key's id.
    pub signing_key_id: String,
}

fn random_id() -> Result<Id, StartError> {
    Id::random().map_err(|_| KeyError::Random.into())
}

/// `reef-store migrate`: applies the migrations the database lacks, and
/// returns how many.
pub async fn migrate(config: &Config, clock: &dyn Clock) -> Result<usize, StartError> {
    config.validate()?;
    let database = Database::new(&config.database)?;
    Ok(migrations::run(&database, system_time(clock.now_ms())).await?)
}

/// A new signing key, sealed under KEK `under`.
fn new_signing_key(keks: &Keks, under: &str) -> Result<SigningKeyRow, KeyError> {
    let (pem, _) = SigningKey::generate().map_err(|_| KeyError::Random)?;
    let pem = Zeroizing::new(pem);
    let key = SigningKey::from_pkcs8_pem(&pem).map_err(|_| KeyError::Random)?;
    let public_key = key.public_key().spki().to_vec();
    let key_id = KeyId::of(&public_key).to_string();
    let sealed = keks.seal(under, &key_id, pem.as_bytes())?;
    Ok(SigningKeyRow {
        key_id,
        public_key,
        sealed,
    })
}

/// The current signing key's id, writing the first key if there is none.
async fn first_signing_key(
    session: &mut tokio_postgres::Client,
    keks: &Keks,
    clock: &dyn Clock,
) -> Result<String, StartError> {
    let tx = session.transaction().await.map_err(DbError::from)?;
    lock_keys(&tx).await?;
    if let Some(current) = db::keys::current(&tx).await? {
        keks.open(&current.key_id, &current.sealed)?;
        return Ok(current.key_id);
    }
    let key = new_signing_key(keks, keks.first_id())?;
    db::keys::insert(&tx, &key, system_time(clock.now_ms())).await?;
    commit(tx).await?;
    Ok(key.key_id)
}

/// Waits for any other transaction that writes `signing_keys`, until `tx`
/// ends.
async fn lock_keys(tx: &Transaction<'_>) -> Result<(), DbError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, $2)",
        &[&LOCK_SPACE, &FIRST_START_LOCK],
    )
    .await?;
    Ok(())
}

/// PUTs `body` at a key that holds nothing; whether the key holds it.
async fn create(bucket: &Client, key: &Key, body: Bytes) -> Result<bool, StartError> {
    let written = body.clone();
    let put = bucket
        .put_own(key, body, Condition::IfNoneMatch, move |found| {
            found == written
        })
        .await?;
    Ok(matches!(put, Owned::Landed { .. }))
}

/// `reef-store init`: writes `store_meta`, then the ownership record, then
/// the epoch marker, then the first signing key. Run again after a failure,
/// it finishes what is missing, for the database the record names.
pub async fn init(
    config: &Config,
    bucket: Arc<dyn Bucket>,
    clock: &dyn Clock,
    create_kek: bool,
) -> Result<Initialized, StartError> {
    config.validate()?;
    let prefix = &config.bucket.prefix;
    let bucket = bucket_client(bucket, &mut Registry::default());
    bucket.probe_conditional_writes(prefix).await?;
    bucket.probe_listing(prefix).await?;

    let database = Database::new(&config.database)?;
    migrations::run(&database, system_time(clock.now_ms())).await?;
    let pool = database.pool(1)?;
    let identity = owner::identity(&database, &pool, &config.ownership).await?;

    let mut session = database.session(SESSION).await?;
    let locked = session
        .query_one(
            "SELECT pg_try_advisory_lock($1, $2)",
            &[&LOCK_SPACE, &OWNERSHIP_LOCK],
        )
        .await
        .map_err(DbError::from)?;
    if !locked.get::<_, bool>(0) {
        return Err(StartError::Locked);
    }

    let record = read_record(&bucket, prefix).await?;
    let existing = meta::read(&*session).await?;
    if let Some(record) = &record
        && existing
            .as_ref()
            .is_none_or(|found| found.row.store_id != record.store_id)
    {
        return Err(StartError::OtherStore(format!("store {}", record.store_id)));
    }

    let marker = Key::new(format!("{prefix}meta/epoch"))
        .ok_or_else(|| StartError::Record(format!("no key can start with {prefix:?}")))?;
    let has_marker = bucket.get(&marker, None).await?.is_some();
    let has_key = db::keys::current(&*session).await?.is_some();
    if let (Some(record), Some(found)) = (&record, &existing) {
        check_instance(record, found.row, &identity)?;
        let complete = found.row.generation > 0 && has_marker && has_key;
        // Only the database the record names may finish what is missing.
        let names_this = record.owner_id == found.row.owner_id && record.identity == identity;
        if complete || !names_this {
            return Err(StartError::AlreadyInitialized);
        }
    }

    // Only now is it known that nothing here is sealed yet.
    if create_kek && !has_key {
        keys::create(config.signing.kek_files.first().ok_or(KeyError::NoKek)?)?;
    }
    let keks = Keks::load(&config.signing.kek_files)?;
    let found = match existing {
        Some(found) => found,
        None => write_meta(&*session, clock).await?,
    };
    let row = found.row;
    let unfinished = row.generation == 0;

    if let Some(first) = unwritten_record(record.as_ref(), row, identity, clock.now_ms())?
        && !create(&bucket, &record_key(prefix)?, record_body(&first)).await?
    {
        return Err(StartError::OtherStore("written meanwhile".to_owned()));
    }
    if unfinished && let Some(pending) = row.pending {
        meta::finish(&*session, row.owner_id, pending).await?;
    }
    if !has_marker {
        let body = EpochMarker {
            epoch: found.epoch,
            write_id: random_id()?,
        };
        let body = Bytes::from(serde_json::to_vec(&body).unwrap_or_default());
        if !create(&bucket, &marker, body).await? {
            return Err(StartError::Record(
                "meta/epoch was written meanwhile".to_owned(),
            ));
        }
    }
    let signing_key_id = first_signing_key(&mut session, &keks, clock).await?;
    Ok(Initialized {
        store_id: row.store_id.to_string(),
        signing_key_id,
    })
}

/// The record a stopped `init` has still to create, if the database's row and
/// the record the bucket holds allow finishing it.
fn unwritten_record(
    record: Option<&OwnerRecord>,
    row: Row,
    identity: DbIdentity,
    now_ms: i64,
) -> Result<Option<OwnerRecord>, StartError> {
    let unfinished = row.generation == 0;
    match (record, row.pending) {
        (Some(record), Some(pending))
            if unfinished
                && (record.generation != pending.generation
                    || record.write_id != pending.write_id) =>
        {
            Err(StartError::Record(
                "meta/owner is not the record this database's init wrote".to_owned(),
            ))
        }
        (Some(_), _) => Ok(None),
        (None, Some(pending)) if unfinished => Ok(Some(OwnerRecord {
            store_id: row.store_id,
            owner_id: row.owner_id,
            generation: pending.generation,
            write_id: pending.write_id,
            identity,
            heartbeat_ms: now_ms,
        })),
        (None, _) => Err(StartError::Record(
            "meta/owner is missing: restore the bucket's meta/".to_owned(),
        )),
    }
}

/// The row of a new store, the first record's pair pending.
async fn write_meta(
    client: &impl GenericClient,
    clock: &dyn Clock,
) -> Result<meta::Meta, StartError> {
    let pending = Pending {
        generation: 1,
        write_id: random_id()?,
    };
    meta::insert(
        client,
        random_id()?,
        random_id()?,
        pending,
        RETENTION_SECS,
        system_time(clock.now_ms()),
    )
    .await?;
    meta::read(client)
        .await?
        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()).into())
}

/// The database of an initialized store, for a command that changes its keys.
async fn initialized(config: &Config) -> Result<(Keks, db::Session), StartError> {
    config.validate()?;
    let keks = Keks::load(&config.signing.kek_files)?;
    let session = Database::new(&config.database)?.session(SESSION).await?;
    let written = session
        .query_one("SELECT to_regclass('store_meta') IS NOT NULL", &[])
        .await
        .map_err(DbError::from)?;
    if !written.get::<_, bool>(0) {
        return Err(StartError::NotInitialized);
    }
    migrations::check(&*session).await?;
    if meta::read(&*session).await?.is_none() {
        return Err(StartError::NotInitialized);
    }
    Ok((keks, session))
}

/// `reef-store key rotate`: retires the current signing key and writes a new
/// one, whose id it returns.
///
/// Every replica opens the current key as it starts, so a key sealed under a
/// KEK they lack stops them all. It therefore refuses unless the KEKs here
/// open the key it retires, and seals the new one under the KEK that did.
/// Only `key rewrap` moves keys to another. `lost_kek` is for a KEK that is
/// gone: it retires that key unopened, and seals under the first.
pub async fn rotate_key(
    config: &Config,
    clock: &dyn Clock,
    lost_kek: bool,
) -> Result<String, StartError> {
    let (keks, mut session) = initialized(config).await?;
    let now = system_time(clock.now_ms());
    let tx = session.transaction().await.map_err(DbError::from)?;
    lock_keys(&tx).await?;
    let mut kek_id = keks.first_id().to_owned();
    if let Some(current) = db::keys::current(&tx).await? {
        match keks.open(&current.key_id, &current.sealed) {
            Ok(_) => kek_id = current.sealed.kek_id,
            Err(error) if !lost_kek => return Err(StartError::CurrentKeyUnopened(error)),
            Err(error) => tracing::warn!(
                key_id = %current.key_id,
                error = %error,
                "retiring a signing key that no KEK here opens"
            ),
        }
    }
    let key = new_signing_key(&keks, &kek_id)?;
    db::keys::retire_current(&tx, now).await?;
    db::keys::insert(&tx, &key, now).await?;
    db::keys::notify(&tx).await?;
    commit(tx).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "key rotate",
        key_id = %key.key_id,
        "rotated the signing key"
    );
    Ok(key.key_id)
}

/// `reef-store key rewrap`: reseals every signing key under the first KEK,
/// and returns how many it moved there. A retired key that no KEK here opens
/// stays as it is and the rest still move; the error then names each.
pub async fn rewrap_keys(config: &Config) -> Result<usize, StartError> {
    let (keks, mut session) = initialized(config).await?;
    let tx = session.transaction().await.map_err(DbError::from)?;
    lock_keys(&tx).await?;
    let mut moved = 0;
    let mut left = Vec::new();
    let every = db::keys::all_for_update(&tx).await?;
    // Under the lock, so no rotation changes which it is.
    let current = db::keys::current(&tx).await?.map(|key| key.key_id);
    for key in every {
        if key.sealed.kek_id == keks.first_id() {
            continue;
        }
        let secret = match keks.open(&key.key_id, &key.sealed) {
            Ok(secret) => secret,
            Err(error) if current.as_ref() != Some(&key.key_id) => {
                left.push(format!("{} ({error})", key.key_id));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let sealed = keks.seal(keks.first_id(), &key.key_id, &secret)?;
        db::keys::reseal(&tx, &key.key_id, &sealed).await?;
        moved += 1;
    }
    commit(tx).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "key rewrap",
        resealed_count = moved,
        unopened_count = left.len(),
        "resealed the signing keys"
    );
    if left.is_empty() {
        Ok(moved)
    } else {
        Err(StartError::RetiredKeysLeft {
            moved,
            keys: left.join(", "),
        })
    }
}
