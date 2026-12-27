//! Fetch planners and frame packing (ADR 0127 decision 8; ADR 0129
//! decision 1).

use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::ObjectId;
use tonic::Status;

use crate::tokens::Fingerprint;

/// A validated `FetchObjects` request, with its resume cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidFetchObjects {
    /// The resolved repository id.
    pub repository: String,
    /// The requested ids.
    pub ids: Vec<ObjectId>,
    /// The requested closure.
    pub closure: v1::Closure,
    /// The requested path prefixes.
    pub prefixes: Vec<String>,
    /// The have trees.
    pub haves: Vec<ObjectId>,
    /// The parsed resume cursor, when the token was usable.
    pub resume: Option<u64>,
    /// The request's fingerprint, for issuing resume tokens.
    pub fingerprint: Fingerprint,
}

/// A validated `FetchCommits` request, with its resume cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidFetchCommits {
    /// The resolved repository id.
    pub repository: String,
    /// The wanted commit ids.
    pub wants: Vec<ObjectId>,
    /// The have commit ids.
    pub haves: Vec<ObjectId>,
    /// The parsed resume cursor, when the token was usable.
    pub resume: Option<u64>,
    /// The request's fingerprint, for issuing resume tokens.
    pub fingerprint: Fingerprint,
}

/// Validates a `FetchObjects` request.
///
/// `request.repository` must already be the resolved 16-hex repository id:
/// the resume token's fingerprint is taken over it.
pub fn validate_fetch_objects(_request: &v1::FetchObjectsRequest) -> Result<ValidFetchObjects, Status> {
    todo!()
}

/// Validates a `FetchCommits` request.
///
/// `request.repository` must already be the resolved 16-hex repository id.
pub fn validate_fetch_commits(_request: &v1::FetchCommitsRequest) -> Result<ValidFetchCommits, Status> {
    todo!()
}

/// What a tree or file walk emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emit {
    /// Send this object.
    Object(ObjectId),
    /// The store lacks this object.
    Missing(ObjectId),
}

/// The `FetchObjects` closure walk, as a sans-IO state machine: DFS pre-order,
/// a tree before its children, entries in tree order.
pub struct TreeWalker {
    _private: (),
}

impl TreeWalker {
    /// Starts a walk for `request`.
    pub fn new(_request: &ValidFetchObjects) -> TreeWalker {
        todo!()
    }

    /// Tree ids (target or have) the walk must decode next.
    pub fn wants(&mut self) -> Vec<ObjectId> {
        todo!()
    }

    /// Supplies the encoding for a wanted id; `None` when not stored.
    pub fn feed(&mut self, _id: ObjectId, _encoding: Option<&[u8]>) {
        todo!()
    }

    /// The next emit, or `None` when blocked on [`TreeWalker::wants`] or done.
    pub fn next(&mut self) -> Option<Emit> {
        todo!()
    }
}

/// The `FetchCommits` plan, as a sans-IO state machine.
pub struct CommitPlanner {
    _private: (),
}

/// A finished commit plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitPlan {
    /// Commits to send, ordered by (generation, id).
    pub order: Vec<ObjectId>,
    /// Wants the store does not hold.
    pub missing: Vec<ObjectId>,
    /// Haves the store does not know.
    pub unknown_haves: Vec<ObjectId>,
}

impl CommitPlanner {
    /// Starts a plan for `request`.
    pub fn new(_request: &ValidFetchCommits) -> CommitPlanner {
        todo!()
    }

    /// The next round's ids to fetch, or `None` when the graph is known.
    pub fn wants(&mut self) -> Option<Vec<ObjectId>> {
        todo!()
    }

    /// Supplies one commit's parents and stored generation; `None` when the
    /// id is not a stored commit.
    pub fn feed(&mut self, _id: ObjectId, _commit: Option<(Vec<ObjectId>, Option<u64>)>) {
        todo!()
    }

    /// Finishes the plan.
    pub fn finish(self) -> CommitPlan {
        todo!()
    }
}

/// One packed frame of a fetch stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// Whole object encodings, each at most 1 MiB.
    pub objects: Vec<Vec<u8>>,
    /// One `complete` flag per entry of `objects`.
    pub complete: Vec<bool>,
    /// Parts of one large object, and nothing else.
    pub parts: Vec<v1::ObjectPart>,
    /// The plan index to resume at after this frame.
    pub resume_next: usize,
    /// Missing ids, on the first frame only.
    pub missing_ids: Vec<Vec<u8>>,
    /// Unknown have ids, on the first frame only (commits).
    pub unknown_have_ids: Vec<Vec<u8>>,
}

impl Frame {
    /// `done` for a frame at the end of a plan of `len` items.
    pub fn done_for(&self, len: usize) -> bool {
        self.resume_next == len
    }
}

/// Packs plan items into fetch frames (ADR 0127 decision 8).
pub struct ObjectFramer {
    _private: (),
}

impl ObjectFramer {
    /// A framer whose whole-object budget is `frame_bytes.min(MAX_BATCH_BYTES)`.
    pub fn new(_frame_bytes: usize) -> ObjectFramer {
        todo!()
    }

    /// Sets the plan index the next pushed item has, for resume tokens.
    pub fn start_at(&mut self, _start: usize) {
        todo!()
    }

    /// Records a missing id for the first frame.
    pub fn missing(&mut self, _id: ObjectId) {
        todo!()
    }

    /// Pushes one plan item's encoding and complete flag; returns any frames
    /// this completed.
    pub fn push(&mut self, _id: ObjectId, _encoding: Arc<[u8]>, _complete: bool) -> Vec<Frame> {
        todo!()
    }

    /// Finishes the stream, returning any remaining frames.
    pub fn finish(self) -> Vec<Frame> {
        todo!()
    }
}
