//! The operator's commands: `migrate`, `init`, `key`, `token` and `pin`.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hyper::body::Bytes;
use prometheus_client::registry::Registry;
use reef_api::store::auth::{Scope, TokenState};
use reef_evidence::{KeyId, SigningKey};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use tokio_postgres::{GenericClient, Transaction};
use zeroize::Zeroizing;

use crate::auth::{self, is_token_id};
use crate::bucket::{Bucket, Client, Condition, Key, Owned, S3Bucket};
use crate::clock::Clock;
use crate::config::Config;
use crate::db::keys::SigningKeyRow;
use crate::db::tokens::TokenRow;
use crate::db::{self, Database, DbError, POOL_SETTINGS, commit, meta, migrate as migrations};
use crate::kept::{self, Kept, Unnoted};
use crate::keys::{self, Keks, KeyError};
use crate::locks::{FIRST_START_LOCK, LOCK_SPACE, OWNERSHIP_LOCK};
use crate::owner::record::{Here, Id, OwnerRecord, Row};
use crate::owner::{self, record_body};
use crate::store::{
    StartError, bucket_client, check_home, check_instance, read_record, record_key, system_time,
};
use crate::tls::{TlsError, pin_of, pin_of_file};

/// The retention window a new store starts with: 14 days.
const RETENTION_SECS: i64 = 14 * 24 * 60 * 60;
/// The session `init` holds its locks on: it waits as long as it must, and for
/// the standby whatever the role's `synchronous_commit` says.
const SESSION: &str = "-c statement_timeout=0 -c lock_timeout=0 \
     -c idle_in_transaction_session_timeout=0 -c synchronous_commit=on";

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

    let mut session = database.session(SESSION).await?;
    let locked = session
        .query_one(
            "SELECT pg_try_advisory_lock($1, $2)",
            &[&LOCK_SPACE, &OWNERSHIP_LOCK],
        )
        .await
        .map_err(DbError::from)?;
    let locked = locked.get::<_, bool>(0);

    let record = read_record(&bucket, prefix).await?;
    let configured = config.ownership.system_identifier;
    let existing = meta::read(&*session, configured).await?;
    if let Some(record) = &record
        && existing
            .as_ref()
            .is_none_or(|found| found.row.store_id != record.store_id)
    {
        return Err(StartError::OtherStore(format!("store {}", record.store_id)));
    }
    let home = config.bucket.home();
    if let Some(record) = &record {
        check_home(record, &home)?;
    }

    let marker = Key::new(format!("{prefix}meta/epoch"))
        .ok_or_else(|| StartError::Record(format!("no key can start with {prefix:?}")))?;
    let has_marker = bucket.get(&marker, None).await?.is_some();
    let has_key = db::keys::current(&*session).await?.is_some();
    if let (Some(record), Some(found)) = (&record, &existing) {
        let identity = owner::identity(found.row, &database, &config.ownership);
        check_instance(record, found.row, &identity)?;
        let complete = has_marker && has_key;
        // Only the database the record names may finish what is missing.
        let names_this = record.owner_id == found.row.owner_id && record.identity == identity;
        if complete || !names_this {
            return Err(StartError::AlreadyInitialized);
        }
    }
    // What is left writes, which only the lock's holder may. A store with
    // nothing left to do has been answered, whoever holds it.
    if !locked {
        return Err(StartError::Locked);
    }

    // Only now is it known that nothing here is sealed yet.
    if create_kek && !has_key {
        keys::create(config.signing.kek_files.first().ok_or(KeyError::NoKek)?)?;
    }
    let keks = Keks::load(&config.signing.kek_files)?;
    let found = match existing {
        Some(found) => found,
        None => write_meta(&*session, configured, clock).await?,
    };
    let row = found.row;
    let identity = owner::identity(row, &database, &config.ownership);

    // The row may be a stopped `init`'s that no standby acknowledged, and a
    // record made from it would be refused by the standby once promoted.
    let tx = session.transaction().await.map_err(DbError::from)?;
    meta::write_again(&tx).await?;
    commit(tx).await?;

    // The signing key is `init`'s last step.
    let here = Here { identity, home };
    if let Some(first) = unwritten_record(record.as_ref(), row, here, clock.now_ms(), !has_key)?
        && !create(&bucket, &record_key(prefix)?, record_body(&first)).await?
    {
        return Err(StartError::OtherStore("written meanwhile".to_owned()));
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
    here: Here,
    now_ms: i64,
    unfinished: bool,
) -> Result<Option<OwnerRecord>, StartError> {
    match record {
        Some(record)
            if unfinished
                && (record.generation != row.generation || record.write_id != row.write_id) =>
        {
            Err(StartError::Record(
                "meta/owner is not the record this database's init wrote".to_owned(),
            ))
        }
        Some(_) => Ok(None),
        None if unfinished => Ok(Some(OwnerRecord {
            store_id: row.store_id,
            owner_id: row.owner_id,
            generation: row.generation,
            write_id: row.write_id,
            identity: here.identity,
            home: Some(here.home),
            heartbeat_ms: now_ms,
        })),
        None => Err(StartError::Record(
            "meta/owner is missing: restore the bucket's meta/".to_owned(),
        )),
    }
}

/// The row of a new store, whose record `init` creates next.
async fn write_meta(
    client: &impl GenericClient,
    system_identifier: Option<u64>,
    clock: &dyn Clock,
) -> Result<meta::Meta, StartError> {
    let ids = [random_id()?, random_id()?, random_id()?];
    meta::insert(client, ids, RETENTION_SECS, system_time(clock.now_ms())).await?;
    meta::read(client, system_identifier)
        .await?
        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()).into())
}

/// A session on the database of an initialized store, at a schema this build
/// knows.
async fn existing_store(config: &Config, options: &str) -> Result<db::Session, StartError> {
    config.validate()?;
    let session = Database::new(&config.database)?.session(options).await?;
    if !db::has_store(&*session).await? {
        return Err(StartError::NotInitialized);
    }
    migrations::check(&*session).await?;
    let configured = config.ownership.system_identifier;
    if meta::read(&*session, configured).await?.is_none() {
        return Err(StartError::NotInitialized);
    }
    Ok(session)
}

/// The database of an initialized store, for a command that changes its keys.
async fn initialized(config: &Config) -> Result<(Keks, db::Session), StartError> {
    config.validate()?;
    let keks = Keks::load(&config.signing.kek_files)?;
    Ok((keks, existing_store(config, SESSION).await?))
}

/// The notes of the bucket a command's configuration names, where the database
/// of `session` owns that bucket: a command run on a copy of the database
/// writes none. `bucket` is `None` for the S3 bucket the configuration names,
/// which is opened only here, after the command's work in the database.
async fn owned_notes(
    config: &Config,
    bucket: Option<Arc<dyn Bucket>>,
    session: &tokio_postgres::Client,
) -> Result<Kept, Unnoted> {
    let bucket: Arc<dyn Bucket> = match bucket {
        Some(bucket) => bucket,
        None => Arc::new(S3Bucket::new(&config.bucket)?),
    };
    let bucket = bucket_client(bucket, &mut Registry::default());
    let prefix = &config.bucket.prefix;
    let record = bucket
        .get(&record_key(prefix)?, None)
        .await?
        .and_then(|(body, _)| owner::parse_record(&body));
    // After the record, so that a beat between the two is no lag.
    let found = meta::read(session, config.ownership.system_identifier)
        .await?
        .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?;
    let database = Database::new(&config.database)?;
    let here = Here {
        identity: owner::identity(found.row, &database, &config.ownership),
        home: config.bucket.home(),
    };
    kept::owns(record.as_ref(), &found.row, &here)?;
    Ok(Kept::new(bucket, prefix.clone()))
}

/// Writes the notes of every signing key, as `session`'s database has them.
async fn note_keys(
    config: &Config,
    bucket: Option<Arc<dyn Bucket>>,
    session: &tokio_postgres::Client,
    keks: &Keks,
    reseal: bool,
) -> Result<(), Unnoted> {
    let notes = owned_notes(config, bucket, session).await?;
    for key in db::keys::history(session).await? {
        notes
            .note_key(&key.row.key_id, session, keks, reseal)
            .await?;
    }
    Ok(())
}

/// `reef-store key rotate`: retires the current signing key and writes a new
/// one, whose id it returns.
///
/// Every replica opens the current key as it starts, so a key sealed under a
/// KEK they lack stops them all. It therefore refuses unless the KEKs here
/// open the key it retires, and seals the new one under the KEK that did.
/// Only `key rewrap` moves keys to another. `lost_kek` is for a KEK that is
/// gone: it retires that key unopened, and seals under the first. It also
/// deletes a generated TLS identity whose KEK is not listed, without which no
/// replica would start.
///
/// It succeeds only once the bucket holds a note of the retirement and of the
/// new key, so that a restore cannot bring the old one back. Otherwise it
/// answers [`StartError::Unnoted`], with the key rotated in the database.
/// `bucket` is `None` for the S3 bucket the configuration names.
pub async fn rotate_key(
    config: &Config,
    bucket: Option<Arc<dyn Bucket>>,
    clock: &dyn Clock,
    lost_kek: bool,
) -> Result<Rotated, StartError> {
    let (keks, mut session) = initialized(config).await?;
    let now = system_time(clock.now_ms());
    let tx = session.transaction().await.map_err(DbError::from)?;
    lock_keys(&tx).await?;
    // The first key is `init`'s last step: without one it has not finished.
    let current = db::keys::current(&tx)
        .await?
        .ok_or(StartError::NotInitialized)?;
    let kek_id = match keks.open(&current.key_id, &current.sealed) {
        Ok(_) => current.sealed.kek_id,
        Err(error) if !lost_kek => return Err(StartError::CurrentKeyUnopened(error)),
        Err(error) => {
            tracing::warn!(
                key_id = %current.key_id,
                error = %error,
                "retiring a signing key that no KEK here opens"
            );
            keks.first_id().to_owned()
        }
    };
    let key = new_signing_key(&keks, &kek_id)?;
    db::keys::retire_current(&tx, now).await?;
    db::keys::insert(&tx, &key, now).await?;
    db::keys::notify(&tx).await?;
    let dropped_pin = match db::tls::current(&tx).await? {
        Some(identity) if lost_kek && !keks.lists(&identity.sealed.kek_id) => {
            let pin = pin_of(&identity.certificate).unwrap_or_else(|| "unreadable".to_owned());
            tracing::warn!(
                target: "reef_store::audit",
                method = "key rotate",
                pin = %pin,
                "deleting the TLS identity, whose KEK is not listed here: clients have to pin \
                 the one the next `serve` makes"
            );
            db::tls::delete(&tx).await?;
            Some(pin)
        }
        _ => None,
    };
    commit(tx).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "key rotate",
        key_id = %key.key_id,
        "rotated the signing key"
    );
    if let Err(why) = note_keys(config, bucket, &session, &keks, false).await {
        let mut done = format!("the signing key is now {}", key.key_id);
        if let Some(pin) = dropped_pin {
            let _ = write!(
                done,
                " and the TLS identity pinned as {pin} is deleted (restart every replica, and \
                 have clients pin the key `reef-store pin` then prints)"
            );
        }
        return Err(StartError::Unnoted {
            done,
            why,
            then: "Do not run `key rotate` again, which would rotate once more: a replica of the \
                   store's database writes the notes when it next starts"
                .to_owned(),
        });
    }
    Ok(Rotated {
        key_id: key.key_id,
        dropped_pin,
    })
}

/// `reef-store key rewrap`: reseals every signing key and the TLS identity
/// under the first KEK, and returns how many signing keys it moved there. A
/// retired key that no KEK here opens stays as it is and the rest still move;
/// the error then names each.
///
/// It rewrites the keys' notes in the bucket too, and succeeds only once they
/// are written, so the old KEK stays listed until it does. `bucket` is `None`
/// for the S3 bucket the configuration names.
pub async fn rewrap_keys(
    config: &Config,
    bucket: Option<Arc<dyn Bucket>>,
) -> Result<usize, StartError> {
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
    // Every replica needs the TLS identity to start, as it does the current
    // signing key, so one that cannot be opened stops the whole run.
    if let Some(mut identity) = db::tls::current(&tx).await?
        && identity.sealed.kek_id != keks.first_id()
    {
        let secret = keks.open(db::tls::SEALED_AS, &identity.sealed)?;
        identity.sealed = keks.seal(keks.first_id(), db::tls::SEALED_AS, &secret)?;
        db::tls::put(&tx, &identity).await?;
    }
    commit(tx).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "key rewrap",
        resealed_count = moved,
        unopened_count = left.len(),
        "resealed the signing keys"
    );
    if let Err(why) = note_keys(config, bucket, &session, &keks, true).await {
        return Err(StartError::Unnoted {
            done: format!("resealed {moved} signing keys under the first KEK"),
            why,
            then: "Run `key rewrap` again once that is put right, and keep the old KEK listed \
                   until it succeeds"
                .to_owned(),
        });
    }
    if left.is_empty() {
        Ok(moved)
    } else {
        Err(StartError::RetiredKeysLeft {
            moved,
            keys: left.join(", "),
        })
    }
}

/// What `key rotate` did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Rotated {
    /// The new signing key's id.
    pub key_id: String,
    /// The SPKI pin of the TLS identity it deleted, if it deleted one.
    pub dropped_pin: Option<String>,
}

/// A token as `token create` leaves it. It has no `Debug`, so it is in no log.
#[non_exhaustive]
pub struct NewToken {
    /// The id that `token revoke` takes.
    pub token_id: String,
    /// The whole token. The store keeps only a digest of its secret.
    pub token: Zeroizing<String>,
}

/// A token as `token list` shows it, without anything of its secret.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TokenInfo {
    /// The token's id.
    pub token_id: String,
    /// What it grants.
    pub scope: Scope,
    /// What the operator called it.
    pub label: String,
    /// When it was made.
    pub created_at: SystemTime,
    /// When it expires, if it does.
    pub expires_at: Option<SystemTime>,
    /// `None` while it is live.
    pub ended: Option<TokenState>,
}

/// How long `token revoke` waits for its commit before it says so.
const SAY_WAITING_AFTER: Duration = Duration::from_secs(3);

/// The longest label a token takes.
const MAX_LABEL: usize = 200;

/// `reef-store token create`: a new token of `scope`, good until revoked or
/// for `expires`.
pub async fn create_token(
    config: &Config,
    clock: &dyn Clock,
    scope: Scope,
    label: &str,
    expires: Option<Duration>,
) -> Result<NewToken, StartError> {
    if label.trim().is_empty() || label.len() > MAX_LABEL || label.chars().any(char::is_control) {
        return Err(StartError::Token(format!(
            "a label is 1 to {MAX_LABEL} bytes with no control character"
        )));
    }
    let now = system_time(clock.now_ms());
    let expires_at = expires
        .map(|life| {
            now.checked_add(life)
                .filter(|_| !life.is_zero() && life <= MAX_LIFE)
                .ok_or_else(|| {
                    StartError::Token("a token lives between 1 s and 100 years".to_owned())
                })
        })
        .transpose()?;
    let mut session = existing_store(config, POOL_SETTINGS).await?;
    let minted = auth::mint().map_err(|_| KeyError::Random)?;
    let row = TokenRow {
        token_id: minted.token_id.clone(),
        digest: minted.digest,
        scope,
        label: label.to_owned(),
        created_at: now,
        expires_at,
        revoked_at: None,
    };
    let tx = session.transaction().await.map_err(DbError::from)?;
    db::tokens::insert(&tx, &row).await?;
    db::tokens::notify(&tx).await?;
    commit(tx).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "token create",
        token_id = %minted.token_id,
        "created a token"
    );
    Ok(NewToken {
        token_id: minted.token_id,
        token: minted.token,
    })
}

/// The longest life `token create --expires` takes.
const MAX_LIFE: Duration = Duration::from_hours(100 * 365 * 24);

/// `reef-store token revoke`: ends a token; `false` when it was already
/// revoked.
///
/// The database is written first, so that the token stops working whatever
/// the bucket does. It succeeds only once the bucket also holds a note of the
/// revocation, which keeps a restored database from bringing the token back.
/// Otherwise it answers [`StartError::Unnoted`], and running it again writes
/// the note. `bucket` is `None` for the S3 bucket the configuration names.
pub async fn revoke_token(
    config: &Config,
    bucket: Option<Arc<dyn Bucket>>,
    clock: &dyn Clock,
    token_id: &str,
) -> Result<bool, StartError> {
    // The error repeats nothing: what was passed may be a whole token.
    if !is_token_id(token_id) {
        return Err(StartError::Token(
            "`token revoke` takes a token's id, the 16 hex digits after `reef_`, as `token list` \
             shows it"
                .to_owned(),
        ));
    }
    let mut session = existing_store(config, POOL_SETTINGS).await?;
    let (revoked, revoked_at) = revoke_in(&mut session, clock, token_id).await?;
    tracing::info!(
        target: "reef_store::audit",
        method = "token revoke",
        token_id = %token_id,
        "revoked a token"
    );
    let noted = async {
        let notes = owned_notes(config, bucket, &session).await?;
        notes.note_token(token_id, revoked_at).await?;
        Ok::<_, Unnoted>(())
    };
    noted.await.map_err(|why| StartError::Unnoted {
        done: format!(
            "token {token_id} is revoked in the database, and its replicas refuse it within 30 s"
        ),
        why,
        then: format!(
            "Once that is put right, run `token revoke {token_id}` on the store's own database \
             again; a replica of it also writes the notes it lacks when it next starts"
        ),
    })?;
    Ok(revoked)
}

/// Revokes `token_id` in the database: whether it did so now, and when the
/// token was revoked.
async fn revoke_in(
    session: &mut tokio_postgres::Client,
    clock: &dyn Clock,
    token_id: &str,
) -> Result<(bool, SystemTime), StartError> {
    let tx = session.transaction().await.map_err(DbError::from)?;
    let (revoked, revoked_at) = db::tokens::revoke(&tx, token_id, system_time(clock.now_ms()))
        .await?
        .ok_or_else(|| StartError::NoSuchToken(token_id.to_owned()))?;
    db::tokens::notify(&tx).await?;
    let mut committed = std::pin::pin!(commit(tx));
    // It waits as long as it takes: a commit given up on may or may not hold.
    if let Ok(done) = timeout(SAY_WAITING_AFTER, &mut committed).await {
        done?;
    } else {
        tracing::warn!(
            "still waiting for the database to acknowledge the revocation, which a synchronous \
             standby that has stopped answering holds up. The token keeps working until it does"
        );
        committed.await?;
    }
    Ok((revoked, revoked_at))
}

/// `reef-store token list`: every token, oldest first.
pub async fn list_tokens(config: &Config, clock: &dyn Clock) -> Result<Vec<TokenInfo>, StartError> {
    let session = existing_store(config, POOL_SETTINGS).await?;
    let now = system_time(clock.now_ms());
    Ok(db::tokens::all(&*session)
        .await?
        .into_iter()
        .map(|row| TokenInfo {
            ended: auth::state_of(&row, now),
            token_id: row.token_id,
            scope: row.scope,
            label: row.label,
            created_at: row.created_at,
            expires_at: row.expires_at,
        })
        .collect())
}

/// `reef-store pin`: the SPKI pin clients compare, of the configured
/// certificate or of the generated one.
pub async fn pin(config: &Config) -> Result<String, StartError> {
    config.validate()?;
    if let Some(cert) = &config.tls.cert_file {
        return Ok(pin_of_file(cert)?);
    }
    let session = existing_store(config, POOL_SETTINGS).await?;
    let identity = db::tls::current(&*session)
        .await?
        .ok_or(StartError::NoIdentity)?;
    pin_of(&identity.certificate)
        .ok_or_else(|| TlsError::Damaged("its certificate does not parse".to_owned()).into())
}
