//! What a restore of the database must not take back, kept in the bucket under
//! `meta/kept/` (ADR 0129's amendment of 2026-12-31): the tokens that were
//! revoked, and the signing keys with their retirements. Nothing deletes a
//! note.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::stream::{self, StreamExt as _};
use hyper::body::Bytes;
use jiff::Timestamp;
use reef_error::{Classify, ErrorKind};
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::auth::is_token_id;
use crate::bucket::{BucketError, Client, Condition, Key, List, Put};
use crate::clock::Clock;
use crate::db::keys::KeyHistory;
use crate::db::{self, DbError, Pool, meta};
use crate::keys::Keks;
use crate::owner;
use crate::owner::record::{Here, OwnerRecord, Row};
use crate::store::system_time;

/// How often a key's note that another writer changes underneath is read
/// again.
const NOTE_ROUNDS: usize = 3;

/// Why a database may not write notes: its revocations are then its own, and
/// no business of the store's.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotOwner {
    /// Nothing says whose the bucket is.
    #[error("the bucket holds no readable ownership record")]
    NoRecord,
    /// The record is another store's.
    #[error(
        "the ownership record is another store's: check bucket.endpoint, bucket.name and \
         bucket.prefix"
    )]
    Store,
    /// The record is of this database, at another address.
    #[error(
        "the ownership record names this database as instance {recorded:?}, and this \
         configuration as {configured:?}. If they are one database, set ownership.instance = \
         {recorded:?}"
    )]
    Instance {
        /// The record's.
        recorded: String,
        /// This configuration's.
        configured: String,
    },
    /// The record is of another database.
    #[error(
        "the ownership record names another database. If this one is a copy of the store's, \
         nothing here reaches the store: do it there too"
    )]
    Database,
    /// The record calls its bucket by another name.
    #[error(
        "the ownership record says the store's files are at {recorded:?}, and this configuration \
         names {configured:?}. {advice}",
        advice = home_advice(recorded, configured)
    )]
    Bucket {
        /// The record's.
        recorded: String,
        /// This configuration's.
        configured: String,
    },
    /// The row lacks the record's last commit, or names another owner.
    #[error(
        "this database lacks the ownership record's last commit: it was restored or rewound, or \
         it is a primary that was left behind"
    )]
    Behind,
}

/// Whether the database `row` came from, reached as `here`, owns the bucket
/// whose record is `record`. `row` is read after `record`, so that a beat
/// between the two does not leave it behind.
pub(crate) fn owns(record: Option<&OwnerRecord>, row: &Row, here: &Here) -> Result<(), NotOwner> {
    let record = record.ok_or(NotOwner::NoRecord)?;
    if record.store_id != row.store_id {
        return Err(NotOwner::Store);
    }
    if let Some(recorded) = &record.home
        && !record.home_is(&here.home)
    {
        return Err(NotOwner::Bucket {
            recorded: recorded.clone(),
            configured: here.home.clone(),
        });
    }
    if record.identity != here.identity {
        let (recorded, configured) = (&record.identity, &here.identity);
        return Err(
            if recorded.system_identifier == configured.system_identifier
                && recorded.database_oid == configured.database_oid
            {
                NotOwner::Instance {
                    recorded: recorded.instance.clone(),
                    configured: configured.instance.clone(),
                }
            } else {
                NotOwner::Database
            },
        );
    }
    if record.covered_by(row) {
        Ok(())
    } else {
        Err(NotOwner::Behind)
    }
}

/// The body of `meta/kept/token/{token_id}`. Nothing reads it: that there is
/// an object by that name is the whole note, so a damaged one revokes all the
/// same.
#[derive(Serialize)]
struct TokenNote {
    revoked_at_ms: i64,
}

/// The body of `meta/kept/key/{key_id}`: a `signing_keys` row, its private
/// key sealed as it is there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct KeyNote {
    /// DER `SubjectPublicKeyInfo`, in base64.
    public_key: String,
    /// The nonce, ciphertext and tag, in base64.
    sealed_pkcs8: String,
    kek_id: String,
    created_at_ms: i64,
    retired_at_ms: Option<i64>,
}

fn millis(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

impl KeyNote {
    fn of(key: &KeyHistory) -> Self {
        Self {
            public_key: STANDARD.encode(&key.row.public_key),
            sealed_pkcs8: STANDARD.encode(&key.row.sealed.bytes),
            kek_id: key.row.sealed.kek_id.clone(),
            created_at_ms: millis(key.created_at),
            retired_at_ms: key.retired_at.map(millis),
        }
    }

    /// What to write over `held`, where it says less than `row` does or is
    /// wrong of it. A retirement it holds is kept whatever the row says, so a
    /// restored database takes none back. `reseal` also moves it to the row's
    /// KEK; otherwise a note that opens here is left under its own.
    fn over(held: &Self, row: Self, keks: &Keks, reseal: bool) -> Option<Self> {
        let want = Self {
            retired_at_ms: held.retired_at_ms.or(row.retired_at_ms),
            ..row
        };
        let wrong = held.public_key != want.public_key
            || held.retired_at_ms != want.retired_at_ms
            // Under one KEK a row's sealed bytes never change.
            || (held.kek_id == want.kek_id && held.sealed_pkcs8 != want.sealed_pkcs8)
            || (held.kek_id != want.kek_id
                && (reseal || (!keks.lists(&held.kek_id) && keks.lists(&want.kek_id))));
        wrong.then_some(want)
    }
}

/// Where a key's row is read again, as its note is written.
pub(crate) trait KeyRows: Sync {
    fn key_row(
        &self,
        key_id: &str,
    ) -> impl Future<Output = Result<Option<KeyHistory>, DbError>> + Send;
}

/// A command's session.
impl KeyRows for tokio_postgres::Client {
    async fn key_row(&self, key_id: &str) -> Result<Option<KeyHistory>, DbError> {
        db::keys::one(self, key_id).await
    }
}

/// A replica's pool.
impl KeyRows for Pool {
    async fn key_row(&self, key_id: &str) -> Result<Option<KeyHistory>, DbError> {
        self.read(async |client| db::keys::one(client, key_id).await)
            .await
    }
}

/// The notes of one store's bucket.
#[derive(Clone)]
pub(crate) struct Kept {
    bucket: Arc<Client>,
    prefix: String,
}

impl Kept {
    pub(crate) fn new(bucket: Arc<Client>, prefix: String) -> Self {
        Self { bucket, prefix }
    }

    fn key(&self, name: &str) -> Result<Key, BucketError> {
        Key::new(format!("{}meta/kept/{name}", self.prefix))
            .ok_or_else(|| BucketError::Setup(format!("no key can start with {:?}", self.prefix)))
    }

    /// The ids of the tokens that have a note. A name that is no token's id is
    /// passed over.
    pub(crate) async fn revoked_tokens(&self) -> Result<HashSet<String>, BucketError> {
        let under = format!("{}meta/kept/token/", self.prefix);
        let mut ids = HashSet::new();
        let mut continuation = None;
        loop {
            let page = self
                .bucket
                .list(&List {
                    prefix: &under,
                    delimiter: None,
                    start_after: None,
                    max_keys: 1000,
                    continuation: continuation.as_deref(),
                })
                .await?;
            ids.extend(
                page.keys
                    .iter()
                    .filter_map(|(key, _)| key.strip_prefix(&under))
                    .filter(|id| is_token_id(id))
                    .map(str::to_owned),
            );
            continuation = page.next;
            if continuation.is_none() {
                return Ok(ids);
            }
        }
    }

    /// The key and body of the note of a revoked token.
    fn token_note(
        &self,
        token_id: &str,
        revoked_at: SystemTime,
    ) -> Result<(Key, Bytes), BucketError> {
        let note = TokenNote {
            revoked_at_ms: millis(revoked_at),
        };
        let body = Bytes::from(serde_json::to_vec(&note).unwrap_or_default());
        Ok((self.key(&format!("token/{token_id}"))?, body))
    }

    /// Writes the note of a revoked token, unless it has one.
    pub(crate) async fn note_token(
        &self,
        token_id: &str,
        revoked_at: SystemTime,
    ) -> Result<(), BucketError> {
        let (at, body) = self.token_note(token_id, revoked_at)?;
        // A refusal says that there is one.
        let put = self.bucket.put(&at, body, Condition::IfNoneMatch).await;
        put.map(drop)
    }

    /// [`Kept::note_token`] in one attempt at the bucket.
    async fn note_token_once(
        &self,
        token_id: &str,
        revoked_at: SystemTime,
    ) -> Result<(), BucketError> {
        let (at, body) = self.token_note(token_id, revoked_at)?;
        let put = self
            .bucket
            .put_once(&at, body, Condition::IfNoneMatch)
            .await;
        put.map(drop)
    }

    /// The note of the signing key `key_id`, with its `ETag`; the note is
    /// `None` where the object is no note.
    async fn key_note(
        &self,
        key_id: &str,
    ) -> Result<Option<(Option<KeyNote>, String)>, BucketError> {
        let found = self
            .bucket
            .get(&self.key(&format!("key/{key_id}"))?, None)
            .await?;
        Ok(found.map(|(body, etag)| (serde_json::from_slice(&body).ok(), etag)))
    }

    /// Writes the note of the key `key_id` where it has none, or one that
    /// [`KeyNote::over`] replaces. The key's row is read from `rows` after the
    /// note: a note written since then fails the `If-Match`, so an older row
    /// never replaces a newer one.
    ///
    /// Answers whether the note held a retirement that the row lacks: the
    /// database is then from before it.
    pub(crate) async fn note_key(
        &self,
        key_id: &str,
        rows: &impl KeyRows,
        keks: &Keks,
        reseal: bool,
    ) -> Result<bool, Unnoted> {
        let at = self.key(&format!("key/{key_id}"))?;
        for _ in 0..NOTE_ROUNDS {
            let held = self.key_note(key_id).await?;
            // No row is ever deleted by the store: nothing to note.
            let Some(key) = rows.key_row(key_id).await? else {
                return Ok(false);
            };
            let taken_back = key.retired_at.is_none()
                && matches!(&held, Some((Some(note), _)) if note.retired_at_ms.is_some());
            let row = KeyNote::of(&key);
            let (note, condition) = match held {
                None => (row, Condition::IfNoneMatch),
                Some((None, etag)) => (row, Condition::IfMatch(etag)),
                Some((Some(held), etag)) => match KeyNote::over(&held, row, keks, reseal) {
                    Some(note) => (note, Condition::IfMatch(etag)),
                    None => return Ok(taken_back),
                },
            };
            let body = Bytes::from(serde_json::to_vec(&note).unwrap_or_default());
            if matches!(
                self.bucket.put(&at, body, condition).await?,
                Put::Created { .. }
            ) {
                return Ok(taken_back);
            }
        }
        Err(BucketError::Conflict.into())
    }
}

/// Notes written at once by a replica that catches up.
const AT_ONCE: usize = 16;
/// Between two tries at them, doubling.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// What a replica writes the notes from that its database calls for and the
/// bucket lacks: a command may have failed to write one, and an older build
/// writes none.
pub(crate) struct CatchUp {
    pub(crate) kept: Kept,
    pub(crate) pool: Pool,
    pub(crate) record_key: Key,
    pub(crate) here: Here,
    pub(crate) keks: Arc<Keks>,
    pub(crate) clock: Arc<dyn Clock>,
    /// `ownership.system_identifier`, for reading the row.
    pub(crate) system_identifier: Option<u64>,
}

impl CatchUp {
    /// Writes the notes, beside what the replica serves, trying again until it
    /// has. It then waits for the replica to end, as no loop of one returns.
    pub(crate) async fn run(self) {
        let mut open = false;
        let mut wait = FIRST_RETRY;
        loop {
            match self.pass(&mut open).await {
                Ok(before) => {
                    if let Some(before) = before {
                        tracing::info!(
                            "every revocation made before {before} has its note: a restore can \
                             no longer bring those tokens back"
                        );
                    }
                    break;
                }
                Err(why) => tracing::warn!(
                    error = %why,
                    "not every note is written; trying again in {} s",
                    wait.as_secs()
                ),
            }
            sleep(wait).await;
            wait = (wait * 2).min(LAST_RETRY);
        }
        std::future::pending::<()>().await;
    }

    /// One try. Answers the time before which every revocation the database
    /// holds has its note, or `None` for a database that does not own the
    /// bucket. `open` is set once a revocation has lacked its note.
    async fn pass(&self, open: &mut bool) -> Result<Option<Timestamp>, Unnoted> {
        // What this try has written, so that it ends whatever the listing
        // shows.
        let mut written = HashSet::new();
        // Looked at again after writing: a revocation made meanwhile may have
        // left no note.
        loop {
            match self.look(open, &mut written).await? {
                Look::Wrote => {}
                Look::Complete(before) => return Ok(Some(before)),
                Look::NotOurs => return Ok(None),
            }
        }
    }

    /// Writes what the database calls for as it is read now.
    async fn look(&self, open: &mut bool, written: &mut HashSet<String>) -> Result<Look, Unnoted> {
        let record = self
            .kept
            .bucket
            .get(&self.record_key, None)
            .await?
            .and_then(|(body, _)| owner::parse_record(&body));
        // Before the table, so that a revocation made while the list is read
        // is seen.
        let noted = self.kept.revoked_tokens().await?;
        let before = Timestamp::from_millisecond(self.clock.now_ms()).unwrap_or_default();
        let (history, tokens, owns) = self
            .pool
            .read(async |client| {
                let history = db::keys::history(client).await?;
                let tokens = db::tokens::all(client).await?;
                // Read after the record, so a beat between the two is no lag.
                let found = meta::read(client, self.system_identifier)
                    .await?
                    .ok_or_else(|| DbError::Corrupt("store_meta has no row".to_owned()))?;
                Ok((
                    history,
                    tokens,
                    owns(record.as_ref(), &found.row, &self.here),
                ))
            })
            .await?;
        // One that has expired needs no note: a restored row still says when.
        let now = system_time(self.clock.now_ms());
        let missing: Vec<(String, SystemTime)> = tokens
            .iter()
            .filter(|token| token.expires_at.is_none_or(|at| at > now))
            .filter(|token| !noted.contains(&token.token_id) && !written.contains(&token.token_id))
            .filter_map(|token| Some((token.token_id.clone(), token.revoked_at?)))
            .collect();
        if let Err(why) = owns {
            tracing::info!("no note is written: {why}");
            for key in history.iter().filter(|key| key.retired_at.is_none()) {
                let held = self.kept.key_note(&key.row.key_id).await?;
                if matches!(held, Some((Some(note), _)) if note.retired_at_ms.is_some()) {
                    warn_of_a_retired_key(&key.row.key_id);
                }
            }
            // Ownership lost halfway may come back, and the rest is then due.
            return if *open && !missing.is_empty() {
                Err(why.into())
            } else {
                Ok(Look::NotOurs)
            };
        }
        let wrote = !missing.is_empty();
        if wrote && !std::mem::replace(open, true) {
            tracing::warn!(
                token_count = missing.len(),
                "revocations in the database have no note in the bucket yet: until they do, \
                 restoring the database to before one of them brings its token back"
            );
        }
        // Each is tried, so that one the bucket refuses holds up no other.
        let tokens = self.note_tokens(missing, written).await;
        let mut keys = Ok(());
        for key in &history {
            let key_id = &key.row.key_id;
            match self
                .kept
                .note_key(key_id, &self.pool, &self.keks, false)
                .await
            {
                Ok(true) => warn_of_a_retired_key(key_id),
                Ok(false) => {}
                Err(error) => keys = keys.and(Err(error)),
            }
        }
        tokens?;
        keys?;
        Ok(if wrote {
            Look::Wrote
        } else {
            Look::Complete(before)
        })
    }

    /// Notes the revocations of `missing`, [`AT_ONCE`] at a time, and answers
    /// the first failure. A note the bucket refuses holds up no other, but
    /// after [`AT_ONCE`] failures with none written between them the rest
    /// are left for the next try.
    async fn note_tokens(
        &self,
        missing: Vec<(String, SystemTime)>,
        written: &mut HashSet<String>,
    ) -> Result<(), Unnoted> {
        let mut left = missing.len();
        let writes = missing.into_iter().map(|(token_id, revoked_at)| {
            let kept = self.kept.clone();
            async move {
                let noted = kept.note_token_once(&token_id, revoked_at).await;
                noted.map(|()| token_id)
            }
        });
        let mut writes = stream::iter(writes).buffer_unordered(AT_ONCE);
        let mut refused = Ok(());
        let mut in_a_row = 0;
        while let Some(noted) = writes.next().await {
            match noted {
                Ok(token_id) => {
                    written.insert(token_id);
                    left -= 1;
                    in_a_row = 0;
                }
                Err(error) => {
                    refused = refused.and(Err(error));
                    in_a_row += 1;
                    // A bucket that takes none is not sent all of them.
                    if in_a_row == AT_ONCE {
                        break;
                    }
                }
            }
        }
        if refused.is_err() {
            tracing::warn!(token_count = left, "revocations still have no note");
        }
        Ok(refused?)
    }
}

/// What one look at the database found.
enum Look {
    /// It does not own the bucket, and nothing is due.
    NotOurs,
    /// Some revocation lacked its note, and each has it now.
    Wrote,
    /// None did, of those made before this time.
    Complete(Timestamp),
}

fn warn_of_a_retired_key(key_id: &str) {
    tracing::warn!(
        key_id = %key_id,
        "the signing key this database holds as current was retired: the database is from \
         before that, restored or rewound"
    );
}

/// What to do about a record that names `recorded` where a configuration
/// names `configured`, both in
/// [`BucketConfig::home`](crate::config::BucketConfig)'s form.
pub(crate) fn home_advice(recorded: &str, configured: &str) -> String {
    match (recorded.split_once('/'), configured.split_once('/')) {
        (Some((address, bucket)), Some((_, ours))) if bucket == ours => {
            format!("If both addresses reach one bucket, set bucket.instance = {address:?}")
        }
        _ => "The bucket's name or the prefix differs: these are a copy of the store's files, \
              or the store was moved, for which docs/store-server.md has the steps"
            .to_owned(),
    }
}

/// Why a command's note is not in the bucket.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Unnoted {
    /// The bucket did not take it.
    #[error("the bucket could not be used: {0}")]
    Bucket(#[from] BucketError),
    /// Whose the bucket is could not be told.
    #[error("the database could not be read: {0}")]
    Db(#[from] DbError),
    /// This database may not write it.
    #[error("this database does not own the bucket: {0}")]
    NotOwner(#[from] NotOwner),
}

impl Classify for Unnoted {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Bucket(error) => error.kind(),
            Self::Db(error) => error.kind(),
            Self::NotOwner(_) => ErrorKind::Conflict,
        }
    }
}
