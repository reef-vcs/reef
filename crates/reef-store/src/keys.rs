//! The key-encryption keys, and how the store's signing key is sealed under
//! them (ADR 0129 decision 11). A database dump alone is not a signing key:
//! the KEKs are files the operator keeps apart from it.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use reef_error::{Classify, ErrorKind};
use reef_store_core::names::hex_of;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use zeroize::Zeroizing;

/// The length of a KEK file: 32 random bytes.
const KEK_LEN: usize = 32;

/// Why the keys cannot seal or open.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// `signing.kek_files` is empty.
    #[error("signing.kek_files names no file; it needs at least one")]
    NoKek,
    /// A KEK file cannot be used.
    #[error("the KEK file {}: {problem}", path.display())]
    File {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        problem: String,
    },
    /// No listed KEK is the one a row was sealed under.
    #[error(
        "no file in signing.kek_files holds KEK {0}, under which a key in the database is sealed"
    )]
    Unknown(String),
    /// The row does not open under its KEK.
    #[error("a sealed key does not open under KEK {0}: the row or the file is damaged")]
    Unopenable(String),
    /// The system's random source failed.
    #[error("the system's random source failed")]
    Random,
}

impl Classify for KeyError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NoKek | Self::File { .. } | Self::Unknown(_) => ErrorKind::InvalidArgument,
            Self::Unopenable(_) | Self::Random => ErrorKind::Internal,
        }
    }
}

/// A sealed private key, as its row holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sealed {
    /// The nonce, then the ciphertext and its tag.
    pub(crate) bytes: Vec<u8>,
    /// The KEK it is sealed under.
    pub(crate) kek_id: String,
}

struct Kek {
    id: String,
    key: LessSafeKey,
}

/// The KEKs of `signing.kek_files`. The first seals a new store's key, and is
/// the one `key rewrap` moves every key to.
pub(crate) struct Keks(Vec<Kek>);

impl Keks {
    /// Reads every file.
    pub(crate) fn load(paths: &[PathBuf]) -> Result<Self, KeyError> {
        let keks = paths
            .iter()
            .map(|path| read(path))
            .collect::<Result<Vec<_>, _>>()?;
        if keks.is_empty() {
            return Err(KeyError::NoKek);
        }
        Ok(Self(keks))
    }

    /// The id of the first KEK.
    pub(crate) fn first_id(&self) -> &str {
        &self.0[0].id
    }

    fn find(&self, id: &str) -> Result<&Kek, KeyError> {
        self.0
            .iter()
            .find(|kek| kek.id == id)
            .ok_or_else(|| KeyError::Unknown(id.to_owned()))
    }

    /// `secret` sealed under KEK `kek_id`, bound to `name`, the row's key.
    pub(crate) fn seal(&self, kek_id: &str, name: &str, secret: &[u8]) -> Result<Sealed, KeyError> {
        let kek = self.find(kek_id)?;
        let mut nonce = [0_u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| KeyError::Random)?;
        let mut bytes = nonce.to_vec();
        let mut sealed = secret.to_vec();
        kek.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(name.as_bytes()),
                &mut sealed,
            )
            .map_err(|_| KeyError::Random)?;
        bytes.append(&mut sealed);
        Ok(Sealed {
            bytes,
            kek_id: kek.id.clone(),
        })
    }

    /// Whether a listed KEK is the one `sealed` says it is under, or opens it
    /// all the same.
    pub(crate) fn may_open(&self, name: &str, sealed: &Sealed) -> bool {
        self.0.iter().any(|kek| {
            let under = Sealed {
                kek_id: kek.id.clone(),
                ..sealed.clone()
            };
            kek.id == sealed.kek_id || self.open(name, &under).is_ok()
        })
    }

    /// The secret in `sealed`, which was sealed for `name`.
    pub(crate) fn open(&self, name: &str, sealed: &Sealed) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        let kek = self.find(&sealed.kek_id)?;
        let unopenable = || KeyError::Unopenable(kek.id.clone());
        let (nonce, ciphertext) = sealed
            .bytes
            .split_at_checked(NONCE_LEN)
            .ok_or_else(unopenable)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| unopenable())?;
        let mut opened = Zeroizing::new(ciphertext.to_vec());
        let length = kek
            .key
            .open_in_place(nonce, Aad::from(name.as_bytes()), &mut opened)
            .map_err(|_| unopenable())?
            .len();
        opened.truncate(length);
        Ok(opened)
    }
}

fn read(path: &Path) -> Result<Kek, KeyError> {
    let file = |problem: String| KeyError::File {
        path: path.to_owned(),
        problem,
    };
    let bytes = Zeroizing::new(std::fs::read(path).map_err(|error| file(error.to_string()))?);
    if bytes.len() != KEK_LEN {
        return Err(file(format!(
            "holds {} bytes; a KEK is {KEK_LEN} random bytes",
            bytes.len()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path)
            .map_err(|error| file(error.to_string()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                "a KEK file is readable by other users; make it mode 0600"
            );
        }
    }
    let key = UnboundKey::new(&AES_256_GCM, &bytes)
        .map_err(|_| file("is not a usable key".to_owned()))?;
    Ok(Kek {
        id: blake3::hash(&bytes).to_hex()[..16].to_owned(),
        key: LessSafeKey::new(key),
    })
}

/// Writes a new KEK at `path`, mode 0600, unless a file is there already. The
/// key is written beside it and linked into place, so that whoever finds the
/// file finds the whole key.
pub(crate) fn create(path: &Path) -> Result<(), KeyError> {
    let file = |problem: String| KeyError::File {
        path: path.to_owned(),
        problem,
    };
    // A KEK mounted read-only is left alone.
    if path.try_exists().map_err(|error| file(error.to_string()))? {
        return Ok(());
    }
    let random = SystemRandom::new();
    let mut bytes = Zeroizing::new([0_u8; KEK_LEN]);
    let mut suffix = [0_u8; 8];
    random
        .fill(bytes.as_mut_slice())
        .and_then(|()| random.fill(&mut suffix))
        .map_err(|_| KeyError::Random)?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let unfinished = directory.join(format!(".kek-{}.tmp", hex_of(&suffix)));
    let written = write_new(&unfinished, bytes.as_slice()).and_then(|()| {
        match std::fs::hard_link(&unfinished, path) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
            // The name has to survive a crash as the key sealed under it will.
            _ => std::fs::File::open(directory)?.sync_all(),
        }
    });
    let _ = std::fs::remove_file(&unfinished);
    written.map_err(|error| file(error.to_string()))
}

/// Writes `bytes` to a new file at `path`, mode 0600, and syncs it.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut created = options.open(path)?;
    created.write_all(bytes)?;
    created.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kek_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        create(&path).unwrap();
        path
    }

    #[test]
    fn seal_then_open_round_trips_and_a_wrong_kek_fails() {
        let dir = tempfile::tempdir().unwrap();
        let keks = Keks::load(&[kek_file(dir.path(), "kek")]).unwrap();
        let sealed = keks
            .seal(keks.first_id(), "a-key-id", b"the private key")
            .unwrap();
        assert!(!sealed.bytes.windows(7).any(|part| part == b"private"));
        assert_eq!(*keks.open("a-key-id", &sealed).unwrap(), b"the private key");
        assert!(matches!(
            keks.open("another-key-id", &sealed),
            Err(KeyError::Unopenable(_))
        ));

        let other = Keks::load(&[kek_file(dir.path(), "other")]).unwrap();
        assert!(matches!(
            other.open("a-key-id", &sealed),
            Err(KeyError::Unknown(id)) if id == sealed.kek_id
        ));
        let relabelled = Sealed {
            kek_id: other.first_id().to_owned(),
            ..sealed
        };
        assert!(matches!(
            other.open("a-key-id", &relabelled),
            Err(KeyError::Unopenable(_))
        ));
    }

    #[test]
    fn an_older_kek_in_the_list_still_opens() {
        let dir = tempfile::tempdir().unwrap();
        let old = kek_file(dir.path(), "old");
        let alone = Keks::load(std::slice::from_ref(&old)).unwrap();
        let sealed = alone.seal(alone.first_id(), "a-key-id", b"secret").unwrap();
        let both = Keks::load(&[kek_file(dir.path(), "new"), old]).unwrap();
        assert_eq!(*both.open("a-key-id", &sealed).unwrap(), b"secret");
        assert_ne!(both.first_id(), sealed.kek_id);
        // The list's order does not decide where a key is sealed.
        assert_eq!(
            both.seal(&sealed.kek_id, "a-key-id", b"secret")
                .unwrap()
                .kek_id,
            sealed.kek_id
        );
    }

    /// Another process that finds the file finds the whole KEK.
    #[test]
    fn a_kek_is_whole_as_soon_as_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..200 {
            let path = dir.path().join(round.to_string());
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        create(&path).unwrap();
                        Keks::load(std::slice::from_ref(&path)).unwrap();
                    });
                }
            });
        }
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 200);
    }

    #[test]
    fn a_kek_is_created_once_and_read_only_by_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = kek_file(dir.path(), "kek");
        let written = std::fs::read(&path).unwrap();
        create(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), written);
        assert_eq!(written.len(), KEK_LEN);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&path, b"short").unwrap();
        assert!(matches!(Keks::load(&[path]), Err(KeyError::File { .. })));
        assert!(matches!(Keks::load(&[]), Err(KeyError::NoKek)));
    }
}
