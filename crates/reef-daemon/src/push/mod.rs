//! Web Push for a paired phone (R3.40, ADR 0119).

pub(crate) mod crypto;
pub(crate) mod message;

use std::io;
use std::path::PathBuf;

use crate::db::DbError;

/// A push subscription's or sender's failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PushError {
    /// The VAPID key file does not parse or sign.
    #[error("the VAPID key at {} {problem}", path.display())]
    Key {
        /// `<state>/remote/push.pem`, or the directory.
        path: PathBuf,
        /// What is wrong.
        problem: String,
    },
    /// The VAPID key file could not be read or written.
    #[error("cannot read or write the VAPID key at {}", path.display())]
    KeyIo {
        /// The file.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// The random source failed.
    #[error("the random source failed")]
    Random,
    /// The phone's keys cannot make a shared secret.
    #[error("the subscription's keys are not usable")]
    Keys,
    /// The message does not fit the padding.
    #[error("a push message of {length} bytes is over the {limit}-byte plaintext")]
    MessageTooLong {
        /// The plaintext's length.
        length: usize,
        /// The bound.
        limit: usize,
    },
    /// The push service gave no answer.
    #[error("the push service gave no answer: {problem}")]
    Send {
        /// The reason, without an address.
        problem: String,
    },
    /// A subscription row's query failed.
    #[error(transparent)]
    Db(#[from] DbError),
}
