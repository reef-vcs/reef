//! The protocol's limits (ADR 0127 decisions 7, 8, 11 and 13).

/// The largest object encoding, 16 MiB (ADR 0128 decision 2).
pub const MAX_OBJECT: usize = 16 << 20;
/// The largest part, and the largest object sent whole, 1 MiB.
pub const MAX_PART: usize = 1 << 20;
/// The most object or attestation bytes in one request or frame, 3 MiB.
pub const MAX_BATCH_BYTES: usize = 3 << 20;
/// The most entries of `PutObjects`' `objects` and `parts` together.
pub const MAX_BATCH_ENTRIES: usize = 4096;
/// The most ids one `CheckObjects` or `FetchObjects` request may name.
pub const MAX_CHECK_IDS: usize = 10_000;
/// The most `FetchCommits` wants or haves.
pub const MAX_COMMIT_IDS: usize = 1024;
/// The most parents of a commit a store takes. The object format allows more:
/// the limit is the store's, so that no commit is too heavy to plan with.
pub const MAX_COMMIT_PARENTS: usize = 1024;
/// The most tree terms of a commit a store takes, for the same reason. A
/// commit has an odd count of them.
pub const MAX_COMMIT_TREES: usize = 2047;
/// The most `FetchObjects` haves.
pub const MAX_HAVE_IDS: usize = 16;
/// The most attestations in one `PutAttestations` call.
pub const MAX_ATTESTATIONS: usize = 50;
/// The most witnesses a store keeps per attestation.
pub const MAX_WITNESSES: usize = 16;
/// The most witnesses a response carries per attestation.
pub const MAX_RESPONSE_WITNESSES: usize = 4;
/// The most change ids one attestation holds.
pub const MAX_CHANGE_IDS: usize = 64;
/// The most updates one `UpdateRefs` call may carry.
pub const MAX_REF_UPDATES: usize = 1000;
/// The most entries `REF_MOVED` and `OBJECTS_MISSING` metadata carry.
pub const MAX_METADATA_ENTRIES: usize = 20;
/// The longest `UpdateRefs` description, in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 1024;
/// The longest `reef-agent` value, in bytes.
pub const MAX_AGENT_BYTES: usize = 256;
/// The floor of `retained_until`: how long an accepted object is kept, at least.
pub const RETAIN_FLOOR_MS: i64 = 86_400_000;
/// How often an idle subscription sends an empty keepalive frame.
pub const KEEPALIVE_MS: i64 = 15_000;
/// How many operations behind a subscription may be.
pub const MAX_BEHIND: u64 = 10_000;
/// The default page size.
pub const PAGE_DEFAULT: usize = 100;
/// The largest page size.
pub const PAGE_MAX: usize = 1000;
/// The most operations one subscription frame carries.
pub const FRAME_OPERATIONS: usize = 1000;
/// The most operation bytes one subscription frame carries, 1 MiB.
pub const FRAME_BYTES: usize = 1 << 20;
