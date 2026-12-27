//! The store log: chains, subscription checks and frame packing (ADR 0127
//! decisions 10 and 13; ADR 0129 decision 8).

use std::sync::Arc;

use reef_api::store::v1;
use tonic::Status;

use crate::limits::{FRAME_BYTES, MAX_BEHIND};

/// The previous chain before a repository's first operation.
pub const CHAIN_START: [u8; 32] = [0; 32];

/// The next chain: `blake3(previous ‖ the operation's encoding without its
/// id)`. The operation's `id` is its chain's hex.
pub fn op_chain(_previous: &[u8; 32], _op_without_id: &v1::StoreOperation) -> [u8; 32] {
    todo!()
}

/// Whether `op` touches a ref in `change_ids` or `bookmarks` (both empty:
/// everything).
pub fn op_matches(_op: &v1::StoreOperation, _change_ids: &[String], _bookmarks: &[String]) -> bool {
    todo!()
}

/// How many encoded bytes `op` costs in a subscription frame.
pub fn op_weight(_op: &v1::StoreOperation) -> usize {
    todo!()
}

/// Where a newly admitted subscription starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start {
    /// The sequence the subscription starts after.
    pub cursor: u64,
    /// The epoch the subscription accepted.
    pub epoch: u64,
}

/// The checks before admission, in ADR 0127 decision 13's order.
pub fn subscribe_start(
    _request: &v1::SubscribeStoreOperationsRequest,
    _epoch: u64,
    _head: u64,
) -> Result<Start, Status> {
    todo!()
}

/// The checks before every live frame: the epoch read with the rows, and the
/// distance behind the head.
pub fn check_live(
    _subscribed_epoch: u64,
    _read_epoch: u64,
    _head: u64,
    _cursor: u64,
) -> Result<(), Status> {
    todo!()
}

/// Packs operations into subscription frames of at most 1,000 operations and
/// 1 MiB (ADR 0127 decision 13).
pub struct LogFramer {
    _private: (),
}

impl LogFramer {
    /// A framer for frames with `live` set, applying `change_ids` and
    /// `bookmarks` filters.
    pub fn new(
        _change_ids: Vec<String>,
        _bookmarks: Vec<String>,
        _live: bool,
    ) -> LogFramer {
        todo!()
    }

    /// Sets the `attestation_sequence` and `epoch` frames from `push` carry.
    pub fn set_meta(&mut self, _attestation_sequence: u64, _epoch: u64) {
        todo!()
    }

    /// Appends one operation; returns a frame it completed, if any.
    pub fn push(&mut self, _op: Arc<v1::StoreOperation>) -> Option<v1::SubscribeStoreOperationsResponse> {
        todo!()
    }

    /// Finishes the current frame with `head` and the given metadata.
    pub fn flush(
        &mut self,
        _head: u64,
        _attestation_sequence: u64,
        _epoch: u64,
    ) -> Option<v1::SubscribeStoreOperationsResponse> {
        todo!()
    }
}

// Silence unused imports in the skeleton; the implementation uses them.
#[allow(dead_code, reason = "skeleton before the implementation")]
fn _uses() {
    let _ = FRAME_BYTES + MAX_BEHIND as usize;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reef_api::store::v1;

    use super::*;
    use crate::limits::{FRAME_BYTES, FRAME_OPERATIONS};

    fn op(sequence: u64, description: String) -> v1::StoreOperation {
        v1::StoreOperation {
            id: String::new(),
            repository_id: "0000000000000001".to_owned(),
            sequence,
            kind: v1::StoreOperationKind::Refs.into(),
            recorded_at: None,
            description,
            identity_id: String::new(),
            token_id: "t".to_owned(),
            agent: String::new(),
            ref_changes: Vec::new(),
            attributes: std::collections::BTreeMap::new(),
        }
    }

    fn detail(status: &Status) -> reef_api::v1::ErrorDetail {
        reef_api::error::detail(status).expect("ErrorDetail")
    }

    #[test]
    fn frames_cut_at_1000_operations_and_1_mib() {
        // 1,001 small operations: 1,000 in the first frame, 1 in the flush.
        let mut framer = LogFramer::new(Vec::new(), Vec::new(), false);
        framer.set_meta(0, 1);
        let mut frames = Vec::new();
        for sequence in 1..=1001u64 {
            if let Some(frame) = framer.push(Arc::new(op(sequence, String::new()))) {
                frames.push(frame);
            }
        }
        if let Some(frame) = framer.flush(1001, 0, 1) {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].operations.len(), FRAME_OPERATIONS);
        assert_eq!(frames[0].head_sequence, 1000);
        assert_eq!(frames[1].operations.len(), 1);
        assert_eq!(frames[1].head_sequence, 1001);

        // 1 MiB of operations: none of the small operations crosses the byte cap.
        let mut framer = LogFramer::new(Vec::new(), Vec::new(), true);
        let mut frames = Vec::new();
        let description = "x".repeat(100_000);
        for sequence in 1..=25u64 {
            if let Some(frame) = framer.push(Arc::new(op(sequence, description.clone()))) {
                frames.push(frame);
            }
        }
        if let Some(frame) = framer.flush(25, 0, 1) {
            frames.push(frame);
        }
        assert!(frames.len() >= 3);
        let mut total = 0usize;
        for frame in &frames {
            assert!(frame.live);
            let weight: usize = frame.operations.iter().map(op_weight).sum();
            assert!(weight <= FRAME_BYTES, "a frame caried {weight} bytes");
            assert!(frame.operations.len() <= FRAME_OPERATIONS);
            total += frame.operations.len();
        }
        assert_eq!(total, 25);
    }

    #[test]
    fn check_live_refuses_more_than_10000_behind() {
        assert!(check_live(1, 1, 10_000, 0).is_ok());
        assert!(check_live(1, 1, 10_001, 0).is_err());
        let status = check_live(1, 1, 10_001, 0).expect_err("behind");
        let found = detail(&status);
        assert_eq!(found.reason, reef_api::error::TOO_FAR_BEHIND);
        assert_eq!(found.metadata.get("head_sequence").map(String::as_str), Some("10001"));

        // subscribe_start applies the same bound and the epoch rule.
        let request = v1::SubscribeStoreOperationsRequest {
            repository: "r".to_owned(),
            after_sequence: Some(0),
            change_ids: Vec::new(),
            bookmarks: Vec::new(),
            epoch: Some(1),
        };
        let start = subscribe_start(&request, 1, 10_000).expect("starts");
        assert_eq!(start, Start { cursor: 0, epoch: 1 });
        let status = subscribe_start(&request, 1, 10_001).expect_err("behind");
        assert_eq!(detail(&status).reason, reef_api::error::TOO_FAR_BEHIND);
        let bare_epoch = v1::SubscribeStoreOperationsRequest {
            repository: "r".to_owned(),
            after_sequence: None,
            change_ids: Vec::new(),
            bookmarks: Vec::new(),
            epoch: Some(1),
        };
        let status = subscribe_start(&bare_epoch, 1, 5).expect_err("epoch without after_sequence");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn check_live_refuses_another_epoch() {
        let status = check_live(1, 2, 5, 5).expect_err("restored");
        let found = detail(&status);
        assert_eq!(found.reason, reef_api::error::STORE_RESTORED);
        assert_eq!(found.metadata.get("epoch").map(String::as_str), Some("2"));
        assert!(check_live(1, 1, 5, 5).is_ok());

        let request = v1::SubscribeStoreOperationsRequest {
            repository: "r".to_owned(),
            after_sequence: Some(0),
            change_ids: Vec::new(),
            bookmarks: Vec::new(),
            epoch: Some(1),
        };
        let status = subscribe_start(&request, 2, 5).expect_err("restored");
        assert_eq!(detail(&status).reason, reef_api::error::STORE_RESTORED);
    }

    #[test]
    fn op_ids_are_chains_and_differ_across_histories() {
        let base = op(1, "first".to_owned());
        let chain = op_chain(&CHAIN_START, &base);
        assert_eq!(chain, op_chain(&CHAIN_START, &base));
        // The id field is not part of the chain's input.
        let mut with_id = base.clone();
        with_id.id = "f".repeat(64);
        assert_eq!(chain, op_chain(&CHAIN_START, &with_id));
        // Another history (previous chain, repository or content) differs.
        let mut other_repo = base.clone();
        other_repo.repository_id = "0000000000000002".to_owned();
        assert_ne!(chain, op_chain(&CHAIN_START, &other_repo));
        let other_previous = op_chain(&CHAIN_START, &other_repo);
        assert_ne!(
            op_chain(&other_previous, &base),
            op_chain(&CHAIN_START, &base)
        );
        let second = op(2, "second".to_owned());
        let chain_two = op_chain(&chain, &second);
        assert_ne!(chain, chain_two);
        assert_ne!(op_chain(&CHAIN_START, &base), op_chain(&CHAIN_START, &op(1, "other".to_owned())));
        let hex = crate::names::hex_of(&chain);
        assert_eq!(hex.len(), 64);
        assert!(crate::names::is_lower_hex(&hex, 64));
    }
}
