//! `signing_keys`: the store's ed25519 keys, sealed. One is current.

use std::time::SystemTime;

use tokio_postgres::GenericClient;

use super::DbError;
use crate::keys::Sealed;

/// A row.
#[derive(Clone, Debug)]
pub(crate) struct SigningKeyRow {
    /// SHA-256 hex of `public_key`.
    pub(crate) key_id: String,
    /// DER `SubjectPublicKeyInfo`.
    pub(crate) public_key: Vec<u8>,
    pub(crate) sealed: Sealed,
}

fn row(found: &tokio_postgres::Row) -> SigningKeyRow {
    SigningKeyRow {
        key_id: found.get(0),
        public_key: found.get(1),
        sealed: Sealed {
            bytes: found.get(2),
            kek_id: found.get(3),
        },
    }
}

const COLUMNS: &str = "SELECT key_id, public_key, sealed_pkcs8, kek_id FROM signing_keys";

/// A key with when it was made and, where it was, retired.
pub(crate) struct KeyHistory {
    pub(crate) row: SigningKeyRow,
    pub(crate) created_at: SystemTime,
    pub(crate) retired_at: Option<SystemTime>,
}

const HISTORY: &str = "SELECT key_id, public_key, sealed_pkcs8, kek_id, created_at, retired_at
     FROM signing_keys";

fn with_history(found: &tokio_postgres::Row) -> KeyHistory {
    KeyHistory {
        row: row(found),
        created_at: found.get(4),
        retired_at: found.get(5),
    }
}

/// Every key, oldest first.
pub(crate) async fn history(client: &impl GenericClient) -> Result<Vec<KeyHistory>, DbError> {
    let found = client
        .query(&format!("{HISTORY} ORDER BY created_at, key_id"), &[])
        .await?;
    Ok(found.iter().map(with_history).collect())
}

/// The key `key_id`; `None` where there is none by it.
pub(crate) async fn one(
    client: &impl GenericClient,
    key_id: &str,
) -> Result<Option<KeyHistory>, DbError> {
    let found = client
        .query_opt(&format!("{HISTORY} WHERE key_id = $1"), &[&key_id])
        .await?;
    Ok(found.as_ref().map(with_history))
}

/// The current key.
pub(crate) async fn current(client: &impl GenericClient) -> Result<Option<SigningKeyRow>, DbError> {
    let found = client
        .query_opt(&format!("{COLUMNS} WHERE retired_at IS NULL"), &[])
        .await?;
    Ok(found.as_ref().map(row))
}

/// Every key, retired ones included, locked against another rewrap.
pub(crate) async fn all_for_update(
    client: &impl GenericClient,
) -> Result<Vec<SigningKeyRow>, DbError> {
    let found = client
        .query(&format!("{COLUMNS} ORDER BY key_id FOR UPDATE"), &[])
        .await?;
    Ok(found.iter().map(row).collect())
}

pub(crate) async fn insert(
    client: &impl GenericClient,
    key: &SigningKeyRow,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO signing_keys (key_id, public_key, sealed_pkcs8, kek_id, created_at)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &key.key_id,
                &key.public_key,
                &key.sealed.bytes,
                &key.sealed.kek_id,
                &now,
            ],
        )
        .await?;
    Ok(())
}

/// Retires the current key, which `signing_keys_one_current` needs before
/// another is inserted.
pub(crate) async fn retire_current(
    client: &impl GenericClient,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "UPDATE signing_keys SET retired_at = $1 WHERE retired_at IS NULL",
            &[&now],
        )
        .await?;
    Ok(())
}

pub(crate) async fn reseal(
    client: &impl GenericClient,
    key_id: &str,
    sealed: &Sealed,
) -> Result<(), DbError> {
    client
        .execute(
            "UPDATE signing_keys SET sealed_pkcs8 = $2, kek_id = $3 WHERE key_id = $1",
            &[&key_id, &sealed.bytes, &sealed.kek_id],
        )
        .await?;
    Ok(())
}

/// Tells the replicas that the keys changed.
pub(crate) async fn notify(client: &impl GenericClient) -> Result<(), DbError> {
    client
        .execute("SELECT pg_notify('reef_store', 'key')", &[])
        .await?;
    Ok(())
}
