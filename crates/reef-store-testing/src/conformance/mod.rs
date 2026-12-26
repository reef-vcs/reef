//! The store conformance suite (R4.01, ADR 0127 decision 9; stub until the
//! cases and `MemoryStore` land).

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Where a store listens and the test hooks it offers.
#[derive(Clone)]
pub struct Endpoint {
    /// The store's gRPC URL, `https://127.0.0.1:<port>`.
    pub url: String,
    /// `sha256:` and lowercase hex SHA-256 of the leaf certificate's SPKI.
    pub pin: String,
    /// The test hooks, when the store offers any.
    pub control: Option<Arc<dyn Control>>,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("url", &self.url)
            .field("pin", &self.pin)
            .field("control", &self.control.is_some())
            .finish()
    }
}

impl Endpoint {
    /// An endpoint at `url` pinned to `pin`.
    pub fn new(url: impl Into<String>, pin: impl Into<String>) -> Self {
        Endpoint {
            url: url.into(),
            pin: pin.into(),
            control: None,
        }
    }

    /// With test hooks for the cases that drive a clock, restore or frames.
    pub fn with_control(mut self, control: Arc<dyn Control>) -> Self {
        self.control = Some(control);
        self
    }
}

/// The fixed tokens the suite uses against an endpoint.
#[derive(Clone, Debug)]
pub struct Tokens {
    /// A `read` token.
    pub read: String,
    /// A `write` token.
    pub write: String,
    /// A second `write` token, distinct from `write`, for per-caller uploads.
    pub write_two: String,
    /// An `admin` token.
    pub admin: String,
}

/// A store state snapshot, opaque to the suite.
pub struct Snapshot(Arc<dyn Any + Send + Sync>);

impl Snapshot {
    /// Wraps a store's cloneable state.
    pub fn new<T: Clone + Send + Sync + 'static>(value: T) -> Self {
        Snapshot(Arc::new(value))
    }

    /// `value` downcast to `T`, when the store restored its own type.
    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl Clone for Snapshot {
    fn clone(&self) -> Self {
        Snapshot(Arc::clone(&self.0))
    }
}

/// Test hooks a store may offer so the suite drives its clock, its
/// collector, its restore and its streams deterministically. A store that
/// declines a hook makes the cases needing it skipped, never passed.
pub trait Control: Send + Sync {
    /// Moves the store's clock forward by `by`; `false` when declined.
    fn advance_clock(&self, _by: Duration) -> bool {
        false
    }

    /// Runs the store's object collector at its current clock; `false` when
    /// declined.
    fn collect(&self) -> bool {
        false
    }

    /// Captures the store's state for a later [`Control::restore`].
    fn snapshot(&self) -> Option<Snapshot> {
        None
    }

    /// Restores `snapshot` and raises the store's epoch by one.
    fn restore(&self, _snapshot: Snapshot) -> bool {
        false
    }

    /// Limits whole-object frames to at most `bytes` of object bytes (one
    /// object per frame when it is smaller than one object), or removes the
    /// limit. `false` when declined.
    fn set_frame_bytes(&self, _bytes: Option<usize>) -> bool {
        false
    }

    /// Cuts the next fetch streams after at most `frames` frames, ending
    /// them at a frame boundary without `done`, as a lost connection would.
    fn cut_after(&self, _frames: Option<u32>) -> bool {
        false
    }

    /// Appends `count` synthetic store operations to the repository's log.
    fn seed_operations(&self, _repository: &str, _count: u32) -> bool {
        false
    }

    /// Marks `bookmark` as one only landing moves (BOOKMARK_PROTECTED).
    fn protect_bookmark(&self, _repository: &str, _bookmark: &str) -> bool {
        false
    }

    /// Fires an empty keepalive frame on live subscriptions now.
    fn keepalive_now(&self) -> bool {
        false
    }
}

/// What one case did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The case passed.
    Passed,
    /// The case failed with why.
    Failed(String),
    /// The case could not run here, with why.
    Skipped(String),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Passed => f.write_str("passed"),
            Outcome::Failed(why) => write!(f, "failed: {why}"),
            Outcome::Skipped(why) => write!(f, "skipped: {why}"),
        }
    }
}

/// One named case's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseReport {
    /// The case's name.
    pub name: &'static str,
    /// What it did.
    pub outcome: Outcome,
}

/// What [`run`] found across every case.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// One entry per case, in the suite's order.
    pub cases: Vec<CaseReport>,
}

impl Report {
    /// How many cases passed.
    pub fn passed(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| case.outcome == Outcome::Passed)
            .count()
    }

    /// How many cases failed.
    pub fn failed(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| matches!(case.outcome, Outcome::Failed(_)))
            .count()
    }

    /// How many cases were skipped.
    pub fn skipped(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| matches!(case.outcome, Outcome::Skipped(_)))
            .count()
    }

    /// Every failed case's name and why.
    pub fn failures(&self) -> Vec<(&'static str, &str)> {
        self.cases
            .iter()
            .filter_map(|case| match &case.outcome {
                Outcome::Failed(why) => Some((case.name, why.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Every skipped case's name and why.
    pub fn skips(&self) -> Vec<(&'static str, &str)> {
        self.cases
            .iter()
            .filter_map(|case| match &case.outcome {
                Outcome::Skipped(why) => Some((case.name, why.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Whether every case passed and none failed or was skipped.
    pub fn is_green(&self) -> bool {
        self.failed() == 0 && self.skipped() == 0 && self.passed() == self.cases.len()
    }
}

/// The 13 case names, in the suite's order.
pub const CASES: [&str; 13] = [
    "every_rpc_answers",
    "every_reason_is_reachable",
    "object_states",
    "update_refs_needs_complete",
    "writes_retry",
    "streams_resume",
    "large_objects_in_parts",
    "forgeries_are_refused",
    "partial_uploads_are_per_caller",
    "witness_caps",
    "subscriptions",
    "retained_until_is_a_day_ahead",
    "messages_fit",
];

/// Runs every case against `endpoint` with `tokens`.
pub async fn run(_endpoint: &Endpoint, _tokens: &Tokens) -> Report {
    Report {
        cases: CASES
            .iter()
            .map(|name| CaseReport {
                name,
                outcome: Outcome::Failed("not implemented yet".to_owned()),
            })
            .collect(),
    }
}
