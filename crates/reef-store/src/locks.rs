//! The store-wide advisory locks, in the two-key space
//! `(LOCK_SPACE, n)` (ADR 0129 decision 3). The one-key space holds only
//! repository ids.

/// `"REEF"`.
pub(crate) const LOCK_SPACE: i32 = 0x5245_4546;
/// Held for each migration's transaction.
pub(crate) const MIGRATION_LOCK: i32 = 1;
/// Held for the transaction that writes the first signing key.
pub(crate) const FIRST_START_LOCK: i32 = 2;
/// Held by the replica that advances the ownership generation, and by
/// `init`, on a session of its own.
pub(crate) const OWNERSHIP_LOCK: i32 = 3;
