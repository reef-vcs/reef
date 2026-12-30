//! The store log: chains, subscription checks and frame packing (ADR 0127
//! decisions 10 and 13; ADR 0129 decision 8).

use std::sync::Arc;

use reef_api::store::v1;
use tonic::Status;

use crate::limits::{FRAME_BYTES, FRAME_OPERATIONS, MAX_BEHIND};

/// The previous chain before a repository's first operation.
pub const CHAIN_START: [u8; 32] = [0; 32];

/// The next chain: `blake3(previous ‖ the operation's encoding without its
/// id)`. The operation's `id` is its chain's hex.
pub fn op_chain(previous: &[u8; 32], op_without_id: &v1::StoreOperation) -> [u8; 32] {
    use prost::Message as _;
    let mut without_id = op_without_id.clone();
    without_id.id.clear();
    let mut hasher = blake3::Hasher::new();
    hasher.update(previous);
    hasher.update(&without_id.encode_to_vec());
    *hasher.finalize().as_bytes()
}

/// Whether `op` touches a ref in `change_ids` or `bookmarks` (both empty:
/// everything).
pub fn op_matches(op: &v1::StoreOperation, change_ids: &[String], bookmarks: &[String]) -> bool {
    if change_ids.is_empty() && bookmarks.is_empty() {
        return true;
    }
    op.ref_changes.iter().any(|change| {
        change
            .r#ref
            .as_ref()
            .is_some_and(|name| match name.name.as_ref() {
                Some(v1::r#ref::Name::Bookmark(bookmark)) => bookmarks.contains(bookmark),
                Some(v1::r#ref::Name::ChangeId(change_id)) => change_ids.contains(change_id),
                None => false,
            })
    })
}

/// How many encoded bytes `op` costs in a subscription frame or a listing page.
pub fn op_weight(op: &v1::StoreOperation) -> usize {
    use prost::Message as _;
    op.encoded_len()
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
    request: &v1::SubscribeStoreOperationsRequest,
    epoch: u64,
    head: u64,
) -> Result<Start, Status> {
    if request.epoch.is_some() && request.after_sequence.is_none() {
        return Err(crate::errors::invalid_argument(
            "",
            "epoch is set without after_sequence",
            std::collections::BTreeMap::new(),
        ));
    }
    if let Some(subscribed) = request.epoch
        && subscribed != epoch
    {
        return Err(crate::errors::conflict(
            reef_api::error::STORE_RESTORED,
            format!("the store is at epoch {epoch}, not {subscribed}"),
            std::collections::BTreeMap::from([("epoch".to_owned(), epoch.to_string())]),
        ));
    }
    let after = request.after_sequence.unwrap_or(head);
    let cursor = after.min(head);
    if head > after && head - after > MAX_BEHIND {
        return Err(crate::errors::conflict(
            reef_api::error::TOO_FAR_BEHIND,
            format!(
                "the subscription is {} operations behind; at most {MAX_BEHIND}",
                head - after
            ),
            std::collections::BTreeMap::from([("head_sequence".to_owned(), head.to_string())]),
        ));
    }
    Ok(Start { cursor, epoch })
}

/// The checks before every live frame: the epoch read with the rows, and the
/// distance behind the head.
pub fn check_live(
    subscribed_epoch: u64,
    read_epoch: u64,
    head: u64,
    cursor: u64,
) -> Result<(), Status> {
    if read_epoch != subscribed_epoch {
        return Err(crate::errors::conflict(
            reef_api::error::STORE_RESTORED,
            format!("the store is at epoch {read_epoch}, not {subscribed_epoch}"),
            std::collections::BTreeMap::from([("epoch".to_owned(), read_epoch.to_string())]),
        ));
    }
    let behind = head.saturating_sub(cursor);
    if behind > MAX_BEHIND {
        return Err(crate::errors::conflict(
            reef_api::error::TOO_FAR_BEHIND,
            format!("the subscription is {behind} operations behind; at most {MAX_BEHIND}"),
            std::collections::BTreeMap::from([("head_sequence".to_owned(), head.to_string())]),
        ));
    }
    Ok(())
}

/// Packs operations into subscription frames of at most 1,000 operations and
/// 1 MiB (ADR 0127 decision 13).
pub struct LogFramer {
    change_ids: Vec<String>,
    bookmarks: Vec<String>,
    live: bool,
    operations: Vec<v1::StoreOperation>,
    bytes: usize,
    last_scanned: u64,
    meta_attestation: u64,
    meta_epoch: u64,
}

impl LogFramer {
    /// A framer for frames with `live` set, applying `change_ids` and
    /// `bookmarks` filters.
    pub fn new(change_ids: Vec<String>, bookmarks: Vec<String>, live: bool) -> LogFramer {
        LogFramer {
            change_ids,
            bookmarks,
            live,
            operations: Vec::new(),
            bytes: 0,
            last_scanned: 0,
            meta_attestation: 0,
            meta_epoch: 0,
        }
    }

    /// Sets the `attestation_sequence` and `epoch` frames from `push` carry.
    pub fn set_meta(&mut self, attestation_sequence: u64, epoch: u64) {
        self.meta_attestation = attestation_sequence;
        self.meta_epoch = epoch;
    }

    fn take_frame(&mut self, head: u64) -> v1::SubscribeStoreOperationsResponse {
        self.bytes = 0;
        v1::SubscribeStoreOperationsResponse {
            operations: std::mem::take(&mut self.operations),
            head_sequence: head,
            attestation_sequence: self.meta_attestation,
            live: self.live,
            epoch: self.meta_epoch,
        }
    }

    /// Appends one operation; returns a frame it completed, if any.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the sketch's signature; callers share the operation as an Arc"
    )]
    pub fn push(
        &mut self,
        op: Arc<v1::StoreOperation>,
    ) -> Option<v1::SubscribeStoreOperationsResponse> {
        let weight = op_weight(&op);
        if !self.operations.is_empty()
            && (self.operations.len() >= FRAME_OPERATIONS || self.bytes + weight > FRAME_BYTES)
        {
            let head = self.last_scanned;
            let frame = self.take_frame(head);
            self.last_scanned = op.sequence;
            if op_matches(&op, &self.change_ids, &self.bookmarks) {
                self.bytes += weight;
                self.operations.push((*op).clone());
            }
            return Some(frame);
        }
        self.last_scanned = op.sequence;
        if op_matches(&op, &self.change_ids, &self.bookmarks) {
            self.bytes += weight;
            self.operations.push((*op).clone());
        }
        None
    }

    /// Finishes the current frame with `head` and the given metadata.
    pub fn flush(
        &mut self,
        head: u64,
        attestation_sequence: u64,
        epoch: u64,
    ) -> Option<v1::SubscribeStoreOperationsResponse> {
        if self.operations.is_empty() {
            return None;
        }
        self.meta_attestation = attestation_sequence;
        self.meta_epoch = epoch;
        Some(self.take_frame(head))
    }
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
        let mut packer = LogFramer::new(Vec::new(), Vec::new(), false);
        packer.set_meta(0, 1);
        let mut frames = Vec::new();
        for sequence in 1..=1001u64 {
            if let Some(done) = packer.push(Arc::new(op(sequence, String::new()))) {
                frames.push(done);
            }
        }
        if let Some(last) = packer.flush(1001, 0, 1) {
            frames.push(last);
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].operations.len(), FRAME_OPERATIONS);
        assert_eq!(frames[0].head_sequence, 1000);
        assert_eq!(frames[1].operations.len(), 1);
        assert_eq!(frames[1].head_sequence, 1001);

        // 1 MiB of operations: none of the small operations crosses the byte cap.
        let mut packer = LogFramer::new(Vec::new(), Vec::new(), true);
        let mut frames = Vec::new();
        let description = "x".repeat(100_000);
        for sequence in 1..=25u64 {
            if let Some(done) = packer.push(Arc::new(op(sequence, description.clone()))) {
                frames.push(done);
            }
        }
        if let Some(last) = packer.flush(25, 0, 1) {
            frames.push(last);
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
        assert_eq!(
            found.metadata.get("head_sequence").map(String::as_str),
            Some("10001")
        );

        // subscribe_start applies the same bound and the epoch rule.
        let request = v1::SubscribeStoreOperationsRequest {
            repository: "r".to_owned(),
            after_sequence: Some(0),
            change_ids: Vec::new(),
            bookmarks: Vec::new(),
            epoch: Some(1),
        };
        let start = subscribe_start(&request, 1, 10_000).expect("starts");
        assert_eq!(
            start,
            Start {
                cursor: 0,
                epoch: 1
            }
        );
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
        assert_ne!(
            op_chain(&CHAIN_START, &base),
            op_chain(&CHAIN_START, &op(1, "other".to_owned()))
        );
        let hex = crate::names::hex_of(&chain);
        assert_eq!(hex.len(), 64);
        assert!(crate::names::is_lower_hex(&hex, 64));
    }
}
