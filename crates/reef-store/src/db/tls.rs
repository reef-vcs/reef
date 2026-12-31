//! `tls_identity`: the one generated identity of a store's listeners, its key
//! sealed and its certificate as issued.

use std::time::SystemTime;

use tokio_postgres::GenericClient;

use super::DbError;
use crate::keys::Sealed;

/// The row's key is bound to this name.
pub(crate) const SEALED_AS: &str = "tls_identity";

/// The row.
#[derive(Clone, Debug)]
pub(crate) struct IdentityRow {
    /// The PKCS#8 PEM of the key.
    pub(crate) sealed: Sealed,
    /// DER.
    pub(crate) certificate: Vec<u8>,
    pub(crate) not_after: SystemTime,
}

pub(crate) async fn current(client: &impl GenericClient) -> Result<Option<IdentityRow>, DbError> {
    let found = client
        .query_opt(
            "SELECT sealed_pkcs8, kek_id, certificate, not_after FROM tls_identity",
            &[],
        )
        .await?;
    Ok(found.map(|row| IdentityRow {
        sealed: Sealed {
            bytes: row.get(0),
            kek_id: row.get(1),
        },
        certificate: row.get(2),
        not_after: row.get(3),
    }))
}

/// Writes the row, whole, over any that is there.
pub(crate) async fn put(client: &impl GenericClient, row: &IdentityRow) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO tls_identity (id, sealed_pkcs8, kek_id, certificate, not_after)
             VALUES (1, $1, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET sealed_pkcs8 = $1, kek_id = $2, certificate = $3,
                 not_after = $4",
            &[
                &row.sealed.bytes,
                &row.sealed.kek_id,
                &row.certificate,
                &row.not_after,
            ],
        )
        .await?;
    Ok(())
}

pub(crate) async fn delete(client: &impl GenericClient) -> Result<(), DbError> {
    client.execute("DELETE FROM tls_identity", &[]).await?;
    Ok(())
}
