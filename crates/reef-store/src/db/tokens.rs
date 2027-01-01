//! `tokens`: a store token's digest, scope and life. The secret is in no row.

use std::time::SystemTime;

use reef_api::store::auth::Scope;
use tokio_postgres::GenericClient;

use super::DbError;

/// A row. It has no `Debug`, so the digest is in no log.
#[derive(Clone)]
pub(crate) struct TokenRow {
    pub(crate) token_id: String,
    /// blake3 of the secret.
    pub(crate) digest: blake3::Hash,
    pub(crate) scope: Scope,
    pub(crate) label: String,
    pub(crate) created_at: SystemTime,
    pub(crate) expires_at: Option<SystemTime>,
    pub(crate) revoked_at: Option<SystemTime>,
}

/// Every token, oldest first.
pub(crate) async fn all(client: &impl GenericClient) -> Result<Vec<TokenRow>, DbError> {
    let found = client
        .query(
            "SELECT token_id, secret_digest, scope, label, created_at, expires_at, revoked_at
             FROM tokens ORDER BY created_at, token_id",
            &[],
        )
        .await?;
    found
        .iter()
        .map(|row| {
            let digest: &[u8] = row.get(1);
            let digest = blake3::Hash::from_slice(digest)
                .map_err(|_| DbError::Corrupt("a token digest is not 32 bytes".to_owned()))?;
            let scope: &str = row.get(2);
            let scope = Scope::ALL
                .into_iter()
                .find(|known| known.as_str() == scope)
                .ok_or_else(|| DbError::Corrupt("a token has an unknown scope".to_owned()))?;
            Ok(TokenRow {
                token_id: row.get(0),
                digest,
                scope,
                label: row.get(3),
                created_at: row.get(4),
                expires_at: row.get(5),
                revoked_at: row.get(6),
            })
        })
        .collect()
}

pub(crate) async fn insert(client: &impl GenericClient, token: &TokenRow) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO tokens (token_id, secret_digest, scope, label, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[
                &token.token_id,
                &&token.digest.as_bytes()[..],
                &token.scope.as_str(),
                &token.label,
                &token.created_at,
                &token.expires_at,
            ],
        )
        .await?;
    Ok(())
}

/// Revokes `token_id`: whether it did so now rather than before, and when it
/// was revoked; `None` where there is no such token.
pub(crate) async fn revoke(
    client: &impl GenericClient,
    token_id: &str,
    now: SystemTime,
) -> Result<Option<(bool, SystemTime)>, DbError> {
    let revoked = client
        .execute(
            "UPDATE tokens SET revoked_at = $2 WHERE token_id = $1 AND revoked_at IS NULL",
            &[&token_id, &now],
        )
        .await?;
    if revoked == 1 {
        return Ok(Some((true, now)));
    }
    let found = client
        .query_opt(
            "SELECT revoked_at FROM tokens WHERE token_id = $1",
            &[&token_id],
        )
        .await?;
    Ok(found.map(|row| (false, row.get(0))))
}

/// Tells the replicas that the tokens changed.
pub(crate) async fn notify(client: &impl GenericClient) -> Result<(), DbError> {
    client
        .execute("SELECT pg_notify('reef_store', 'tokens')", &[])
        .await?;
    Ok(())
}
