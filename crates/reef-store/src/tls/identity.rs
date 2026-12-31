//! The identity the store makes for itself: its key sealed in `tls_identity`,
//! and the certificate issued over it (ADR 0129 decisions 11 and 13).

use std::time::{Duration, SystemTime};

use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use zeroize::Zeroizing;

use super::{Presented, TlsError, presented};
use crate::db::tls::{IdentityRow, SEALED_AS};
use crate::db::{self, DbError, commit};
use crate::keys::{Keks, KeyError};
use crate::locks::{FIRST_START_LOCK, LOCK_SPACE};
use crate::store::Replica;

/// How long a generated certificate is good for.
const VALIDITY: Duration = Duration::from_hours(397 * 24);
/// How long before its end it is issued again, over the same key.
const RENEW_BEFORE: Duration = Duration::from_hours(30 * 24);
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum When {
    /// Makes the identity if there is none, and issues its certificate again
    /// if it lacks a configured name.
    Starting,
    /// Never makes one, which would change the pin under a running replica,
    /// and does not judge the names, which replicas configured unlike each
    /// other would keep rewriting.
    Serving,
}

/// Whether `leaf` answers for every one of `names`.
fn names_all(leaf: &[u8], names: &[String]) -> bool {
    let der = CertificateDer::from(leaf);
    let Ok(certificate) = webpki::EndEntityCert::try_from(&der) else {
        return false;
    };
    names.iter().all(|name| {
        ServerName::try_from(name.as_str())
            .is_ok_and(|name| certificate.verify_is_valid_for_subject_name(&name).is_ok())
    })
}

/// A certificate for `key` over `names`, and when it ends.
fn issue(
    key: &KeyPair,
    names: &[String],
    now: SystemTime,
) -> Result<(Vec<u8>, SystemTime), TlsError> {
    let mut params = CertificateParams::new(names.to_vec()).map_err(TlsError::Generate)?;
    let start = now - Duration::from_hours(1);
    let end = start + VALIDITY;
    params.not_before = start.into();
    params.not_after = end.into();
    params
        .distinguished_name
        .push(DnType::CommonName, "reef-store");
    let certificate = params.self_signed(key).map_err(TlsError::Generate)?;
    Ok((certificate.der().to_vec(), end))
}

fn open(keks: &Keks, row: &IdentityRow) -> Result<KeyPair, TlsError> {
    let pem = keks
        .open(SEALED_AS, &row.sealed)
        .map_err(|error| match error {
            KeyError::Unknown(_) => TlsError::Unopenable(error),
            error => TlsError::Damaged(error.to_string()),
        })?;
    std::str::from_utf8(&pem)
        .ok()
        .and_then(|pem| KeyPair::from_pem(pem).ok())
        .ok_or_else(|| TlsError::Damaged("it holds no private key".to_owned()))
}

/// The stored identity, as it is to be presented. `None` while serving where
/// there is none.
pub(super) async fn identity(
    replica: &Replica,
    names: &[String],
    when: When,
    now: SystemTime,
) -> Result<Option<Presented>, TlsError> {
    let work = replica.pool.in_time(async {
        let mut client = replica.pool.get().await?;
        let found = identity_on(&mut client, &replica.keks, names, when, now).await;
        client.answered();
        Ok(found)
    });
    work.await?
}

async fn identity_on(
    client: &mut tokio_postgres::Client,
    keks: &Keks,
    names: &[String],
    when: When,
    now: SystemTime,
) -> Result<Option<Presented>, TlsError> {
    let tx = client.transaction().await.map_err(DbError::from)?;
    // One replica writes it at a time, and no key command runs meanwhile.
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, $2)",
        &[&LOCK_SPACE, &FIRST_START_LOCK],
    )
    .await
    .map_err(DbError::from)?;
    let found = db::tls::current(&tx).await?;
    let (key, row, write) = match found {
        Some(mut row) => {
            let key = open(keks, &row)?;
            let fresh = row
                .not_after
                .duration_since(now)
                .is_ok_and(|left| left > RENEW_BEFORE);
            let write = !fresh || (when == When::Starting && !names_all(&row.certificate, names));
            if write {
                (row.certificate, row.not_after) = issue(&key, names, now)?;
            }
            (key, row, write)
        }
        None if when == When::Serving => return Ok(None),
        None => {
            let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(TlsError::Generate)?;
            // Under the KEK the signing key is sealed under, which every
            // replica holds; the first listed may be one only this one has.
            let signing = db::keys::current(&tx)
                .await?
                .ok_or_else(|| TlsError::Damaged("there is no signing key".to_owned()))?;
            let pem = Zeroizing::new(key.serialize_pem());
            let sealed = keks
                .seal(&signing.sealed.kek_id, SEALED_AS, pem.as_bytes())
                .map_err(TlsError::Seal)?;
            let (certificate, not_after) = issue(&key, names, now)?;
            let row = IdentityRow {
                sealed,
                certificate,
                not_after,
            };
            (key, row, true)
        }
    };
    if write {
        db::tls::put(&tx, &row).await?;
        commit(tx).await?;
    }
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let made = presented(vec![CertificateDer::from(row.certificate)], private)?;
    if write {
        tracing::info!(pin = %made.pin, "issued the store's certificate");
    }
    Ok(Some(made))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_certificate_answers_for_its_names_and_ends_in_397_days() {
        let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let names = ["localhost", "127.0.0.1", "store.example"].map(str::to_owned);
        let now = SystemTime::now();

        let (der, end) = issue(&pair, &names, now).unwrap();

        assert!(names_all(&der, &names));
        assert!(!names_all(&der, &["other.example".to_owned()]));
        assert!(!names_all(&der, &["10.0.0.1".to_owned()]));
        let life = end.duration_since(now).unwrap();
        assert!(life <= VALIDITY);
        assert!(life > VALIDITY.saturating_sub(Duration::from_hours(2)));
    }
}
