//! The limits the protocol states (docs/store-protocol.md "Limits" and the
//! comments in `crates/reef-api/proto/reef/store/v1/`).
//!
//! The suite states them here rather than reading `MemoryStore`'s constants,
//! so a store that reports or enforces another limit fails against the
//! protocol rather than against itself.

/// The store protocol revision this suite speaks: `STORE_REVISION`.
pub(crate) const STORE_REVISION: u32 = 3;
/// The object format every store accepts.
pub(crate) const OBJECT_FORMAT: u32 = 1;
/// tonic's default message limit, which neither side changes: 4 MiB.
pub(crate) const MAX_MESSAGE_BYTES: usize = 4 << 20;
/// The most object or attestation bytes in one request or frame: 3 MiB.
pub(crate) const MAX_BATCH_BYTES: usize = 3 << 20;
/// The largest object encoding: 16 MiB.
pub(crate) const MAX_OBJECT_BYTES: usize = 16 << 20;
/// The largest part, and the largest object sent whole: 1 MiB.
pub(crate) const MAX_PART_BYTES: usize = 1 << 20;
/// The most ids one `CheckObjects`, `ConfirmObjects` or `FetchObjects` request
/// may name.
pub(crate) const MAX_CHECK_IDS: usize = 10_000;
/// The most `objects` and `parts` together in one `PutObjects` call.
pub(crate) const MAX_BATCH_ENTRIES: usize = 4096;
/// The most attestations in one `PutAttestations` call.
pub(crate) const MAX_ATTESTATIONS: usize = 50;
/// The most witnesses a store keeps per attestation.
pub(crate) const MAX_WITNESSES: usize = 16;
/// The most witnesses a response carries per attestation.
pub(crate) const MAX_RESPONSE_WITNESSES: usize = 4;
/// The most change ids one attestation holds.
pub(crate) const MAX_CHANGE_IDS: usize = 64;
/// The largest attestation envelope, in its canonical form.
pub(crate) const MAX_ENVELOPE_BYTES: usize = 64 * 1024;
/// The most entries `REF_MOVED` and `OBJECTS_MISSING` metadata carry.
pub(crate) const MAX_METADATA_ENTRIES: usize = 20;
/// The most operations behind a subscription may be.
pub(crate) const MAX_BEHIND: u64 = 10_000;
/// How long an object reported present or accepted is kept, at least.
pub(crate) const RETAIN_MS: i64 = 24 * 60 * 60 * 1000;
