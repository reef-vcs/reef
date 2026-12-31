//! [`StartError`]: why a store cannot start, or a command cannot run.

use reef_error::{Classify, ErrorKind};

use crate::bucket::{BucketError, ProbeError};
use crate::config::ConfigError;
use crate::db::{DbError, migrate};
use crate::kept::Unnoted;
use crate::keys::KeyError;
use crate::tls::TlsError;

/// Why the store cannot start, or a command cannot run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    /// The configuration is refused.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The KEKs or the signing key cannot be used.
    #[error(transparent)]
    Keys(#[from] KeyError),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The schema cannot be brought up to date.
    #[error(transparent)]
    Migrate(#[from] migrate::MigrateError),
    /// The bucket failed.
    #[error(transparent)]
    Bucket(#[from] BucketError),
    /// The bucket lacks something the store's safety rests on.
    #[error(transparent)]
    Probe(#[from] ProbeError),
    /// `key rotate` cannot open the key it would retire, so nothing shows that
    /// the KEKs here are the replicas'.
    #[error(
        "the current signing key cannot be opened here: {0}. Name the KEK the replicas hold in \
         signing.kek_files, or, if that KEK is lost, rotate with --lost-kek"
    )]
    CurrentKeyUnopened(#[source] KeyError),
    /// `key rewrap` moved what it could open.
    #[error("resealed {moved} signing keys, and left these retired ones as they were: {keys}")]
    RetiredKeysLeft {
        /// How many were resealed.
        moved: usize,
        /// Each key left, with why it cannot be opened.
        keys: String,
    },
    /// The database holds no store, or `init` did not finish.
    #[error("the database holds no store: run `reef-store init`")]
    NotInitialized,
    /// A replica found no signing key to serve with. Only `init` makes the
    /// first one.
    #[error(
        "the database holds no signing key. Check first that database.url names this store's own \
         database: a wrong or restored one can lack it. If it is the right one and `reef-store \
         init` did not finish there, run it again"
    )]
    NoSigningKey,
    /// No listed KEK is the one the current signing key is sealed under.
    #[error(
        "the signing key cannot be opened: {0}. Name that KEK in signing.kek_files, or, if it is \
         lost for good, run `reef-store key rotate --lost-kek`"
    )]
    KekMissing(#[source] KeyError),
    /// The listener may not be put where the configuration says.
    #[error("listen.address: {0}")]
    Listen(String),
    /// A listener could not be opened.
    #[error("cannot listen on {address}: {source}")]
    Bind {
        /// `listen.address`.
        address: String,
        /// Why.
        #[source]
        source: std::io::Error,
    },
    /// The listener's certificate or key cannot be used.
    #[error(transparent)]
    Tls(#[from] TlsError),
    /// A `token` command was given a value it cannot take.
    #[error("{0}")]
    Token(String),
    /// `token revoke` named no token.
    #[error("there is no token {0}")]
    NoSuchToken(String),
    /// The signals a server stops for could not be listened for.
    #[error("cannot listen for signals: {source}")]
    Signal {
        /// Why.
        #[source]
        source: std::io::Error,
    },
    /// `pin` before any replica has served.
    #[error("the store has no TLS identity yet: `reef-store serve` makes one at its first start")]
    NoIdentity,
    /// The record names this database under another `ownership.instance`.
    #[error(
        "the ownership record names this database as instance {recorded:?} (system identifier \
         {system_identifier}, database oid {database_oid}), and this configuration as \
         {configured:?}. If this is the database the record means, set ownership.instance = \
         {recorded:?}; a copy of it must not write this bucket"
    )]
    OtherInstance {
        /// The record's `instance`.
        recorded: String,
        /// This configuration's.
        configured: String,
        /// The record's and this database's.
        system_identifier: u64,
        /// The record's and this database's.
        database_oid: u32,
    },
    /// The record calls its bucket by another name than the configuration
    /// does.
    #[error(
        "the ownership record says the store's files are at {recorded:?}, and this configuration \
         reaches them as {configured:?}. If both name one bucket, set bucket.instance = \
         {recorded:?}. If this is a copy of the files, do not serve from it: the store's own \
         database would write the copy, and the files it was made from would lack what the \
         database names"
    )]
    OtherHome {
        /// The record's `home`.
        recorded: String,
        /// This configuration's `bucket.instance`, or its default.
        configured: String,
    },
    /// A command did its work in the database and left no note of it in the
    /// bucket.
    #[error(
        "{done}, but no note of it is in the bucket, so restoring the database to before now \
         would undo it: {why}. {then}"
    )]
    Unnoted {
        /// What the command did.
        done: String,
        /// Why there is no note.
        #[source]
        why: Unnoted,
        /// What gets the note written.
        then: String,
    },
    /// The bucket prefix belongs to another store.
    #[error("the bucket prefix holds another store's ownership record: {0}")]
    OtherStore(String),
    /// `init` has nothing left to do.
    #[error("already initialized")]
    AlreadyInitialized,
    /// The ownership record or the epoch marker is not as `init` left it.
    #[error("{0}")]
    Record(String),
    /// Another process holds the ownership lock.
    #[error("another process holds the store's ownership lock: stop the replicas first")]
    Locked,
}

impl StartError {
    /// The exit code: 2 for what the operator has to change in the
    /// configuration, the keys or the bucket, else 1.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Config(_)
            | Self::Keys(_)
            | Self::NoSigningKey
            | Self::KekMissing(_)
            | Self::Listen(_)
            | Self::Token(_)
            | Self::Migrate(migrate::MigrateError::Missing(_))
            | Self::CurrentKeyUnopened(_)
            | Self::RetiredKeysLeft { .. }
            | Self::OtherInstance { .. }
            | Self::OtherHome { .. }
            | Self::OtherStore(_)
            | Self::Probe(
                ProbeError::NoConditionalWrites | ProbeError::StaleRead | ProbeError::StaleListing,
            )
            | Self::Db(DbError::Setup(_))
            | Self::Bucket(BucketError::Setup(_)) => 2,
            Self::Tls(error) if error.is_the_operators() => 2,
            _ => 1,
        }
    }
}

impl Classify for StartError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Config(error) => error.kind(),
            Self::Keys(error) | Self::CurrentKeyUnopened(error) | Self::KekMissing(error) => {
                error.kind()
            }
            Self::RetiredKeysLeft { .. }
            | Self::OtherInstance { .. }
            | Self::OtherHome { .. }
            | Self::Listen(_)
            | Self::Token(_) => ErrorKind::InvalidArgument,
            Self::Db(error) => error.kind(),
            Self::Migrate(error) => error.kind(),
            Self::Bucket(error) => error.kind(),
            Self::Probe(error) => error.kind(),
            Self::Unnoted { why, .. } => why.kind(),
            Self::NotInitialized | Self::NoSigningKey | Self::Record(_) | Self::Locked => {
                ErrorKind::Conflict
            }
            Self::Bind { .. } | Self::Signal { .. } => ErrorKind::Unavailable,
            Self::NoSuchToken(_) | Self::NoIdentity => ErrorKind::NotFound,
            Self::Tls(error) => error.kind(),
            Self::OtherStore(_) | Self::AlreadyInitialized => ErrorKind::AlreadyExists,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LoopEnded;

    /// 2 for what the operator has to change in the configuration, the keys
    /// or the bucket, else 1.
    #[test]
    fn start_errors_map_to_exit_codes() {
        let io = || std::io::Error::other("refused");
        let key = || KeyError::Unknown("0123456789abcdef".to_owned());
        for (error, code) in [
            (
                StartError::Config(ConfigError::Invalid {
                    key: "ops.address",
                    problem: "no".to_owned(),
                }),
                2,
            ),
            (StartError::Keys(KeyError::NoKek), 2),
            (StartError::KekMissing(key()), 2),
            (StartError::NoSigningKey, 2),
            (StartError::Listen("off loopback".to_owned()), 2),
            (StartError::OtherStore("another".to_owned()), 2),
            (
                StartError::OtherHome {
                    recorded: "a".to_owned(),
                    configured: "b".to_owned(),
                },
                2,
            ),
            (StartError::Probe(ProbeError::NoConditionalWrites), 2),
            (StartError::Tls(TlsError::Unopenable(key())), 2),
            (
                StartError::Tls(TlsError::Damaged("not a key".to_owned())),
                1,
            ),
            (StartError::Migrate(migrate::MigrateError::Newer(99)), 1),
            (
                StartError::Db(DbError::Unreachable("no route".to_owned())),
                1,
            ),
            (
                StartError::Bind {
                    address: "127.0.0.1:7470".to_owned(),
                    source: io(),
                },
                1,
            ),
        ] {
            assert_eq!(error.exit_code(), code, "{error}");
        }
        assert_eq!(LoopEnded("it returned".to_owned()).exit_code(), 1);
    }
}
