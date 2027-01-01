//! Why a call to a store failed. Every string that came from the store is
//! made safe to show first, and none of these can hold the token.

use std::collections::BTreeMap;
use std::fmt;

use reef_client::remote::TlsFailure;
use reef_error::{Classify, ErrorKind};
use reef_objects::ObjectId;
use reef_store_core::names::parse_object_id;
use tonic::{Code, Status};

use crate::position::Position;
use crate::retry::{refused_certificate, retryable, transport, unanchored_limit};

/// An error from a [`crate::PositionBook`].
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The longest piece of store-supplied text kept, in bytes.
const MAX_TEXT: usize = 500;
/// The most metadata entries kept from one refusal.
const MAX_ENTRIES: usize = 16;

/// Makes text from a store safe to show: no control or direction-changing
/// characters, no copy of the token, and no more than [`MAX_TEXT`] bytes.
#[derive(Clone, Copy)]
pub(crate) struct Scrub<'a> {
    pub(crate) token: &'a str,
}

impl Scrub<'_> {
    pub(crate) fn text(self, text: &str) -> String {
        let printable: String = text
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            })
            .collect();
        // Redacted after the filter, which could otherwise join the halves
        // of a token split by a control character, and before the cut, which
        // could otherwise keep a prefix of it.
        let mut clean = printable.replace(self.token, "[token]");
        if clean.len() > MAX_TEXT {
            let mut end = MAX_TEXT;
            while !clean.is_char_boundary(end) {
                end -= 1;
            }
            clean.truncate(end);
        }
        clean
    }
}

/// What a store answered instead of a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The gRPC status code.
    pub code: Code,
    /// The store's reason, such as `REPOSITORY_NOT_FOUND`; empty when none.
    pub reason: String,
    /// The store's message.
    pub message: String,
    /// The store's metadata, such as the `limit` of a quota.
    pub metadata: BTreeMap<String, String>,
}

impl Refusal {
    fn new(status: &Status, scrub: Scrub<'_>) -> Refusal {
        let detail = reef_api::error::detail(status).unwrap_or_default();
        Refusal {
            code: status.code(),
            reason: scrub.text(&detail.reason),
            message: scrub.text(status.message()),
            metadata: detail
                .metadata
                .iter()
                .take(MAX_ENTRIES)
                .map(|(key, value)| (scrub.text(key), scrub.text(value)))
                .collect(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if !self.reason.is_empty() {
            write!(f, " [{}]", self.reason)?;
        }
        if let Some(limit) = self.metadata.get("limit") {
            write!(f, " (limit {limit})")?;
        }
        Ok(())
    }
}

/// Why a call to a store failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SyncError {
    /// The token was given for another URL or pin. Nothing was sent.
    #[error("the store token was not given for {url} with this pin; nothing was sent")]
    TokenNotForStore {
        /// The URL asked for.
        url: String,
    },
    /// The token is empty or cannot be sent in a header.
    #[error("the store token is empty or not printable ASCII")]
    InvalidToken,
    /// The store's certificate was refused. Nothing was sent to it.
    #[error("{url}: {reason}")]
    Tls {
        /// The store's URL.
        url: String,
        /// Why the certificate was refused.
        reason: String,
    },
    /// The store could not be reached.
    #[error("cannot connect to the store at {url}")]
    Connect {
        /// The store's URL.
        url: String,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The store refused the request.
    #[error("the store refused: {0}")]
    Refused(Box<Refusal>),
    /// The store stayed unavailable for the whole retry budget.
    #[error("the store did not answer in time: {0}")]
    Unavailable(Box<Refusal>),
    /// A ref is not where the update expected it.
    #[error("a ref moved: {moved}")]
    RefMoved {
        /// The refs, and where the store has them when it said so.
        moved: String,
    },
    /// An update's new commit is not complete in the store.
    #[error("the store lacks {missing_count} objects of a new commit")]
    ObjectsMissing {
        /// The first missing ids.
        missing: Vec<ObjectId>,
        /// The first ids of objects of the wrong kind or size.
        invalid: Vec<ObjectId>,
        /// How many ids are missing.
        missing_count: u64,
    },
    /// The repository holds too many objects that no ref reaches.
    #[error("the store's {limit} quota is full")]
    UnanchoredQuota {
        /// The quota's name.
        limit: String,
    },
    /// One attestation was refused, and with it its whole batch. Batches
    /// sent before it were stored.
    #[error("the store refused attestation {row}: {why}")]
    AttestationRefused {
        /// Its index among the caller's rows.
        row: usize,
        /// The refusal's `why`: `certificate_held`, `witnesses`, `change_ids`, `signature`
        /// and the others ADR 0127 names. Empty when the store gave none.
        code: String,
        /// The index of the witness refused, among the row's, when the refusal names one.
        witness: Option<usize>,
        /// The store's message.
        why: String,
    },
    /// The store took attestations and left out change ids sent with them: it
    /// is older than store revision 4, which reads them. What it stored stays;
    /// sending the same rows to a newer store adds the links.
    #[error(
        "the store is too old: it left out the change ids of attestations, which takes store revision 4"
    )]
    StoreTooOld,
    /// The store is at a newer epoch: it was restored from a backup.
    #[error("the store was restored from a backup (it is at epoch {epoch})")]
    StoreRestored {
        /// The store's epoch.
        epoch: u64,
    },
    /// The store answered with less than it had already shown.
    #[error(
        "the store went back: it showed epoch {} sequence {}, then epoch {} sequence {}",
        saved.epoch, saved.sequence, got.epoch, got.sequence
    )]
    StoreRolledBack {
        /// The position saved when the request was sent.
        saved: Position,
        /// The position answered.
        got: Position,
    },
    /// Whether the store applied the ref updates is not known.
    #[error("whether the store applied the ref updates is unknown")]
    OutcomeUnknown {
        /// Why it could not be learned.
        #[source]
        cause: Box<SyncError>,
    },
    /// The store applied the ref updates, but the position of its answer
    /// could not be saved.
    #[error("the store applied the ref updates, but its position could not be saved")]
    UnsavedUpdate {
        /// The operation that applied them; `None` when nothing needed
        /// changing.
        operation: Option<Box<reef_api::store::v1::StoreOperation>>,
        /// Why it could not be saved.
        #[source]
        source: BoxError,
    },
    /// Calls kept succeeding without getting any further.
    #[error("the store made no progress: {0}")]
    NoProgress(String),
    /// The store answered with something the protocol does not allow.
    #[error("the store broke the protocol: {0}")]
    Protocol(String),
    /// The store answered with another repository than the one asked for.
    #[error("the store answered for repository {got:?}, not {expected:?}")]
    WrongRepository {
        /// The repository asked for.
        expected: String,
        /// The repository answered.
        got: String,
    },
    /// The caller asked for something no store accepts. Nothing was sent.
    #[error("{0}")]
    Invalid(String),
    /// The saved position could not be read or written.
    #[error("cannot read or save the store position")]
    Positions(#[source] BoxError),
}

impl SyncError {
    /// What `status`, a final answer, means.
    pub(crate) fn from_status(status: &Status, scrub: Scrub<'_>) -> SyncError {
        if let Some(refused) = refused_certificate(status) {
            return SyncError::tls(refused.url.clone(), &refused.failure, scrub);
        }
        if transport(status) {
            let mut refusal = Refusal::new(status, scrub);
            refusal.code = Code::Unavailable;
            return SyncError::Unavailable(Box::new(refusal));
        }
        if let Some(limit) = unanchored_limit(status) {
            return SyncError::UnanchoredQuota {
                limit: scrub.text(&limit),
            };
        }
        let mut detail = reef_api::error::detail(status).unwrap_or_default();
        match detail.reason.as_str() {
            reef_api::error::REF_MOVED => SyncError::RefMoved {
                moved: detail
                    .metadata
                    .remove("moved")
                    .unwrap_or_default()
                    .lines()
                    .map(|line| scrub.text(line))
                    .collect::<Vec<_>>()
                    .join(", "),
            },
            reef_api::error::OBJECTS_MISSING => {
                let ids = |key: &str| {
                    detail
                        .metadata
                        .get(key)
                        .map(String::as_str)
                        .unwrap_or_default()
                        .lines()
                        .map(parse_object_id)
                        .collect::<Option<Vec<_>>>()
                };
                let count = detail
                    .metadata
                    .get("missing_count")
                    .and_then(|count| count.parse().ok());
                match (ids("missing"), ids("invalid"), count) {
                    (Some(missing), Some(invalid), Some(missing_count)) => {
                        SyncError::ObjectsMissing {
                            missing,
                            invalid,
                            missing_count,
                        }
                    }
                    _ => SyncError::Protocol("OBJECTS_MISSING does not list object ids".to_owned()),
                }
            }
            reef_api::error::STORE_RESTORED => {
                match detail.metadata.get("epoch").and_then(|e| e.parse().ok()) {
                    Some(epoch) => SyncError::StoreRestored { epoch },
                    None => SyncError::Protocol("STORE_RESTORED names no epoch".to_owned()),
                }
            }
            _ if retryable(status) => SyncError::Unavailable(Box::new(Refusal::new(status, scrub))),
            _ => SyncError::Refused(Box::new(Refusal::new(status, scrub))),
        }
    }

    pub(crate) fn tls(url: String, failure: &TlsFailure, scrub: Scrub<'_>) -> SyncError {
        let reason = match failure {
            TlsFailure::PinMismatch {
                expected,
                presented,
            } => format!("the store presented {presented}, not the pinned {expected}"),
            TlsFailure::Untrusted { presented, reason } => {
                format!("the store's certificate ({presented}) is not trusted: {reason}")
            }
            TlsFailure::Handshake { reason } => format!("the TLS handshake failed: {reason}"),
            _ => "the TLS handshake failed".to_owned(),
        };
        SyncError::Tls {
            url,
            reason: scrub.text(&reason),
        }
    }
}

impl Classify for SyncError {
    fn kind(&self) -> ErrorKind {
        match self {
            SyncError::TokenNotForStore { .. }
            | SyncError::InvalidToken
            | SyncError::Invalid(_)
            | SyncError::AttestationRefused { .. } => ErrorKind::InvalidArgument,
            SyncError::Tls { .. } => ErrorKind::PermissionDenied,
            SyncError::Connect { .. }
            | SyncError::Unavailable(_)
            | SyncError::UnanchoredQuota { .. }
            | SyncError::OutcomeUnknown { .. }
            | SyncError::NoProgress(_) => ErrorKind::Unavailable,
            SyncError::StoreTooOld => ErrorKind::Unsupported,
            SyncError::Refused(refusal) => match refusal.code {
                Code::NotFound => ErrorKind::NotFound,
                Code::AlreadyExists => ErrorKind::AlreadyExists,
                Code::InvalidArgument => ErrorKind::InvalidArgument,
                Code::PermissionDenied | Code::Unauthenticated => ErrorKind::PermissionDenied,
                Code::FailedPrecondition | Code::Aborted => ErrorKind::Conflict,
                Code::Unimplemented => ErrorKind::Unsupported,
                _ => ErrorKind::Internal,
            },
            SyncError::RefMoved { .. }
            | SyncError::ObjectsMissing { .. }
            | SyncError::StoreRestored { .. }
            | SyncError::StoreRolledBack { .. }
            | SyncError::WrongRepository { .. } => ErrorKind::Conflict,
            SyncError::Protocol(_) => ErrorKind::Internal,
            SyncError::Positions(_) | SyncError::UnsavedUpdate { .. } => ErrorKind::Io,
        }
    }
}
