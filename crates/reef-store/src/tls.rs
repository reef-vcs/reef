//! The listener's TLS (ADR 0129 decisions 11 and 13): TLS 1.3 and 1.2 on
//! ring, no client certificate, no 0-RTT. The certificate is the operator's
//! pair of files, read again when they change, or an identity the store makes
//! once, keeps sealed in `tls_identity`, and every replica serves, so that
//! clients pin one key.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use reef_error::{Classify, ErrorKind};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use zeroize::Zeroizing;

use crate::config::TlsConfig;
use crate::db::tls::{IdentityRow, SEALED_AS};
use crate::db::{self, DbError, commit};
use crate::keys::{Keks, KeyError};
use crate::locks::{FIRST_START_LOCK, LOCK_SPACE};
use crate::store::Replica;

/// How long a generated certificate is good for.
const VALIDITY: Duration = Duration::from_hours(397 * 24);
/// How long before its end it is issued again, over the same key.
const RENEW_BEFORE: Duration = Duration::from_hours(30 * 24);
/// What every generated certificate names, besides `tls.generated_names`.
const LOCAL_NAMES: [&str; 2] = ["localhost", "127.0.0.1"];

/// Why the listener has no certificate to present.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TlsError {
    /// A configured file cannot be used.
    #[error("{}: {problem}", path.display())]
    File {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        problem: String,
    },
    /// The key does not match the certificate, or rustls refused them.
    #[error("the certificate and key do not make a usable pair")]
    Pair(#[source] rustls::Error),
    /// No listed KEK is the one the generated identity is sealed under.
    #[error(
        "the store's TLS identity cannot be opened: {0}. Name that KEK in signing.kek_files, or, \
         if it is lost for good, run `reef-store key rotate --lost-kek`, which makes clients pin \
         a new key"
    )]
    Unopenable(#[source] KeyError),
    /// The sealed identity is not what the store wrote.
    #[error(
        "the database's TLS identity is damaged: {0}. Serve a certificate of your own with \
         tls.cert_file and tls.key_file, or delete the row (DELETE FROM tls_identity), and the \
         next `serve` makes a new one, which every client has to pin"
    )]
    Damaged(String),
    /// A certificate could not be generated.
    #[error("cannot make the listener's certificate: {0}")]
    Generate(#[source] rcgen::Error),
    /// The KEK the signing key is sealed under cannot seal the identity.
    #[error(transparent)]
    Seal(KeyError),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

impl TlsError {
    /// Whether the operator has to change a file, the KEKs or the
    /// configuration.
    pub(crate) fn is_the_operators(&self) -> bool {
        matches!(
            self,
            Self::File { .. } | Self::Pair(_) | Self::Unopenable(_) | Self::Seal(_)
        )
    }
}

impl Classify for TlsError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::File { .. } | Self::Pair(_) | Self::Unopenable(_) | Self::Seal(_) => {
                ErrorKind::InvalidArgument
            }
            Self::Damaged(_) | Self::Generate(_) => ErrorKind::Internal,
            Self::Db(error) => error.kind(),
        }
    }
}

/// The SPKI pin of a DER certificate.
pub(crate) fn pin_of(leaf: &[u8]) -> Option<String> {
    reef_client::remote::fingerprint(leaf)
}

/// The pin of the first certificate in the PEM file at `path`.
pub(crate) fn pin_of_file(path: &Path) -> Result<String, TlsError> {
    let chain = read_chain(path)?;
    pin_of(&chain[0]).ok_or_else(|| file(path, "its certificate does not parse"))
}

fn file(path: &Path, problem: impl Into<String>) -> TlsError {
    TlsError::File {
        path: path.to_owned(),
        problem: problem.into(),
    }
}

fn read_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        // The parser's own words can quote the file, which may be the key
        // named by mistake.
        .map_err(|_| file(path, "is not a readable PEM certificate chain"))
        .and_then(|chain| {
            if chain.is_empty() {
                Err(file(path, "holds no certificate"))
            } else {
                Ok(chain)
            }
        })
}

/// What is presented.
struct Presented {
    key: Arc<CertifiedKey>,
    pin: String,
}

fn presented(
    chain: Vec<CertificateDer<'static>>,
    private: PrivateKeyDer<'static>,
) -> Result<Presented, TlsError> {
    let pin = chain.first().and_then(|leaf| pin_of(leaf));
    let provider = rustls::crypto::ring::default_provider();
    let key = CertifiedKey::from_der(chain, private, &provider).map_err(TlsError::Pair)?;
    let pin = pin.ok_or(TlsError::Pair(rustls::Error::General(
        "the certificate does not parse".to_owned(),
    )))?;
    Ok(Presented {
        key: Arc::new(key),
        pin,
    })
}

/// When each of a pair's files changed, and how long it is.
type Stamp = [Option<(SystemTime, u64)>; 2];

fn stamp(cert: &Path, key: &Path) -> Stamp {
    [cert, key].map(|path| {
        let found = std::fs::metadata(path).ok()?;
        Some((found.modified().ok()?, found.len()))
    })
}

fn load_pair(cert: &Path, key: &Path) -> Result<Presented, TlsError> {
    let private = PrivateKeyDer::from_pem_file(key)
        .map_err(|_| file(key, "is not a readable PEM private key"))?;
    presented(read_chain(cert)?, private)
}

/// The operator's pair, and what its files looked like when last read.
struct Files {
    cert: PathBuf,
    key: PathBuf,
    read: Mutex<Stamp>,
}

enum Source {
    Files(Files),
    /// The names a certificate issued here carries.
    Generated(Vec<String>),
}

/// The certificate the listener presents.
pub(crate) struct Certificate {
    current: Mutex<Presented>,
    source: Source,
}

impl std::fmt::Debug for Certificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certificate").finish_non_exhaustive()
    }
}

impl ResolvesServerCert for Certificate {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.lock().key))
    }
}

impl Certificate {
    fn lock(&self) -> std::sync::MutexGuard<'_, Presented> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The SPKI pin clients compare.
    pub(crate) fn pin(&self) -> String {
        self.lock().pin.clone()
    }

    /// The operator's pair at `cert` and `key`.
    fn from_files(cert: &Path, key: &Path) -> Result<Self, TlsError> {
        let read = stamp(cert, key);
        Ok(Self {
            current: Mutex::new(load_pair(cert, key)?),
            source: Source::Files(Files {
                cert: cert.to_owned(),
                key: key.to_owned(),
                read: Mutex::new(read),
            }),
        })
    }

    /// The certificate `[tls]` asks for, made if it is the generated one and
    /// no replica has made it yet.
    pub(crate) async fn load(
        config: &TlsConfig,
        replica: &Replica,
        now: SystemTime,
    ) -> Result<Self, TlsError> {
        if let (Some(cert), Some(key)) = (&config.cert_file, &config.key_file) {
            return Self::from_files(cert, key);
        }
        let mut names: Vec<String> = LOCAL_NAMES.map(str::to_owned).into();
        for name in &config.generated_names {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        let made = identity(replica, &names, When::Starting, now).await?;
        let made = made.ok_or_else(|| TlsError::Damaged("no identity was written".to_owned()))?;
        Ok(Self {
            current: Mutex::new(made),
            source: Source::Generated(names),
        })
    }

    /// Reads changed files again, or the stored identity, which another
    /// replica may have issued again. A certificate that cannot be read
    /// leaves the one in use.
    pub(crate) async fn refresh(&self, replica: &Replica, now: SystemTime) {
        let read = match &self.source {
            Source::Files(files) => self.reload(files),
            Source::Generated(names) => {
                identity(replica, names, When::Serving, now)
                    .await
                    .map(|found| {
                        if let Some(found) = found {
                            *self.lock() = found;
                        }
                    })
            }
        };
        if let Err(error) = read {
            tracing::warn!(error = %error, "the certificate in use is kept");
        }
    }

    fn reload(&self, files: &Files) -> Result<(), TlsError> {
        let mut read = files.read.lock().unwrap_or_else(PoisonError::into_inner);
        let found = stamp(&files.cert, &files.key);
        if found == *read {
            return Ok(());
        }
        // The stamp moves only on success, so a broken pair is tried again.
        let pair = load_pair(&files.cert, &files.key)?;
        *read = found;
        tracing::info!(pin = %pair.pin, "read the changed certificate");
        *self.lock() = pair;
        Ok(())
    }
}

/// The server's TLS settings over `certificate`.
pub(crate) fn server_config(certificate: Arc<Certificate>) -> Result<ServerConfig, TlsError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(TlsError::Pair)?
        .with_no_client_auth()
        .with_cert_resolver(certificate);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config.max_early_data_size = 0;
    Ok(config)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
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
async fn identity(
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

    fn write_pair(cert: &Path, key: &Path) -> String {
        let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let signed = CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .self_signed(&pair)
            .unwrap();
        std::fs::write(cert, signed.pem()).unwrap();
        std::fs::write(key, pair.serialize_pem()).unwrap();
        pin_of(signed.der()).unwrap()
    }

    #[test]
    fn changed_files_are_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        let first = write_pair(&cert, &key);
        let certificate = Certificate::from_files(&cert, &key).unwrap();
        let Source::Files(files) = &certificate.source else {
            panic!("the source is the files");
        };
        assert_eq!(certificate.pin(), first);
        certificate.reload(files).unwrap();
        assert_eq!(certificate.pin(), first);

        // A pair caught half written leaves the old one in use.
        std::fs::write(&key, "not a key").unwrap();
        assert!(matches!(
            certificate.reload(files),
            Err(TlsError::File { .. })
        ));
        assert_eq!(certificate.pin(), first);

        let second = write_pair(&cert, &key);
        assert_ne!(first, second);
        certificate.reload(files).unwrap();
        assert_eq!(certificate.pin(), second);
    }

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
