//! The store's error envelope and its builders (ADR 0127 decision 15).

use std::collections::BTreeMap;

use reef_api::v1::{ErrorDetail, ErrorKind};
use reef_objects::ObjectId;
use tonic::Status;

use crate::limits::{MAX_METADATA_ENTRIES, PAGE_DEFAULT, PAGE_MAX};
use crate::names::RefKey;

/// The store's error envelope with `code`, `kind`, `reason` and `metadata`.
pub fn failure(
    code: tonic::Code,
    kind: ErrorKind,
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> Status {
    let message = message.into();
    let detail = ErrorDetail {
        kind: kind.into(),
        reason: reason.to_owned(),
        chain: vec![message.clone()],
        hint: String::new(),
        next: Vec::new(),
        metadata,
    };
    reef_api::error::status(code, message, &detail)
}

/// `REPOSITORY_NOT_FOUND`.
pub fn repository_not_found(reference: &str) -> Status {
    let reference = &reef_api::error::echo(reference);
    failure(
        tonic::Code::NotFound,
        ErrorKind::NotFound,
        reef_api::error::REPOSITORY_NOT_FOUND,
        format!("no repository \"{reference}\""),
        BTreeMap::from([("repository".to_owned(), reference.to_owned())]),
    )
}

/// Refuses a repository reference longer than any id or name, before anything
/// is made of it.
pub fn check_reference(reference: &str) -> Result<(), Status> {
    if reference.len() > crate::names::MAX_REPOSITORY_NAME_BYTES {
        return Err(repository_not_found(reference));
    }
    Ok(())
}

/// An `INVALID_ARGUMENT` with `reason` and `metadata`.
pub fn invalid_argument(
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> Status {
    failure(
        tonic::Code::InvalidArgument,
        ErrorKind::InvalidArgument,
        reason,
        message,
        metadata,
    )
}

/// A `FAILED_PRECONDITION` with `reason` and `metadata`.
pub fn conflict(
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> Status {
    failure(
        tonic::Code::FailedPrecondition,
        ErrorKind::Conflict,
        reason,
        message,
        metadata,
    )
}

/// `REF_MOVED`: the first 20 moved refs and `moved_count`.
pub fn ref_moved(moved: &[(RefKey, String)]) -> Status {
    let count = moved.len();
    let listed: Vec<String> = moved
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(|(key, target)| format!("{}={target}", key.label()))
        .collect();
    conflict(
        reef_api::error::REF_MOVED,
        "a ref is not at the commit the update expected",
        BTreeMap::from([
            ("moved".to_owned(), listed.join("\n")),
            ("moved_count".to_owned(), count.to_string()),
        ]),
    )
}

/// `OBJECTS_MISSING`: the first 20 missing and invalid ids, and `missing_count`.
pub fn objects_missing(missing: &[ObjectId], invalid: &[ObjectId]) -> Status {
    let missing_count = missing.len();
    let missing_listed: Vec<String> = missing
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(ObjectId::hex)
        .collect();
    let invalid_listed: Vec<String> = invalid
        .iter()
        .take(MAX_METADATA_ENTRIES)
        .map(ObjectId::hex)
        .collect();
    conflict(
        reef_api::error::OBJECTS_MISSING,
        "a ref's new commit is not COMPLETE",
        BTreeMap::from([
            ("missing".to_owned(), missing_listed.join("\n")),
            ("missing_count".to_owned(), missing_count.to_string()),
            ("invalid".to_owned(), invalid_listed.join("\n")),
        ]),
    )
}

/// `STORE_RESTORED`: the store is at `epoch`.
pub fn store_restored(epoch: u64) -> Status {
    conflict(
        reef_api::error::STORE_RESTORED,
        format!("the store is at epoch {epoch}"),
        BTreeMap::from([("epoch".to_owned(), epoch.to_string())]),
    )
}

/// `TOO_FAR_BEHIND`: a subscription behind `head`.
pub fn too_far_behind(head: u64) -> Status {
    conflict(
        reef_api::error::TOO_FAR_BEHIND,
        format!("the subscription is too far behind; the head is {head}"),
        BTreeMap::from([("head_sequence".to_owned(), head.to_string())]),
    )
}

/// Which subscription bound refused admission (ADR 0129 decision 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// The connection's share.
    Connection,
    /// The token's share.
    Token,
    /// The replica's limit.
    Replica,
}

impl Bound {
    /// The `bound` metadata value.
    pub fn as_str(self) -> &'static str {
        match self {
            Bound::Connection => "connection",
            Bound::Token => "token",
            Bound::Replica => "replica",
        }
    }
}

/// `TOO_MANY_SUBSCRIPTIONS`: `UNAVAILABLE`, metadata `limit` and `bound`.
pub fn too_many_subscriptions(limit: usize, bound: Bound) -> Status {
    failure(
        tonic::Code::Unavailable,
        ErrorKind::Unavailable,
        reef_api::error::TOO_MANY_SUBSCRIPTIONS,
        format!(
            "the store holds its limit of {} subscriptions ({})",
            limit,
            bound.as_str()
        ),
        BTreeMap::from([
            ("limit".to_owned(), limit.to_string()),
            ("bound".to_owned(), bound.as_str().to_owned()),
        ]),
    )
}

/// `UNAVAILABLE` with metadata `cause` and `retry_after_ms`.
pub fn unavailable_cause(cause: &str, retry_after_ms: u64) -> Status {
    failure(
        tonic::Code::Unavailable,
        ErrorKind::Unavailable,
        "",
        format!("the store is unavailable ({cause})"),
        BTreeMap::from([
            ("cause".to_owned(), cause.to_owned()),
            ("retry_after_ms".to_owned(), retry_after_ms.to_string()),
        ]),
    )
}

/// `RESOURCE_EXHAUSTED`, empty reason, metadata `limit` and `retry_after_ms`.
pub fn exhausted(limit: &str, retry_after_ms: u64) -> Status {
    failure(
        tonic::Code::ResourceExhausted,
        ErrorKind::Unavailable,
        "",
        format!("the repository is over its {limit} quota"),
        BTreeMap::from([
            ("limit".to_owned(), limit.to_owned()),
            ("retry_after_ms".to_owned(), retry_after_ms.to_string()),
        ]),
    )
}

/// `RESOURCE_EXHAUSTED` for a call over a bound on calls in flight, with
/// `limit` naming the bound and `retry_after_ms`.
pub fn busy(limit: &str, retry_after_ms: u64) -> Status {
    failure(
        tonic::Code::ResourceExhausted,
        ErrorKind::Unavailable,
        "",
        format!("the store has as many of these calls in flight as it takes ({limit})"),
        BTreeMap::from([
            ("limit".to_owned(), limit.to_owned()),
            ("retry_after_ms".to_owned(), retry_after_ms.to_string()),
        ]),
    )
}

/// `UNAVAILABLE` with metadata `retry_after_ms`.
pub fn unavailable(retry_after_ms: u64) -> Status {
    failure(
        tonic::Code::Unavailable,
        ErrorKind::Unavailable,
        "",
        "the store is temporarily unavailable",
        BTreeMap::from([("retry_after_ms".to_owned(), retry_after_ms.to_string())]),
    )
}

/// `INVALID_PAGE_TOKEN`.
pub fn invalid_page_token() -> Status {
    invalid_argument(
        reef_api::error::INVALID_PAGE_TOKEN,
        "the page token is not one this store issued for this request",
        BTreeMap::new(),
    )
}

/// `INVALID_RESUME_TOKEN`.
pub fn invalid_resume_token() -> Status {
    invalid_argument(
        reef_api::error::INVALID_RESUME_TOKEN,
        "the resume token is not one this store issued for this request",
        BTreeMap::new(),
    )
}

/// The requested page size: 0 means 100, more than 1,000 means 1,000.
pub fn page_size(page_size: i32) -> Result<usize, Status> {
    if page_size < 0 {
        return Err(invalid_argument(
            "",
            "page_size is negative",
            BTreeMap::new(),
        ));
    }
    Ok(match page_size {
        0 => PAGE_DEFAULT,
        n => usize::try_from(n).unwrap_or(PAGE_MAX).min(PAGE_MAX),
    })
}
