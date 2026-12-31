//! What a restore of the database must not take back, kept in the bucket under
//! `meta/kept/` (ADR 0129's amendment of 2026-12-31): the tokens that were
//! revoked, and the signing keys with their retirements. Nothing deletes a
//! note.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hyper::body::Bytes;
use reef_error::{Classify, ErrorKind};
use serde::{Deserialize, Serialize};

use crate::auth::is_token_id;
use crate::bucket::{BucketError, Client, Condition, Key, List, Put};
use crate::db::keys::KeyHistory;
use crate::db::tokens::TokenRow;
use crate::db::{self, DbError, Pool};
use crate::keys::Keks;
use crate::owner::record::{Here, OwnerRecord, Row};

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
         reaches them as {configured:?}. If both name one bucket, set bucket.instance = \
         {recorded:?}"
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
        && *recorded != here.home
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

    /// Writes the note of a revoked token, unless it has one.
    pub(crate) async fn note_token(
        &self,
        token_id: &str,
        revoked_at: SystemTime,
    ) -> Result<(), BucketError> {
        let note = TokenNote {
            revoked_at_ms: millis(revoked_at),
        };
        let body = Bytes::from(serde_json::to_vec(&note).unwrap_or_default());
        // A refusal says that there is one.
        self.bucket
            .put(
                &self.key(&format!("token/{token_id}"))?,
                body,
                Condition::IfNoneMatch,
            )
            .await
            .map(drop)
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
    pub(crate) async fn note_key(
        &self,
        key_id: &str,
        rows: &impl KeyRows,
        keks: &Keks,
        reseal: bool,
    ) -> Result<(), Unnoted> {
        let at = self.key(&format!("key/{key_id}"))?;
        for _ in 0..NOTE_ROUNDS {
            let held = self.key_note(key_id).await?;
            // No row is ever deleted by the store: nothing to note.
            let Some(key) = rows.key_row(key_id).await? else {
                return Ok(());
            };
            let row = KeyNote::of(&key);
            let (note, condition) = match held {
                None => (row, Condition::IfNoneMatch),
                Some((None, etag)) => (row, Condition::IfMatch(etag)),
                Some((Some(held), etag)) => match KeyNote::over(&held, row, keks, reseal) {
                    Some(note) => (note, Condition::IfMatch(etag)),
                    None => return Ok(()),
                },
            };
            let body = Bytes::from(serde_json::to_vec(&note).unwrap_or_default());
            if matches!(
                self.bucket.put(&at, body, condition).await?,
                Put::Created { .. }
            ) {
                return Ok(());
            }
        }
        Err(BucketError::Conflict.into())
    }

    /// Writes what notes `tokens` and `history` call for and the bucket lacks:
    /// those of tokens not in `noted` first, which open a door. For the
    /// database that [`owns`] the bucket.
    pub(crate) async fn catch_up(
        &self,
        tokens: &[TokenRow],
        noted: &HashSet<String>,
        history: &[KeyHistory],
        rows: &impl KeyRows,
        keks: &Keks,
    ) -> Result<(), Unnoted> {
        for token in tokens {
            if let Some(revoked_at) = token.revoked_at
                && !noted.contains(&token.token_id)
            {
                self.note_token(&token.token_id, revoked_at).await?;
            }
        }
        for key in history {
            self.note_key(&key.row.key_id, rows, keks, false).await?;
        }
        Ok(())
    }

    /// Says so where the bucket holds a retirement of the key that `history`
    /// have as current: their database is from before it.
    pub(crate) async fn warn_of_a_retired_key(&self, history: &[KeyHistory]) {
        for key in history.iter().filter(|key| key.retired_at.is_none()) {
            match self.key_note(&key.row.key_id).await {
                Ok(Some((Some(note), _))) if note.retired_at_ms.is_some() => tracing::warn!(
                    key_id = %key.row.key_id,
                    "the signing key this database holds as current was retired: the database \
                     is from before that, restored or rewound"
                ),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "the signing key's note could not be read");
                }
            }
        }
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
