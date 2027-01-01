//! Segments: the bucket objects that hold verified encodings (ADR 0129
//! decision 5). Everything in the bucket that a row refers to is named by
//! [`segment_key`] from a `segments` row.

use reef_store_core::names::{RepoId, hex_of};
use ring::rand::{SecureRandom as _, SystemRandom};

use crate::bucket::{BucketError, Key};

/// A segment's id: 128 random bits, so that no key is written twice and a
/// collected one is never made again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SegmentId(pub(crate) [u8; 16]);

impl SegmentId {
    pub(crate) fn random() -> Option<Self> {
        let mut bytes = [0_u8; 16];
        SystemRandom::new().fill(&mut bytes).ok()?;
        Some(Self(bytes))
    }
}

/// `{prefix}r/{repo_id}/s/{segment_id}`.
pub(crate) fn segment_key(
    prefix: &str,
    repo: RepoId,
    segment: SegmentId,
) -> Result<Key, BucketError> {
    Key::new(format!("{prefix}r/{repo}/s/{}", hex_of(&segment.0)))
        .ok_or_else(|| BucketError::Setup("a segment key cannot be named".to_owned()))
}
