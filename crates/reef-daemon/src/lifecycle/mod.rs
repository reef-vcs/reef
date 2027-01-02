//! Change lifecycle states (R3.09, ADR 0063; `docs/proposals.md`).
//!
//! A change is a draft until it is proposed. Each transition after that is
//! recorded twice, in a fixed order: a `pending` row in
//! `lifecycle_transitions`, then a jj operation whose `reef.lifecycle`
//! attribute carries it, then the row committed with the operation's id in
//! the same SQLite transaction that updates the change's `lifecycle` row
//! (`record`). A crash between the two leaves a pending row, which
//! `resolve_pending` commits or drops at the next start by looking for its
//! operation. The operation is the log's record and what subscribers see;
//! the rows keep the state when GC drops old operations.
//!
//! Every transition of a repository runs under its lifecycle lock
//! ([`Lifecycle::lock`]), taken after the repository's create lock shared,
//! so a state check and its record cannot interleave with another
//! transition; R3.13's landing will hold it too. Reads that return
//! lifecycle rows wait for it, briefly and holding no other lock, when a
//! change they read has a pending transition
//! ([`messages::await_pending`], #293).
//!
//! Clients propose, withdraw, decline and supersede ([`transition`]); the
//! daemon records a recorded change as landed when it reaches `trunk()`
//! ([`observe`]); undo reverts a client transition ([`undo`]). Queueing and
//! landing are R3.13's.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use std::time::Duration;
use tracing::Instrument as _;

use futures::FutureExt as _;
use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::jj::land;
use reef_lib::jj::lifecycle::{
    self as jj_lifecycle, DependencyEvent, LifecycleState, TransitionCause, TransitionRecord,
};
use reef_lib::jj::log::{ChangeInfo, Describer};
use reef_lib::jj::oplog::{self, OpMeta};
use reef_lib::jj::revset::{self, Destinations, RevisionError, RevsetScope};
use reef_lib::jj::rewrite::{self, RewriteError};
use reef_lib::jj::undo::UndoError;
use reef_lib::jj::{ChangeIdHex, OpKind, OperationIdHex, ReadonlyRepo};

use crate::daemon::AppState;
use crate::db::{
    DbError, LifecycleFilter, LifecycleRow, LifecycleUpdate, TransitionFilter, TransitionRow,
};
use crate::error::{Advice, Advise};
use crate::model::{RepoId, Timestamp, WorkspaceRecord};
use crate::remote::tokens::Use;
use crate::repo::RepoThreadError;
use crate::workspace::ManagerError;
use crate::workspace::{Write, WriteRequest};

pub mod carry;
pub(crate) mod dependents;
pub mod messages;
pub mod observe;
pub mod revert;

/// A transition's reason, at most this many bytes.
pub const MAX_REASON_BYTES: usize = 4096;

/// How long before a pending row's creation its operation may have ended
/// and still be found at start.
const PENDING_SLACK: Duration = Duration::from_mins(5);

/// The per-repository lifecycle locks; one in [`AppState`].
#[derive(Debug, Default)]
pub struct Lifecycle {
    locks: Mutex<HashMap<RepoId, Arc<tokio::sync::Mutex<()>>>>,
    /// Carry checks that did not carry, each made once (R3.11).
    pub(crate) verdicts: carry::Verdicts,
    /// Each repository's last read of the proposals above a declined or
    /// withdrawn change, by what it read (R3.11).
    pub(crate) above: dependents::AboveCache,
    /// Test hook: while [`Lifecycle::hold_supersede_carries`]' guard holds
    /// it for writing, a supersede that moved dependents waits before it
    /// carries them.
    #[cfg(any(test, feature = "testing"))]
    carry_hold: Arc<tokio::sync::RwLock<()>>,
    /// Test hook: supersedes waiting at the hold now.
    #[cfg(any(test, feature = "testing"))]
    held_carries: std::sync::atomic::AtomicUsize,
}

/// Holds every supersede before it carries its dependents; see
/// [`Lifecycle::hold_supersede_carries`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held supersedes carry at once"]
#[derive(Debug)]
pub struct CarryHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

impl Lifecycle {
    /// Test hook: until the guard drops, every supersede that moved
    /// dependents waits after its operation and before it carries them.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_supersede_carries(&self) -> CarryHold {
        CarryHold(Arc::clone(&self.carry_hold).write_owned().await)
    }

    /// Test hook: how many supersedes wait at
    /// [`Lifecycle::hold_supersede_carries`]' hold now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_supersede_carries(&self) -> usize {
        self.held_carries.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Where a supersede waits while `Lifecycle::hold_supersede_carries` (a
    /// test hook) holds it.
    async fn supersede_carry_hold_point(&self) {
        #[cfg(any(test, feature = "testing"))]
        {
            use std::sync::atomic::Ordering;
            self.held_carries.fetch_add(1, Ordering::SeqCst);
            drop(self.carry_hold.read().await);
            self.held_carries.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// `repo`'s lifecycle lock: held from a transition's state check to its
    /// commit, by every transition and by R3.13's landing. A read waiting
    /// for a pending transition takes it alone and drops it at once
    /// ([`messages::await_pending`]).
    pub fn lock(&self, repo: RepoId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(repo).or_default())
    }
}

/// Who performed a transition, as recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    /// A person, as declared on the socket.
    Human,
    /// An agent.
    Agent,
    /// The daemon itself.
    Daemon,
}

impl Actor {
    /// The column's text.
    pub fn as_str(self) -> &'static str {
        match self {
            Actor::Human => "human",
            Actor::Agent => "agent",
            Actor::Daemon => "daemon",
        }
    }

    /// The actor a column's text names; agent for anything else.
    pub fn parse(text: &str) -> Actor {
        match text {
            "human" => Actor::Human,
            "daemon" => Actor::Daemon,
            _ => Actor::Agent,
        }
    }
}

/// Why a transition or a lifecycle read was refused or failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LifecycleError {
    /// No target state, or one this daemon does not know.
    #[error("name the state to move the change to")]
    TargetRequired,
    /// A target state only the daemon records.
    #[error("{to} is recorded by the daemon, not requested")]
    Reserved {
        /// The target.
        to: String,
    },
    /// The table does not allow the transition.
    #[error("change {change} is {state}; it cannot become {to}")]
    NotAllowed {
        /// The change.
        change: String,
        /// Its state.
        state: LifecycleState,
        /// The target.
        to: LifecycleState,
    },
    /// `expected_state` is not the change's.
    #[error("the change is {state}, not the expected {expected}")]
    ExpectedState {
        /// What the caller expected.
        expected: LifecycleState,
        /// What it is.
        state: LifecycleState,
    },
    /// A reason over the limit or with a control character.
    #[error(
        "the reason is over {MAX_REASON_BYTES} bytes or has a control character other than newline and tab"
    )]
    InvalidReason,
    /// A destination that is not a local bookmark, or one given for
    /// another state.
    #[error("{destination:?} is not a local bookmark a change can be proposed for")]
    InvalidDestination {
        /// The destination.
        destination: String,
    },
    /// No `trunk()` and no destination.
    #[error("the repository has no trunk() bookmark; name a destination")]
    NoDestination,
    /// SUPERSEDED without `superseded_by`, or one for another state.
    #[error("superseded_by names the superseding change for SUPERSEDED, and only for it")]
    SupersededByRequired,
    /// `superseded_by` names the change itself, or no visible commit.
    #[error("{superseded_by:?} does not name another change's visible commit")]
    InvalidSupersededBy {
        /// What it named.
        superseded_by: String,
    },
    /// A proposal of an empty change.
    #[error("change {change} changes nothing")]
    Empty {
        /// The change.
        change: String,
        /// Whether it is below the revision in its stack (R3.10), rather
        /// than the revision itself.
        below: bool,
    },
    /// A stack of more than [`land::MAX_STACK`] changes (R3.10).
    #[error("the stack has more than {max} changes")]
    StackTooLarge {
        /// Its changes, counted to one past the bound.
        size: usize,
        /// The bound.
        max: usize,
    },
    /// `stack` with a transition that applies to one change (R3.10).
    #[error("a stack is proposed, withdrawn or declined, not superseded")]
    StackNotAllowed,
    /// A proposal of a conflicted change.
    #[error("change {change} has conflicts")]
    Conflicted {
        /// The change.
        change: String,
    },
    /// A proposal of one commit of a divergent change.
    #[error("change {change} is divergent")]
    Divergent {
        /// The change.
        change: String,
    },
    /// An abandon of a change in review.
    #[error("change {change} is {state}; withdraw it before abandoning it")]
    InReview {
        /// The change.
        change: String,
        /// Its state.
        state: LifecycleState,
    },
    /// Through the remote listener, another token's proposal or transition.
    #[error("change {change}'s proposal was not made through this remote token")]
    RemoteNotOwned {
        /// The change.
        change: String,
    },
    /// A decline through the remote listener.
    #[error("a decline needs a human, which the remote listener cannot verify yet")]
    RemoteHuman,
    /// The revision could not be resolved.
    #[error("resolve the revision")]
    Revision(#[source] RevisionError),
    /// The commit cannot be moved through its lifecycle.
    #[error("check the commit")]
    Rewrite(#[source] RewriteError),
    /// An undo was refused.
    #[error("undo the operation")]
    Undo(#[source] UndoError),
    /// The repository could not be reached or refreshed.
    #[error("reach the repository")]
    Manager(#[source] ManagerError),
    /// The repository thread failed.
    #[error("run on the repository thread")]
    Thread(#[source] RepoThreadError),
    /// The operation could not be written.
    #[error("record the transition")]
    Record(#[source] jj_lifecycle::LifecycleError),
    /// The database failed.
    #[error("read or write lifecycle rows")]
    Db(#[source] DbError),
    /// A write that records a transition returned no operation.
    #[error("the transition's operation was not written")]
    NotWritten,
    /// A stack proposal with a member below the revision declined or
    /// withdrawn at its current commit (R3.11).
    #[error("change {change} below it was {state} at its current commit")]
    MemberLeftReview {
        /// The member.
        change: String,
        /// `declined` or `withdrawn`.
        state: LifecycleState,
        /// The transition that took it out of review.
        transition: String,
        /// The member above it to move off it, and the change to move onto.
        moves: Option<(String, String)>,
    },
    /// A read on the repository's read pool failed (R3.11's carries).
    #[error("read the repository: {0}")]
    Read(String),
}

impl From<DbError> for LifecycleError {
    fn from(error: DbError) -> Self {
        LifecycleError::Db(error)
    }
}

impl From<RepoThreadError> for LifecycleError {
    fn from(error: RepoThreadError) -> Self {
        LifecycleError::Thread(error)
    }
}

impl From<ManagerError> for LifecycleError {
    fn from(error: ManagerError) -> Self {
        LifecycleError::Manager(error)
    }
}

impl From<RevisionError> for LifecycleError {
    fn from(error: RevisionError) -> Self {
        LifecycleError::Revision(error)
    }
}

impl From<RewriteError> for LifecycleError {
    fn from(error: RewriteError) -> Self {
        LifecycleError::Rewrite(error)
    }
}

impl From<jj_lifecycle::LifecycleError> for LifecycleError {
    fn from(error: jj_lifecycle::LifecycleError) -> Self {
        LifecycleError::Record(error)
    }
}

impl From<reef_lib::jj::OpenError> for LifecycleError {
    fn from(error: reef_lib::jj::OpenError) -> Self {
        LifecycleError::Manager(ManagerError::from(error))
    }
}

impl Classify for LifecycleError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Reserved { .. }
            | Self::TargetRequired
            | Self::InvalidReason
            | Self::InvalidDestination { .. }
            | Self::SupersededByRequired
            | Self::StackNotAllowed => ErrorKind::InvalidArgument,
            Self::NotAllowed { .. }
            | Self::ExpectedState { .. }
            | Self::NoDestination
            | Self::InvalidSupersededBy { .. }
            | Self::Empty { .. }
            | Self::StackTooLarge { .. }
            | Self::Conflicted { .. }
            | Self::Divergent { .. }
            | Self::MemberLeftReview { .. }
            | Self::InReview { .. } => ErrorKind::Conflict,
            Self::RemoteNotOwned { .. } | Self::RemoteHuman => ErrorKind::PermissionDenied,
            Self::Revision(error) => error.kind(),
            Self::Rewrite(error) => error.kind(),
            Self::Undo(error) => error.kind(),
            Self::Manager(error) => error.kind(),
            Self::Thread(error) => error.kind(),
            Self::Record(error) => error.kind(),
            Self::Db(error) => error.kind(),
            Self::NotWritten | Self::Read(_) => ErrorKind::Internal,
        }
    }
}

impl Advise for LifecycleError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::Reserved { .. } => Some(Advice::hint(
                "Propose, withdraw, decline or supersede; the landing service queues and lands proposals, and the daemon records a landing it sees on trunk().",
            )),
            Self::NotAllowed { change, state, .. } if state.is_final() => Some(Advice::hint(
                format!("Change {change} is {state}, which is final; make a new change instead."),
            )),
            Self::NotAllowed { change, .. } => Some(Advice::run(
                "Read its lifecycle and transitions first.",
                ["reef", "proposal", "show", change.as_str()],
            )),
            Self::ExpectedState { .. } => Some(Advice::hint(
                "The change moved since it was read; read it again and retry with its state.",
            )),
            Self::NoDestination => Some(Advice::hint(
                "Create a `main` bookmark, or name the bookmark it is for with `--to`.",
            )),
            Self::Empty {
                change,
                below: true,
            } => Some(Advice::run(
                "An empty change below it in its stack has nothing to propose; abandon it, or propose the revision alone with --only.",
                ["reef", "abandon", change.as_str()],
            )),
            Self::Empty { .. } => Some(Advice::hint(
                "A workspace's `@` is often a fresh empty change: did you mean `@-`?",
            )),
            Self::StackTooLarge { .. } => Some(Advice::hint(
                "Land the lower part of the stack first (`reef propose <rev>` and `reef land <rev>` on a change lower down), or propose the revision alone with --only.",
            )),
            Self::Conflicted { change } => Some(Advice::run(
                "Resolve the conflicts first; landing refuses a conflicted change. Its sides, where each came from and who wrote it:",
                ["reef", "conflict", "show", "-r", change.as_str()],
            )),
            Self::Divergent { change } => Some(Advice::run(
                "Resolve the divergence first: abandon the commit you do not want with `reef abandon <commit>`.",
                [
                    "reef".to_owned(),
                    "log".to_owned(),
                    "-r".to_owned(),
                    format!("change_id({})", reef_client::json::reverse_hex(change)),
                ],
            )),
            Self::InReview { change, .. } => Some(Advice::run(
                "Withdraw the proposal first, then abandon it.",
                ["reef", "proposal", "withdraw", change.as_str()],
            )),
            Self::RemoteNotOwned { .. } => Some(Advice::hint(
                "Through the remote listener, only the token that proposed a change proposes it again, withdraws or supersedes it.",
            )),
            Self::RemoteHuman => Some(Advice::hint(
                "Decline on the daemon's machine, or from a phone paired with `reef remote pair` and verified with its passkey.",
            )),
            Self::MemberLeftReview {
                change,
                state,
                moves,
                ..
            } => {
                let hint = format!(
                    "Change {change} below it was {state} at this commit. Move this change off it, revise {change} first, or put it back on purpose with `reef propose {change} --only`."
                );
                Some(match moves {
                    Some((above, onto)) => Advice::run(
                        hint,
                        [
                            "reef",
                            "rebase",
                            above.as_str(),
                            "--source",
                            "--onto",
                            onto.as_str(),
                        ],
                    ),
                    None => Advice::hint(hint),
                })
            }
            _ => None,
        }
    }
}

impl LifecycleError {
    /// Its reason and metadata, as `crate::error` reports them.
    pub(crate) fn reason(&self) -> Option<(&'static str, Vec<(&'static str, String)>)> {
        use reef_api::error as reason;
        Some(match self {
            Self::Reserved { to } => (reason::TRANSITION_RESERVED, vec![("to", to.clone())]),
            Self::TargetRequired => (reason::TRANSITION_TARGET_REQUIRED, Vec::new()),
            Self::NotAllowed { change, state, to } => (
                reason::TRANSITION_NOT_ALLOWED,
                vec![
                    ("change_id", change.clone()),
                    ("state", state.as_str().to_owned()),
                    ("to", to.as_str().to_owned()),
                ],
            ),
            Self::ExpectedState { expected, state } => (
                reason::EXPECTED_STATE_MISMATCH,
                vec![
                    ("expected_state", expected.as_str().to_owned()),
                    ("state", state.as_str().to_owned()),
                ],
            ),
            Self::InvalidReason => (reason::INVALID_REASON, Vec::new()),
            Self::InvalidDestination { destination } => (
                reason::INVALID_DESTINATION,
                vec![("destination", destination.clone())],
            ),
            Self::NoDestination => (reason::NO_DESTINATION, Vec::new()),
            Self::SupersededByRequired => (reason::SUPERSEDED_BY_REQUIRED, Vec::new()),
            Self::InvalidSupersededBy { superseded_by } => (
                reason::INVALID_SUPERSEDED_BY,
                vec![("superseded_by", superseded_by.clone())],
            ),
            Self::Empty { change, .. } => {
                (reason::CHANGE_EMPTY, vec![("change_id", change.clone())])
            }
            Self::StackTooLarge { size, max } => (
                reason::STACK_TOO_LARGE,
                vec![("size", size.to_string()), ("max", max.to_string())],
            ),
            Self::StackNotAllowed => (reason::STACK_NOT_ALLOWED, Vec::new()),
            Self::Conflicted { change } => (
                reason::CHANGE_CONFLICTED,
                vec![("change_id", change.clone())],
            ),
            Self::Divergent { change } => (
                reason::CHANGE_DIVERGENT,
                vec![("change_id", change.clone())],
            ),
            Self::InReview { change, state } => (
                reason::CHANGE_IN_REVIEW,
                vec![
                    ("change_id", change.clone()),
                    ("state", state.as_str().to_owned()),
                ],
            ),
            Self::RemoteNotOwned { change } => (
                reason::REMOTE_PROPOSAL_NOT_OWNED,
                vec![("change_id", change.clone())],
            ),
            Self::RemoteHuman => (reason::REMOTE_HUMAN_REQUIRED, Vec::new()),
            Self::MemberLeftReview {
                change,
                state,
                transition,
                ..
            } => (
                reason::MEMBER_LEFT_REVIEW,
                vec![
                    ("change_id", change.clone()),
                    ("state", state.as_str().to_owned()),
                    ("transition_id", transition.clone()),
                ],
            ),
            _ => return None,
        })
    }
}

/// The transition table for clients: whether `to` may follow `from`.
/// `to == from` is decided by the caller (a no-op, or a proposal's
/// update).
pub fn allowed(from: LifecycleState, to: LifecycleState) -> bool {
    use LifecycleState as S;
    match to {
        S::Proposed => matches!(from, S::Draft | S::Withdrawn | S::Declined | S::Proposed),
        S::Withdrawn | S::Declined | S::Superseded => matches!(from, S::Proposed | S::Queued),
        S::Draft | S::Queued | S::Landed => false,
    }
}

/// Whether only the daemon records `to`.
pub fn reserved(to: LifecycleState) -> bool {
    matches!(
        to,
        LifecycleState::Draft | LifecycleState::Queued | LifecycleState::Landed
    )
}

/// The verb a transition's description names.
pub fn verb(from: LifecycleState, to: LifecycleState) -> &'static str {
    use LifecycleState as S;
    match (from, to) {
        (_, S::Proposed) if from == S::Queued => "dequeue",
        (_, S::Proposed) => "propose",
        (_, S::Withdrawn) => "withdraw",
        (_, S::Declined) => "decline",
        (_, S::Superseded) => "supersede",
        (_, S::Queued) => "queue",
        (_, S::Landed) => "land",
        (_, S::Draft) => "unpropose",
    }
}

/// Whether a reason may be recorded.
pub fn valid_reason(reason: &str) -> bool {
    reason.len() <= MAX_REASON_BYTES
        && !reason
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

/// A change's lifecycle state from a row, `Draft` for none.
fn state_of_row(row: Option<&LifecycleRow>) -> LifecycleState {
    row.and_then(|row| row.state.parse().ok())
        .unwrap_or(LifecycleState::Draft)
}

/// A transition about to be recorded: its row (pending) and the attribute's
/// record of it.
pub(crate) struct Planned {
    row: TransitionRow,
    /// Who the change's proposal belongs to afterwards, when this
    /// transition restores it (an undo); `None` to follow [`update_for`]'s
    /// rule.
    owner: Option<Owner>,
}

/// The agent and the remote token a proposal belongs to.
type Owner = (Option<String>, Option<String>);

impl Planned {
    fn record(&self) -> TransitionRecord {
        let row = &self.row;
        TransitionRecord {
            id: row.id.clone(),
            change: row.change_id.clone(),
            commit: row.commit_id.clone(),
            from: row.from_state.parse().unwrap_or(LifecycleState::Draft),
            to: row.to_state.parse().unwrap_or(LifecycleState::Draft),
            cause: row.cause.parse().unwrap_or(TransitionCause::Request),
            round: row.round,
            reason: row.reason.clone().unwrap_or_default(),
            superseded_by: row.superseded_by.clone().unwrap_or_default(),
            destination: row.destination.clone().unwrap_or_default(),
            undoes: row.undoes_operation_id.clone().unwrap_or_default(),
            dependency: row.dependency_change_id.clone().unwrap_or_default(),
            dependency_event: row.dependency_event.clone().unwrap_or_default(),
        }
    }
}

/// What committing `row` does to its change's `lifecycle` row, given the
/// row before (`existing`), at `recorded_at`. A proposal belongs to whoever
/// opened its round (a request from another state to `proposed`); an
/// update of the commit keeps the owner, and an undo restores the one
/// `owner` names.
pub(crate) fn update_for(
    row: &TransitionRow,
    existing: Option<&LifecycleRow>,
    recorded_at: Timestamp,
    owner: Option<&Owner>,
) -> LifecycleUpdate {
    let to: LifecycleState = row.to_state.parse().unwrap_or(LifecycleState::Draft);
    if to == LifecycleState::Draft {
        return LifecycleUpdate::Delete;
    }
    let opened = to == LifecycleState::Proposed
        && row.from_state != LifecycleState::Proposed.as_str()
        && row.cause == TransitionCause::Request.as_str();
    let (agent, token) = if opened {
        (row.agent.clone(), row.remote_token.clone())
    } else if let Some((agent, token)) = owner {
        (agent.clone(), token.clone())
    } else {
        (
            existing.and_then(|existing| existing.proposed_by_agent.clone()),
            existing.and_then(|existing| existing.proposed_by_token.clone()),
        )
    };
    LifecycleUpdate::Set(Box::new(LifecycleRow {
        repo_id: row.repo_id,
        change_id: row.change_id.clone(),
        state: row.to_state.clone(),
        round: row.round,
        commit_id: row.commit_id.clone(),
        destination: row
            .destination
            .clone()
            .or_else(|| existing.and_then(|existing| existing.destination.clone())),
        superseded_by: (to == LifecycleState::Superseded)
            .then(|| row.superseded_by.clone())
            .flatten(),
        transition_id: row.id.clone(),
        proposed_by_agent: agent,
        proposed_by_token: token,
        updated_at: recorded_at,
    }))
}

/// What `record` wrote.
#[derive(Debug)]
pub struct Recorded {
    /// The operation.
    pub op_id: OperationIdHex,
    /// The committed rows, in order.
    pub rows: Vec<TransitionRow>,
}

/// Records `planned` in one operation described by `meta`: pending rows,
/// the operation, then the rows committed with the change's `lifecycle`
/// rows. The caller holds the repository's create lock shared and its
/// lifecycle lock.
async fn record(
    state: &AppState,
    repo: RepoId,
    planned: Vec<Planned>,
    mut meta: OpMeta,
) -> Result<Recorded, LifecycleError> {
    for plan in &planned {
        state.db.insert_pending_transition(&plan.row)?;
    }
    let drop_pending = |state: &AppState| {
        for plan in &planned {
            if let Err(error) = state.db.delete_pending_transition(repo, &plan.row.id) {
                tracing::warn!(error = %ErrorChain(&error), "cannot drop a pending transition; the next start does");
            }
        }
    };
    meta.transitions = planned.iter().map(Planned::record).collect();
    let handle = match state.manager.handle(repo) {
        Ok(handle) => handle,
        Err(error) => {
            drop_pending(state);
            return Err(error.into());
        }
    };
    let written = handle
        .call_async(move |head| {
            async move {
                head.refresh().await?;
                let op_id = head.repo.record_transitions(&meta).await?;
                let end = oplog::entry(head.repo.readonly().operation()).end;
                Ok::<_, LifecycleError>((op_id, end))
            }
            .boxed_local()
        })
        .await;
    let (op_id, end) = match written {
        Ok(Ok(written)) => written,
        Ok(Err(error)) => {
            drop_pending(state);
            return Err(error);
        }
        Err(error) => {
            // The job may have died after the operation was written: the
            // next start finds it, or drops the rows.
            tracing::warn!(error = %ErrorChain(&error), "the repository thread failed during a transition; the next start resolves its pending rows");
            return Err(error.into());
        }
    };
    let recorded_at = Timestamp::from(end);
    let mut rows = Vec::with_capacity(planned.len());
    for plan in &planned {
        let existing = state.db.lifecycle_row(repo, &plan.row.change_id)?;
        let update = update_for(
            &plan.row,
            existing.as_ref(),
            recorded_at,
            plan.owner.as_ref(),
        );
        if let Some(row) =
            state
                .db
                .commit_transition(repo, &plan.row.id, op_id.as_str(), recorded_at, &update)?
        {
            rows.push(row);
        }
    }
    // Instructions a re-proposal finishes or a final state cancels (R3.12).
    state.comments.note_transitions(repo, &rows);
    // Their stacks are judged again for automatic landing (R3.45).
    state
        .automatic
        .mark(repo, rows.iter().map(|row| row.change_id.clone()));
    Ok(Recorded { op_id, rows })
}

/// Records `row` (a daemon transition: the landing service's enqueue or
/// dequeue, R3.13) in an operation of its own described by `meta`; the
/// caller holds the repository's create lock shared and its lifecycle
/// lock.
pub(crate) async fn record_daemon_transition(
    state: &AppState,
    repo: RepoId,
    row: TransitionRow,
    meta: OpMeta,
) -> Result<Recorded, LifecycleError> {
    record(state, repo, vec![Planned { row, owner: None }], meta).await
}

/// Records `rows` (daemon transitions: the landing service's enqueue of a
/// stack, R3.10) in one operation described by `meta`; the caller holds
/// the repository's create lock shared and its lifecycle lock.
pub(crate) async fn record_daemon_transitions(
    state: &AppState,
    repo: RepoId,
    rows: Vec<TransitionRow>,
    meta: OpMeta,
) -> Result<Recorded, LifecycleError> {
    let planned = rows
        .into_iter()
        .map(|row| Planned { row, owner: None })
        .collect();
    record(state, repo, planned, meta).await
}

/// Commits the pending `row` with `op_id`, which ended at `recorded_at`,
/// and updates its change's `lifecycle` row: R3.09's last step, for an
/// operation another path wrote (the landing service's land, R3.13). The
/// caller holds the lifecycle lock.
pub(crate) fn commit_written_transition(
    state: &AppState,
    repo: RepoId,
    (row, owner): (&TransitionRow, Option<&Owner>),
    op_id: &str,
    recorded_at: Timestamp,
) -> Result<Option<TransitionRow>, LifecycleError> {
    let existing = state.db.lifecycle_row(repo, &row.change_id)?;
    let update = update_for(row, existing.as_ref(), recorded_at, owner);
    let committed = state
        .db
        .commit_transition(repo, &row.id, op_id, recorded_at, &update)?;
    state.comments.note_transitions(repo, committed.as_slice());
    state
        .automatic
        .mark(repo, committed.iter().map(|row| row.change_id.clone()));
    Ok(committed)
}

/// A client's transition request, resolved by the service.
#[derive(Clone, Debug)]
pub struct TransitionRequest {
    /// The repository.
    pub repo: RepoId,
    /// The workspace the request names.
    pub workspace: Option<WorkspaceRecord>,
    /// The user email revsets' `mine()` reads.
    pub user_email: String,
    /// The repository's root.
    pub root: std::path::PathBuf,
    /// The revision naming the change.
    pub revision: String,
    /// The target.
    pub to: LifecycleState,
    /// The state the caller expects.
    pub expected_state: Option<LifecycleState>,
    /// The commit the caller expects; empty for no check.
    pub expected_commit: String,
    /// The reason.
    pub reason: String,
    /// For SUPERSEDED, the superseding revision.
    pub superseded_by: String,
    /// For PROPOSED, the destination bookmark; empty for `trunk()`'s.
    pub destination: String,
    /// The declared actor, if any.
    pub actor: Option<Actor>,
    /// The call's agent, marked with its remote token
    /// ([`oplog::RemoteToken::mark`]) or web UI session ([`oplog::mark_web`]).
    pub agent: Option<String>,
    /// The remote token, `(id, name)`.
    pub remote: Option<(String, String)>,
    /// The token is a verified paired device's (R3.40): a person's page,
    /// whose decline is a person's.
    pub device: bool,
    /// Apply to every change of the revision's stack (R3.10).
    pub stack: bool,
}

/// What [`transition`] did.
#[derive(Debug)]
pub struct TransitionOutcome {
    /// The change's lifecycle row afterwards.
    pub lifecycle: Option<LifecycleRow>,
    /// The transition recorded; `None` for a no-op.
    pub transition: Option<TransitionRow>,
    /// Every transition recorded, bottom of the stack first (R3.10).
    pub transitions: Vec<TransitionRow>,
    /// The operation; `None` for a no-op.
    pub op_id: Option<OperationIdHex>,
    /// The change, at the head the checks read; `None` for a recorded
    /// change with no visible commit, named by its id.
    pub change: Option<ChangeInfo>,
    /// For a supersede, the dependents it rebased onto the successor
    /// (R3.11).
    pub moved: Vec<MovedDependent>,
}

/// A dependent a supersede rebased onto the superseding change (R3.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedDependent {
    /// The change, in hex.
    pub change: String,
    /// Its commit afterwards; empty when it was left.
    pub commit: String,
    /// Its proposal was carried.
    pub carried: bool,
    /// The rebase left a conflict in it.
    pub conflicted: bool,
    /// Why it was left: `ancestor_of_successor`; empty when it moved.
    pub skipped: String,
}

/// What a transition's checks found on the repository thread.
#[derive(Clone)]
struct Facts {
    /// The change; `None` for one with no visible commit, named by its id.
    info: Option<ChangeInfo>,
    change: String,
    commit: String,
    superseded_by: Option<ChangeIdHex>,
    destination: Option<String>,
}

/// Checks what needs no repository.
fn check_request(request: &TransitionRequest) -> Result<(), LifecycleError> {
    if reserved(request.to) {
        return Err(LifecycleError::Reserved {
            to: request.to.as_str().to_owned(),
        });
    }
    if !valid_reason(&request.reason) {
        return Err(LifecycleError::InvalidReason);
    }
    let supersede = request.to == LifecycleState::Superseded;
    if supersede == request.superseded_by.trim().is_empty() {
        return Err(LifecycleError::SupersededByRequired);
    }
    if request.to != LifecycleState::Proposed && !request.destination.trim().is_empty() {
        return Err(LifecycleError::InvalidDestination {
            destination: request.destination.clone(),
        });
    }
    if request.revision.trim().is_empty() {
        return Err(RevisionError::Required.into());
    }
    if request.remote.is_some() && !request.device && request.to == LifecycleState::Declined {
        return Err(LifecycleError::RemoteHuman);
    }
    if request.stack && request.to == LifecycleState::Superseded {
        return Err(LifecycleError::StackNotAllowed);
    }
    Ok(())
}

/// The identity a transition records: the remote token's linked one, else
/// the workspace's provenance session's, else the default person identity;
/// with the session.
fn identity_of(
    state: &AppState,
    request: &TransitionRequest,
) -> (Option<String>, Option<String>, Option<String>) {
    identity_for(state, request.workspace.as_ref(), request.remote.as_ref())
}

/// The identity a request records: the remote token's linked one, else
/// the workspace's provenance session's, else the default person identity;
/// as `(id, name, session)`. Shared with the landing service (R3.13).
pub(crate) fn identity_for(
    state: &AppState,
    workspace: Option<&WorkspaceRecord>,
    remote: Option<&(String, String)>,
) -> (Option<String>, Option<String>, Option<String>) {
    let session = workspace.and_then(|workspace| {
        state
            .db
            .live_provenance_session(&workspace.id.as_hex())
            .ok()
            .flatten()
    });
    let id = match remote {
        Some((token, _)) => state
            .db
            .remote_tokens()
            .ok()
            .and_then(|rows| rows.into_iter().find(|row| &row.id == token))
            .and_then(|row| row.identity_id),
        None => session
            .as_ref()
            .and_then(|session| session.identity_id.clone())
            .or_else(|| state.identity.default_id().map(str::to_owned)),
    };
    let name = id
        .as_deref()
        .and_then(|id| state.db.identity(id).ok().flatten())
        .map(|row| row.name);
    (id, name, session.map(|session| session.session_id))
}

/// Moves a change through its lifecycle for a client; see the module docs.
///
/// Runs as its own task, as a workspace move does, so a caller that stops
/// waiting cannot cut it between its operation and its row. `slot` is a
/// remote request's token slot, held until the task, including a
/// supersede's rewrite, ends (#614); `None` for a local caller.
pub async fn transition(
    state: &Arc<AppState>,
    request: TransitionRequest,
    slot: Option<Use>,
) -> Result<TransitionOutcome, LifecycleError> {
    let state = Arc::clone(state);
    let repo = request.repo;
    let span = tracing::Span::current();
    #[cfg(any(test, feature = "testing"))]
    let _caller_gone = crate::testing::transition_caller();
    crate::old_ids::spawn(
        async move {
            // The request's token slot stays held until the transition's
            // work, including a supersede's rewrite, ends (#614).
            let _slot = slot;
            #[cfg(any(test, feature = "testing"))]
            crate::testing::transition_step().await;
            // A stack proposal reads its members' recorded commits: carry
            // them across rewrites below first, so a declined member rebased
            // by one still counts as declined (R3.11, S-245).
            if request.stack
                && request.to == LifecycleState::Proposed
                && let Err(error) = carry::carry(&state, repo, None).await
            {
                tracing::warn!(error = %ErrorChain(&error), "cannot carry proposals before a stack proposal");
            }
            transition_inner(&state, request).await
        }
        .instrument(span),
    )
    .await
    .map_err(|_| LifecycleError::Thread(RepoThreadError::Panicked { id: repo }))?
}

#[expect(
    clippy::too_many_lines,
    reason = "the checks in their order, then the row it records"
)]
#[tracing::instrument(skip_all, fields(repo = %request.repo, to = request.to.as_str()))]
async fn transition_inner(
    state: &Arc<AppState>,
    request: TransitionRequest,
) -> Result<TransitionOutcome, LifecycleError> {
    check_request(&request)?;
    let repo = request.repo;
    let handle = state.manager.handle(repo)?;
    let create_lock = state.manager.repo_lock(repo);
    let shared = Arc::new(create_lock.read_owned().await);
    let lifecycle_lock = state.lifecycle.lock(repo);
    let _held = lifecycle_lock.lock().await;
    // Only a proposal leads to a landing that would rewrite what landed on
    // a destination. Read under the lifecycle lock, which every landing's
    // queued row is written under.
    let destinations = (request.to == LifecycleState::Proposed)
        .then(|| state.db.landing_destinations(repo))
        .transpose()?;

    let resolved = {
        let (request, destinations) = (request.clone(), destinations.clone());
        let manager = Arc::clone(&state.manager);
        handle
            .call_async(move |head| {
                async move { resolve(head, &manager, &request, destinations.as_ref()).await }
                    .boxed_local()
            })
            .await?
    };
    let facts = match resolved {
        Ok(facts) => facts,
        // A recorded change with no visible commit (abandoned outside Reef,
        // or by undoing what made it) can still leave review, by its id.
        Err(error @ LifecycleError::Revision(RevisionError::NotFound { .. }))
            if request.to != LifecycleState::Proposed =>
        {
            hidden_change(state, repo, &request.revision)?.ok_or(error)?
        }
        Err(error) => return Err(error),
    };
    let change = facts.change.clone();
    let current = state.db.lifecycle_row(repo, &change)?;
    let from = state_of_row(current.as_ref());
    if let Some(expected) = request.expected_state
        && expected != from
    {
        return Err(LifecycleError::ExpectedState {
            expected,
            state: from,
        });
    }
    // A proposal keeps its destination unless the request names another,
    // while that bookmark exists.
    let kept = current
        .as_ref()
        .and_then(|row| row.destination.clone())
        .filter(|_| {
            request.to == LifecycleState::Proposed && request.destination.trim().is_empty()
        });
    let destination = match kept {
        Some(kept) => {
            let name = kept.clone();
            let exists = handle
                .call(move |head| jj_lifecycle::local_bookmark_exists(&head.readonly(), &name))
                .await?;
            if exists {
                Some(kept)
            } else {
                facts.destination.clone()
            }
        }
        None => facts.destination.clone(),
    };
    let members = if request.stack
        && let Some(info) = &facts.info
    {
        let bookmark = destination
            .clone()
            .or_else(|| current.as_ref().and_then(|row| row.destination.clone()));
        let head = info.commit_id.clone();
        let user_email = request.user_email.clone();
        let root = request.root.clone();
        let mut below = handle
            .call_async(move |head_repo| {
                async move {
                    stack_below(
                        head_repo,
                        &head,
                        bookmark,
                        &user_email,
                        &root,
                        destinations.as_ref(),
                    )
                    .await
                }
                .boxed_local()
            })
            .await??;
        below.push(facts.clone());
        below
    } else {
        vec![facts.clone()]
    };
    // A member a reviewer declined, or its proposer withdrew, is not put
    // back by proposing a change above it (R3.11, S-245), even when a
    // rewrite below it moved it since.
    let mut still_left = HashMap::new();
    if request.stack && request.to == LifecycleState::Proposed {
        for member in members.iter().filter(|member| member.change != change) {
            if let Some(row) = state.db.lifecycle_row(repo, &member.change)?
                && let Some(left) = dependents::still_left(state, repo, &row, &member.commit).await
            {
                still_left.insert(member.change.clone(), (left, row));
            }
        }
    }
    let mut planned = Vec::with_capacity(members.len());
    for member in &members {
        let is_head = member.change == change;
        let existing = if is_head {
            current.clone()
        } else {
            state.db.lifecycle_row(repo, &member.change)?
        };
        if let Some((left, row)) = still_left.get(&member.change) {
            let links: Vec<dependents::Link> = members
                .iter()
                .map(|member| dependents::Link {
                    change: member.change.clone(),
                    commit: member.commit.clone(),
                    parents: member.info.as_ref().map_or_else(Vec::new, |info| {
                        info.parent_commit_ids
                            .iter()
                            .map(ToString::to_string)
                            .collect()
                    }),
                })
                .collect();
            let at = links
                .iter()
                .position(|link| link.change == member.change)
                .unwrap_or_default();
            let bookmark = destination
                .clone()
                .or_else(|| row.destination.clone())
                .unwrap_or_default();
            return Err(LifecycleError::MemberLeftReview {
                change: member.change.clone(),
                state: *left,
                transition: dependents::left_transition(state, repo, row),
                moves: Some(dependents::move_off(&links, at, &bookmark, |link| {
                    still_left.contains_key(&link.change)
                })),
            });
        }
        let decided = plan_member(
            state,
            &request,
            member,
            existing.as_ref(),
            destination.as_ref(),
            !is_head,
        )?;
        planned.extend(decided.map(|row| Planned { row, owner: None }));
    }
    if planned.is_empty() {
        return Ok(TransitionOutcome {
            lifecycle: current,
            transition: None,
            transitions: Vec::new(),
            op_id: None,
            change: facts.info,
            moved: Vec::new(),
        });
    }
    let verb = planned.last().map_or("propose", |plan| {
        verb(
            plan.row.from_state.parse().unwrap_or(LifecycleState::Draft),
            request.to,
        )
    });
    let mut description = oplog::transition_description(verb, &change);
    if planned.len() > 1 {
        description = format!("{description} (stack of {})", planned.len());
    }
    let mut meta = OpMeta::new(OpKind::Transition, description);
    meta.workspace = request.workspace.as_ref().map(|record| record.id.as_hex());
    meta.agent = request.agent.clone().or_else(|| {
        request
            .workspace
            .as_ref()
            .map(|record| record.owner.clone())
    });
    // A supersede moves the superseded change's dependents onto the
    // superseding change in the same operation (R3.11).
    let mut moved = Vec::new();
    let superseding = match (&facts.info, &facts.superseded_by) {
        (Some(info), Some(successor)) if request.to == LifecycleState::Superseded => {
            Some((info.change_id.clone(), successor.clone()))
        }
        _ => None,
    };
    let recorded = match superseding {
        Some((superseded, successor)) if planned.len() == 1 => {
            let written = supersede_moving(
                state,
                &request,
                &planned[0],
                &meta,
                (&superseded, &successor),
                Arc::clone(&shared),
            )
            .await?;
            moved = written.1;
            match written.0 {
                Some(recorded) => recorded,
                None => record(state, repo, planned, meta).await?,
            }
        }
        _ => record(state, repo, planned, meta).await?,
    };
    let successor = recorded
        .rows
        .iter()
        .find(|row| row.change_id == change)
        .and_then(|row| row.superseded_by.clone())
        .unwrap_or_default();
    carry_moved(state, repo, &successor, &mut moved).await;
    let lifecycle = state.db.lifecycle_row(repo, &change)?;
    tracing::info!(
        change_id = %change,
        from = from.as_str(),
        transitions = recorded.rows.len(),
        op_id = %recorded.op_id,
        "lifecycle transition recorded"
    );
    Ok(TransitionOutcome {
        lifecycle,
        transition: recorded
            .rows
            .iter()
            .find(|row| row.change_id == change)
            .cloned(),
        transitions: recorded.rows,
        op_id: Some(recorded.op_id),
        change: facts.info,
        moved,
    })
}

/// Carries the dependents a supersede by `successor` moved (`moved`) that
/// still apply on it, at once (R3.11), each naming the successor, its
/// children's children too, and marks them carried. The caller holds the
/// lifecycle lock it superseded under, so the carry follower, which the
/// supersede's operation wakes, cannot record a carry first: a dependent
/// `moved` reports as not carried was not carried.
async fn carry_moved(
    state: &Arc<AppState>,
    repo: RepoId,
    successor: &str,
    moved: &mut [MovedDependent],
) {
    let still_apply: Vec<String> = moved
        .iter()
        .filter(|moved| moved.skipped.is_empty() && !moved.conflicted)
        .map(|moved| moved.change.clone())
        .collect();
    if still_apply.is_empty() {
        return;
    }
    state.lifecycle.supersede_carry_hold_point().await;
    let because = Some((successor, DependencyEvent::Superseded));
    let only = Some(still_apply.as_slice());
    match carry::carry_because(state, repo, only, because, carry::Locks::Held).await {
        Ok(carried) => {
            for row in carried.rows {
                if let Some(moved) = moved.iter_mut().find(|moved| moved.change == row.change_id) {
                    moved.carried = true;
                }
            }
        }
        Err(error) => {
            tracing::warn!(error = %ErrorChain(&error), "cannot carry a supersede's dependents now; the carry follower does");
        }
    }
}

/// The transition `request` makes of `member`, whose row is `current`, or
/// `None` when it makes none: a no-op, or a stack member the transition
/// skips (R3.10: a stack proposal skips queued members, a withdrawal or
/// decline those not in review). `below` is true for a stack member other
/// than the revision.
#[expect(
    clippy::too_many_lines,
    reason = "the checks in their order, then the row"
)]
fn plan_member(
    state: &AppState,
    request: &TransitionRequest,
    member: &Facts,
    current: Option<&LifecycleRow>,
    destination: Option<&String>,
    below: bool,
) -> Result<Option<TransitionRow>, LifecycleError> {
    let change = member.change.clone();
    let from = state_of_row(current);
    if request.stack {
        let skipped = match request.to {
            LifecycleState::Proposed => from == LifecycleState::Queued,
            _ => !matches!(from, LifecycleState::Proposed | LifecycleState::Queued),
        };
        if skipped && (below || request.to != LifecycleState::Proposed) {
            return Ok(None);
        }
    }
    let noop = request.to == from
        && !(request.to == LifecycleState::Proposed
            && current.is_some_and(|row| {
                row.commit_id != member.commit || row.destination.as_ref() != destination
            }));
    if request.to != from && !allowed(from, request.to) {
        return Err(LifecycleError::NotAllowed {
            change,
            state: from,
            to: request.to,
        });
    }
    // A verified device's decline is a person's, as the web UI's is
    // (R3.40): it owns no proposal, and declines any.
    let device_decline = request.device && request.to == LifecycleState::Declined;
    if let Some((token, _)) = request.remote.as_ref().filter(|_| !device_decline) {
        let first_proposal =
            request.to == LifecycleState::Proposed && from == LifecycleState::Draft;
        let owner = current.and_then(|row| row.proposed_by_token.as_deref());
        if !first_proposal && owner != Some(token.as_str()) {
            return Err(LifecycleError::RemoteNotOwned { change });
        }
    }
    if noop {
        return Ok(None);
    }
    if request.to == LifecycleState::Proposed
        && let Some(info) = &member.info
    {
        if info.empty {
            return Err(LifecycleError::Empty { change, below });
        }
        if info.conflict {
            return Err(LifecycleError::Conflicted { change });
        }
        if info.divergent {
            return Err(LifecycleError::Divergent { change });
        }
    }
    let repo = request.repo;
    // A new round is one more than any before, so rounds never repeat, even
    // after an undo back to draft.
    let round = if request.to == LifecycleState::Proposed && from != LifecycleState::Proposed {
        state.db.max_round(repo, &change)? + 1
    } else {
        current.map_or(0, |row| row.round)
    };
    let (agent, remote_name, web_session) = caller_parts(request.agent.as_deref());
    let actor = if request.device {
        Actor::Human
    } else if request.remote.is_some() {
        Actor::Agent
    } else {
        request.actor.unwrap_or(if agent.is_some() {
            Actor::Agent
        } else {
            Actor::Human
        })
    };
    let (identity_id, identity_name, session_id) = identity_of(state, request);
    Ok(Some(TransitionRow {
        repo_id: repo,
        id: crate::identity::new_id("trn_"),
        seq: None,
        committed: false,
        change_id: change,
        commit_id: member.commit.clone(),
        from_state: from.as_str().to_owned(),
        to_state: request.to.as_str().to_owned(),
        cause: TransitionCause::Request.as_str().to_owned(),
        round,
        reason: Some(request.reason.clone()).filter(|reason| !reason.is_empty()),
        superseded_by: member.superseded_by.as_ref().map(ToString::to_string),
        destination: destination
            .cloned()
            .or_else(|| current.and_then(|row| row.destination.clone())),
        undoes_operation_id: None,
        undoes_transition_id: None,
        operation_id: None,
        operation_collected: false,
        agent,
        actor: actor.as_str().to_owned(),
        identity_id,
        identity_name,
        session_id,
        remote_token: request.remote.as_ref().map(|(id, _)| id.clone()),
        remote_token_name: request
            .remote
            .as_ref()
            .map(|(_, name)| name.clone())
            .or(remote_name),
        created_at: Timestamp::now(),
        recorded_at: None,
        dependency_change_id: None,
        dependency_event: None,
        web_session,
    }))
}

/// Whether a call is a person's: through the web UI, or declaring `human`,
/// or declaring nothing with no agent name, the same rule as
/// [`Requester::is_person`](crate::landing::Requester) (R3.21). `actor` is
/// the resolved actor, a remote call's already an agent's.
pub(crate) fn person_caller(actor: Option<Actor>, agent: Option<&str>, web: bool) -> bool {
    let actor = actor.unwrap_or(if agent.is_some() {
        Actor::Agent
    } else {
        Actor::Human
    });
    web || actor == Actor::Human
}

/// The parts of a call's marked agent (`oplog::unmark`) a row records: the
/// agent, the remote token's name, and the web UI session.
pub(crate) fn caller_parts(
    marked: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(marked) = marked else {
        return (None, None, None);
    };
    let oplog::Marked { agent, remote, web } = oplog::unmark(marked);
    (
        agent.map(str::to_owned),
        remote.map(|token| token.name),
        web.map(str::to_owned),
    )
}

/// The changes of `head`'s stack below it onto `bookmark` (else
/// `trunk()`'s), bottom first, described (R3.10). An immutable member is
/// refused as an immutable revision is.
async fn stack_below(
    head_repo: &mut crate::repo::RepoHead,
    head: &reef_lib::jj::CommitIdHex,
    bookmark: Option<String>,
    user_email: &str,
    root: &std::path::Path,
    destinations: Option<&Destinations>,
) -> Result<Vec<Facts>, LifecycleError> {
    let repo = head_repo.repo.readonly();
    let bookmark = bookmark
        .filter(|name| jj_lifecycle::local_bookmark_exists(&repo, name))
        .or_else(|| revset::trunk(&repo).map(|trunk| trunk.bookmark))
        .ok_or(LifecycleError::NoDestination)?;
    let destination = land::destination_head(&repo, &bookmark).map_err(stack_error)?;
    let members = land::stack(&repo, head, &destination)
        .await
        .map_err(stack_error)?;
    let scope = RevsetScope {
        workspace: None,
        user_email,
        root,
    };
    let describer = Describer::new(&repo, &scope)?;
    let mut below = Vec::with_capacity(members.len());
    for member in members.iter().filter(|member| &member.commit != head) {
        let info = describer.describe(&member.commit).await?;
        if info.immutable {
            return Err(RewriteError::Immutable(info.commit_id).into());
        }
        refuse_landed(&repo, destinations, &info.commit_id).await?;
        below.push(Facts {
            change: info.change_id.to_string(),
            commit: info.commit_id.to_string(),
            info: Some(info),
            superseded_by: None,
            destination: None,
        });
    }
    Ok(below)
}

/// Refuses `commit` when it has landed on one of `destinations` (#479),
/// given for a proposal: landing it, or a stack above it, elsewhere would
/// rewrite it and move the destination without its gate.
async fn refuse_landed(
    repo: &ReadonlyRepo,
    destinations: Option<&Destinations>,
    commit: &reef_lib::jj::CommitIdHex,
) -> Result<(), LifecycleError> {
    let Some(destinations) = destinations else {
        return Ok(());
    };
    match revset::destination_head(repo, destinations, commit).await? {
        Some(head) => Err(RewriteError::Landed {
            commit_id: commit.clone(),
            head,
        }
        .into()),
        None => Ok(()),
    }
}

/// A stack read's failure as a lifecycle error.
fn stack_error(error: land::LandError) -> LifecycleError {
    match error {
        land::LandError::StackTooLarge { size, max } => LifecycleError::StackTooLarge { size, max },
        land::LandError::DestinationNotFound(destination) => {
            LifecycleError::InvalidDestination { destination }
        }
        other => LifecycleError::Revision(RevisionError::Other(Box::new(other))),
    }
}

/// A transition's checks on the repository thread.
async fn resolve(
    head: &mut crate::repo::RepoHead,
    manager: &crate::workspace::Manager,
    request: &TransitionRequest,
    destinations: Option<&Destinations>,
) -> Result<Facts, LifecycleError> {
    let expected = rewrite::parse_expected(&head.repo.readonly(), &request.expected_commit)?;
    let workspace = request.workspace.as_ref().map(|record| record.id);
    let agent = request.agent.clone().or_else(|| {
        request
            .workspace
            .as_ref()
            .map(|record| record.owner.clone())
    });
    let import = crate::workspace::import_meta(workspace, agent.as_deref());
    let last = crate::workspace::refresh_for_write(head, manager, &import).await?;
    let repo = head.repo.readonly();
    let jj_name = workspace.map(|id| id.jj_workspace_name());
    let scope = RevsetScope {
        workspace: jj_name.as_deref(),
        user_email: &request.user_email,
        root: &request.root,
    };
    let resolved = revset::resolve_revision(&repo, &request.revision, &scope).await?;
    last.refuse_moved(&repo, &resolved.commit_id).await?;
    if let Some(expected) = expected
        && expected != resolved.commit_id
    {
        return Err(RewriteError::Mismatch {
            expected,
            actual: resolved.commit_id,
        }
        .into());
    }
    let describer = Describer::new(&repo, &scope)?;
    let info = describer.describe(&resolved.commit_id).await?;
    // Only a proposal needs a visible commit; a change can leave review by
    // a hidden one.
    if info.hidden && request.to == LifecycleState::Proposed {
        return Err(RewriteError::Hidden(info.commit_id).into());
    }
    if info.immutable {
        return Err(RewriteError::Immutable(info.commit_id).into());
    }
    refuse_landed(&repo, destinations, &info.commit_id).await?;
    let superseded_by = if request.to == LifecycleState::Superseded {
        let invalid = || LifecycleError::InvalidSupersededBy {
            superseded_by: request.superseded_by.clone(),
        };
        let other = revset::resolve_revision(&repo, &request.superseded_by, &scope)
            .await
            .map_err(|_| invalid())?;
        let other_info = describer
            .describe(&other.commit_id)
            .await
            .map_err(|_| invalid())?;
        if other_info.hidden || other_info.change_id == info.change_id {
            return Err(invalid());
        }
        Some(other_info.change_id)
    } else {
        None
    };
    let destination = if request.to == LifecycleState::Proposed {
        let named = request.destination.trim();
        if named.is_empty() {
            Some(
                revset::trunk(&repo)
                    .ok_or(LifecycleError::NoDestination)?
                    .bookmark,
            )
        } else if jj_lifecycle::local_bookmark_exists(&repo, named) {
            Some(named.to_owned())
        } else {
            return Err(LifecycleError::InvalidDestination {
                destination: named.to_owned(),
            });
        }
    } else {
        None
    };
    Ok(Facts {
        change: info.change_id.to_string(),
        commit: info.commit_id.to_string(),
        info: Some(info),
        superseded_by,
        destination,
    })
}

/// The facts of a recorded change that `revision` names by a change id
/// prefix (hex or reverse hex) when it has no visible commit: its recorded
/// commit. `None` when the prefix names no recorded change, or several.
fn hidden_change(
    state: &AppState,
    repo: RepoId,
    revision: &str,
) -> Result<Option<Facts>, LifecycleError> {
    let Some(prefix) = crate::service::operations::change_prefix(revision) else {
        return Ok(None);
    };
    let rows = state.db.lifecycle_page(
        repo,
        &LifecycleFilter {
            changes: vec![prefix],
            ..LifecycleFilter::default()
        },
        None,
        2,
    )?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    Ok(Some(Facts {
        info: None,
        change: row.change_id.clone(),
        commit: row.commit_id.clone(),
        superseded_by: None,
        destination: None,
    }))
}

/// What [`undo`] did.
#[derive(Debug)]
pub struct UndoOutcome {
    /// The operation recording the inverse transitions.
    pub op_id: OperationIdHex,
    /// The changes built on what it took back that it rebased, when it
    /// reverted the view too (R3.26).
    pub dependents: Vec<reef_lib::jj::undo::UndoneDependent>,
}

/// Reverts the transitions the operation `op_id` recorded, each still its
/// change's latest, with inverse transitions in one operation of kind
/// `undo`; see `UndoOperation`. With `view`, the operation also changed the
/// view (a supersede that moved its dependents, R3.11), and the same
/// operation reverts that too, its workspaces following. `remote` is the
/// caller's token id through the remote listener; `actor` is the resolved
/// actor, which each inverse transition records (#244), `record` is the
/// undo's `reef.undo` attribute (R3.26), and `slot` is a remote request's
/// token slot, held until the task, including any rewrite, ends (#614;
/// `None` for a local caller).
#[expect(
    clippy::too_many_arguments,
    reason = "the caller's resolved actor, its undo record and token slot sit beside the operation"
)]
pub async fn undo(
    state: &Arc<AppState>,
    repo: RepoId,
    workspace: Option<WorkspaceRecord>,
    agent: Option<String>,
    remote: Option<(String, String)>,
    (op_id, view): (OperationIdHex, bool),
    actor: Actor,
    undo_attr: oplog::UndoAttr,
    slot: Option<Use>,
) -> Result<UndoOutcome, LifecycleError> {
    let state = Arc::clone(state);
    let span = tracing::Span::current();
    crate::old_ids::spawn(
        async move {
            // The request's token slot stays held until the undo's work,
            // including a rewrite of the view, ends (#614).
            let _slot = slot;
            undo_inner(
                &state,
                repo,
                workspace.as_ref(),
                (agent, remote),
                (&op_id, view),
                actor,
                undo_attr,
            )
            .await
        }
        .instrument(span),
    )
    .await
    .map_err(|_| LifecycleError::Thread(RepoThreadError::Panicked { id: repo }))?
}

/// The inverse transition each row of `op_id` would record, after every
/// refusal an undo of a lifecycle operation makes before it writes: not in
/// this daemon's records, an observed or landing transition, one the change
/// has moved past, and a restore to `queued`. [`undo`] records what it
/// returns; `PlanUndo` (#480) runs it and writes nothing.
#[expect(
    clippy::too_many_lines,
    reason = "the checks per transition, then the inverse rows"
)]
pub(crate) async fn plan_rows(
    state: &AppState,
    repo: RepoId,
    op_id: &OperationIdHex,
    (agent, remote): (Option<&str>, Option<&(String, String)>),
    actor: Actor,
) -> Result<Vec<Planned>, LifecycleError> {
    let refuse = |why| {
        LifecycleError::Undo(UndoError::NotUndoable {
            op: op_id.clone(),
            why,
        })
    };
    let rows = state.db.transitions_of_operation(repo, op_id.as_str())?;
    if rows.is_empty() {
        return Err(refuse(
            "its lifecycle transitions are not in this daemon's records",
        ));
    }
    let (unmarked, remote_name, web) = caller_parts(agent);
    let mut planned = Vec::with_capacity(rows.len());
    for row in &rows {
        if row.cause == TransitionCause::Observed.as_str() {
            return Err(refuse(
                "it records a landing seen on trunk(); move the bookmark back instead",
            ));
        }
        if row.cause == TransitionCause::Landing.as_str() {
            return Err(refuse(match row.to_state.as_str() {
                "queued" => "the landing service queued the change; withdraw the proposal instead",
                "landed" => {
                    "a landing moved its destination; land a revert, or move the bookmark back with jj"
                }
                _ => {
                    "the landing service returned the change to proposed; land it again with `reef land`"
                }
            }));
        }
        let history = state.db.transition_page(
            repo,
            &TransitionFilter {
                changes: vec![row.change_id.clone()],
                ..TransitionFilter::default()
            },
            None,
            usize::MAX,
        )?;
        let history: Vec<&TransitionRow> = history
            .iter()
            .filter(|other| other.change_id == row.change_id)
            .collect();
        if history.first().map(|latest| latest.id.as_str()) != Some(row.id.as_str()) {
            return Err(LifecycleError::Undo(UndoError::Superseded {
                op: op_id.clone(),
                what: format!("change {}'s lifecycle", row.change_id),
            }));
        }
        let previous = history.get(1).copied();
        let to = previous.map_or("draft".to_owned(), |previous| previous.to_state.clone());
        if to == LifecycleState::Queued.as_str() {
            return Err(refuse(
                "it would put the change back in the landing queue, which only the landing service does",
            ));
        }
        // The proposal's owner then: whoever opened the round the restored
        // state belongs to.
        let owner = history[1..]
            .iter()
            .find(|earlier| {
                earlier.to_state == LifecycleState::Proposed.as_str()
                    && earlier.from_state != LifecycleState::Proposed.as_str()
                    && earlier.cause == TransitionCause::Request.as_str()
            })
            .map(|opened| (opened.agent.clone(), opened.remote_token.clone()));
        planned.push(Planned {
            owner: Some(owner.unwrap_or((None, None))),
            row: TransitionRow {
                repo_id: repo,
                id: crate::identity::new_id("trn_"),
                seq: None,
                committed: false,
                change_id: row.change_id.clone(),
                commit_id: previous.map_or_else(|| row.commit_id.clone(), |p| p.commit_id.clone()),
                from_state: row.to_state.clone(),
                to_state: to,
                cause: TransitionCause::Undo.as_str().to_owned(),
                round: previous.map_or(0, |previous| previous.round),
                reason: None,
                superseded_by: previous.and_then(|previous| previous.superseded_by.clone()),
                destination: previous.and_then(|previous| previous.destination.clone()),
                undoes_operation_id: Some(op_id.to_string()),
                undoes_transition_id: Some(row.id.clone()),
                operation_id: None,
                operation_collected: false,
                agent: unmarked.clone(),
                actor: actor.as_str().to_owned(),
                identity_id: None,
                identity_name: None,
                session_id: None,
                remote_token: remote.map(|(id, _)| id.clone()),
                remote_token_name: remote
                    .map(|(_, name)| name.clone())
                    .or_else(|| remote_name.clone()),
                created_at: Timestamp::now(),
                recorded_at: None,
                dependency_change_id: None,
                dependency_event: None,
                web_session: web.clone(),
            },
        });
    }
    // A commit recorded under git is restored as the one it was converted to, as a current
    // pointer is (ADR 0128 decision 16).
    let old = crate::old_ids::of(state, repo)
        .await
        .map_err(|error| LifecycleError::Read(error.message().to_owned()))?;
    if let Some(old) = old {
        for plan in &mut planned {
            let now = old
                .commit(&plan.row.commit_id)
                .map_err(|error| LifecycleError::from(RevisionError::Backend(error)))?;
            if let Some(now) = now {
                plan.row.commit_id = now.protecting();
            }
        }
    }
    Ok(planned)
}

#[tracing::instrument(skip_all, fields(repo = %repo, op_id = %op_id))]
async fn undo_inner(
    state: &AppState,
    repo: RepoId,
    workspace: Option<&WorkspaceRecord>,
    (agent, remote): (Option<String>, Option<(String, String)>),
    (op_id, view): (&OperationIdHex, bool),
    actor: Actor,
    undo_attr: oplog::UndoAttr,
) -> Result<UndoOutcome, LifecycleError> {
    let create_lock = state.manager.repo_lock(repo);
    let shared = Arc::new(create_lock.read_owned().await);
    let lifecycle_lock = state.lifecycle.lock(repo);
    let _held = lifecycle_lock.lock().await;
    let planned = plan_rows(
        state,
        repo,
        op_id,
        (agent.as_deref(), remote.as_ref()),
        actor,
    )
    .await?;
    let agent = agent.or_else(|| workspace.map(|record| record.owner.clone()));
    if view {
        let request = WriteRequest {
            repo,
            workspace: workspace.map(|record| record.id),
            agent,
            write: Write::Undo {
                operation: op_id.to_string(),
                transitions: planned.iter().map(Planned::record).collect(),
                record: undo_attr,
            },
        };
        let (recorded, written) = record_in_write(state, repo, &planned, request, shared).await?;
        return Ok(UndoOutcome {
            op_id: recorded.op_id,
            dependents: written.dependents,
        });
    }
    let mut meta = OpMeta::new(OpKind::Undo, format!("{}{op_id}", oplog::REVERT_PREFIX));
    meta.workspace = workspace.map(|record| record.id.as_hex());
    meta.agent = agent;
    meta.undo = Some(undo_attr);
    let recorded = record(state, repo, planned, meta).await?;
    Ok(UndoOutcome {
        op_id: recorded.op_id,
        dependents: Vec::new(),
    })
}

/// `change`'s lifecycle state in `repo`: DRAFT when it has no row.
pub(crate) fn state_of_change(
    state: &AppState,
    repo: RepoId,
    change: &str,
) -> Result<LifecycleState, LifecycleError> {
    Ok(state_of_row(state.db.lifecycle_row(repo, change)?.as_ref()))
}

/// `AbandonChange`'s check (R3.09): refuses a change in review.
pub fn check_abandon(
    state: &AppState,
    repo: RepoId,
    change: &str,
    divergent: bool,
) -> Result<(), LifecycleError> {
    if divergent {
        return Ok(());
    }
    let row = state.db.lifecycle_row(repo, change)?;
    let current = state_of_row(row.as_ref());
    if matches!(current, LifecycleState::Proposed | LifecycleState::Queued) {
        return Err(LifecycleError::InReview {
            change: change.to_owned(),
            state: current,
        });
    }
    Ok(())
}

/// Records `change` as landed on `trunk()` at `commit` (cause `observed`,
/// actor daemon), unless it is not recorded or already landed.
pub(crate) async fn record_observed(
    state: &AppState,
    repo: RepoId,
    change: &str,
    commit: &str,
    (trunk_bookmark, workspaces): (&str, Vec<String>),
) -> Result<Option<Recorded>, LifecycleError> {
    let create_lock = state.manager.repo_lock(repo);
    let shared = Arc::new(create_lock.read_owned().await);
    let lifecycle_lock = state.lifecycle.lock(repo);
    let _held = lifecycle_lock.lock().await;
    let Some(current) = state.db.lifecycle_row(repo, change)? else {
        return Ok(None);
    };
    let from = state_of_row(Some(&current));
    if from == LifecycleState::Landed {
        return Ok(None);
    }
    let row = TransitionRow {
        repo_id: repo,
        id: crate::identity::new_id("trn_"),
        seq: None,
        committed: false,
        change_id: change.to_owned(),
        commit_id: commit.to_owned(),
        from_state: from.as_str().to_owned(),
        to_state: LifecycleState::Landed.as_str().to_owned(),
        cause: TransitionCause::Observed.as_str().to_owned(),
        round: current.round,
        reason: None,
        superseded_by: None,
        destination: Some(trunk_bookmark.to_owned()),
        undoes_operation_id: None,
        undoes_transition_id: None,
        operation_id: None,
        operation_collected: false,
        agent: None,
        actor: Actor::Daemon.as_str().to_owned(),
        identity_id: None,
        identity_name: None,
        session_id: None,
        remote_token: None,
        remote_token_name: None,
        created_at: Timestamp::now(),
        recorded_at: None,
        dependency_change_id: None,
        dependency_event: None,
        web_session: None,
    };
    let description = oplog::transition_description("land", change);
    if !workspaces.is_empty() {
        // Workspaces on the landed commit get a new change in the operation
        // that records the landing (issue #248).
        let recorded = record_with_new_changes(
            state,
            repo,
            Planned { row, owner: None },
            (description, workspaces),
            shared,
        )
        .await?;
        tracing::info!(change_id = change, op_id = %recorded.op_id, "recorded a landing seen on trunk(), and started new changes on it");
        return Ok(Some(recorded));
    }
    let meta = OpMeta::new(OpKind::Transition, description);
    let recorded = record(state, repo, vec![Planned { row, owner: None }], meta).await?;
    tracing::info!(change_id = change, op_id = %recorded.op_id, "recorded a landing seen on trunk()");
    Ok(Some(recorded))
}

/// [`record`] for an observed landing with Reef workspaces on the landed
/// commit: the transition is written by [`Write::StartOnLanded`], which
/// gives each workspace a new empty change on it in the same operation
/// (issue #248). The caller holds the lifecycle lock; `shared` is the
/// create lock, held shared.
async fn record_with_new_changes(
    state: &AppState,
    repo: RepoId,
    planned: Planned,
    (description, workspaces): (String, Vec<String>),
    shared: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
) -> Result<Recorded, LifecycleError> {
    let write = Write::StartOnLanded {
        workspaces,
        transitions: vec![planned.record()],
        description,
    };
    let request = WriteRequest {
        repo,
        workspace: None,
        agent: None,
        write,
    };
    record_in_write(state, repo, std::slice::from_ref(&planned), request, shared)
        .await
        .map(|(recorded, _)| recorded)
}

/// Records `planned` in the operation `request`'s write makes, which
/// carries their transitions: their pending rows, the write through
/// `Manager::rewrite_held`, then the rows committed. A row with no commit
/// names the commit the write made (a revert's, R3.47), set on its pending
/// row first. The caller holds the lifecycle lock; `shared` is the create
/// lock, held shared.
async fn record_in_write(
    state: &AppState,
    repo: RepoId,
    planned: &[Planned],
    request: WriteRequest,
    shared: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
) -> Result<(Recorded, crate::workspace::Rewritten), LifecycleError> {
    for plan in planned {
        state.db.insert_pending_transition(&plan.row)?;
    }
    let drop_pending = || {
        for plan in planned {
            drop_pending_row(state, repo, &plan.row.id);
        }
    };
    let written = state.manager.rewrite_held(request, shared).await;
    let written = match written {
        Ok(written) => written,
        Err(error) => {
            // Refused before anything was written: the rows go now, so a
            // retry does not leave others. Otherwise the operation may
            // exist: the next start finds it, or drops the rows.
            if before_writing(&error) {
                drop_pending();
            }
            return Err(error.into());
        }
    };
    let Some(op_id) = written
        .op_id
        .as_deref()
        .and_then(|id| id.parse::<OperationIdHex>().ok())
    else {
        // A write with a transition always writes an operation.
        drop_pending();
        return Err(LifecycleError::NotWritten);
    };
    let recorded_at = crate::landing::operation_end(state, repo, op_id.as_str()).await;
    let mut rows = Vec::with_capacity(planned.len());
    for plan in planned {
        let mut row = plan.row.clone();
        if row.commit_id.is_empty()
            && let Some(made) = &written.made
        {
            state
                .db
                .set_pending_transition_commit(repo, &row.id, made.as_str())?;
            made.as_str().clone_into(&mut row.commit_id);
        }
        rows.extend(commit_written_transition(
            state,
            repo,
            (&row, plan.owner.as_ref()),
            op_id.as_str(),
            recorded_at,
        )?);
    }
    Ok((Recorded { op_id, rows }, written))
}

/// A supersede of `superseded` by `successor` that moves its dependents
/// (the mutable children of its visible commit, with their descendants)
/// onto the successor's visible commit, with the transition, in one
/// operation of kind `transition` (R3.11, ADR 0084). Their workspaces
/// follow as for any rebase; dependents whose own diff still applies are
/// carried right after. `None` when it has none to move.
///
/// Both changes are named by change id, here and in the write, and read
/// in the job that uses them: a snapshot of either one's workspace may
/// rewrite its commit at any point, and the dependents are the children of
/// the commit the change has then.
async fn supersede_moving(
    state: &AppState,
    request: &TransitionRequest,
    planned: &Planned,
    meta: &OpMeta,
    (superseded, successor): (&ChangeIdHex, &ChangeIdHex),
    shared: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
) -> Result<(Option<Recorded>, Vec<MovedDependent>), LifecycleError> {
    let repo = request.repo;
    let handle = state.manager.handle(repo)?;
    let destinations = state.db.landing_destinations(repo)?;
    let (from, to) = (superseded.clone(), successor.clone());
    let read = handle
        .call_async(move |head| {
            async move {
                let repo = head.repo.readonly();
                // A successor with no visible commit leaves no dependent
                // where it is by descending from it: the rebase onto it
                // is refused, and reports them all.
                let onto = reef_lib::jj::assignment::visible_commit(&repo, &to)
                    .await
                    .map_err(|error| LifecycleError::Read(ErrorChain(&error).to_string()))?
                    .map(|visible| visible.commit);
                reef_lib::jj::rebase::children_of(&repo, &from, onto.as_ref(), &destinations)
                    .await
                    .map_err(|error| LifecycleError::Read(ErrorChain(&error).to_string()))
            }
            .boxed_local()
        })
        .await??;
    let (moves, stays) = read;
    let skipped = |changes: &[ChangeIdHex], why: &str| -> Vec<MovedDependent> {
        changes
            .iter()
            .map(|change| MovedDependent {
                change: change.to_string(),
                commit: String::new(),
                carried: false,
                conflicted: false,
                skipped: why.to_owned(),
            })
            .collect()
    };
    let mut dependents = skipped(&stays, "ancestor_of_successor");
    if moves.is_empty() {
        return Ok((None, dependents));
    }
    let description = format!(
        "{} (moved {} {} onto change {})",
        meta.description,
        moves.len(),
        if moves.len() == 1 {
            "dependent"
        } else {
            "dependents"
        },
        successor
    );
    let write = Write::Rebase {
        // Both by change, resolved when the write plans: either one's
        // workspace may snapshot in between.
        revision: superseded.reverse_hex(),
        onto: successor.reverse_hex(),
        mode: reef_lib::jj::rebase::RebaseMode::Children,
        expected: String::new(),
        remote: None,
        transitions: vec![planned.record()],
        description,
    };
    let write_request = WriteRequest {
        repo,
        workspace: request.workspace.as_ref().map(|record| record.id),
        agent: meta.agent.clone(),
        write,
    };
    let (recorded, written) = match record_in_write(
        state,
        repo,
        std::slice::from_ref(planned),
        write_request,
        shared,
    )
    .await
    {
        Ok(written) => written,
        // The rebase was refused before anything was written (a
        // divergent change among them, too many to move): the supersede
        // is recorded alone, and the dependents are reported where they
        // are.
        Err(LifecycleError::Manager(error)) if before_writing(&error) => {
            tracing::warn!(error = %ErrorChain(&error), "a supersede could not move its dependents; recording it alone");
            dependents.extend(skipped(&moves, "rebase_refused"));
            return Ok((None, dependents));
        }
        Err(error) => return Err(error),
    };
    if let Some(outcome) = &written.rebase {
        for change in &outcome.rebased.changes {
            dependents.push(MovedDependent {
                change: change.change_id.to_string(),
                commit: change.new_commit_id.to_string(),
                carried: false,
                conflicted: change.conflicted,
                skipped: String::new(),
            });
        }
    }
    Ok((Some(recorded), dependents))
}

/// Whether `error` refused a write before it wrote anything.
fn before_writing(error: &ManagerError) -> bool {
    match error {
        ManagerError::Rewrite(error) => !matches!(error, RewriteError::Commit(_)),
        ManagerError::Rebase(error) => !matches!(
            error,
            reef_lib::jj::rebase::RebaseError::Commit(_)
                | reef_lib::jj::rebase::RebaseError::CheckOut(_)
        ),
        ManagerError::Revert(error) => {
            !matches!(error, reef_lib::jj::revert::RevertError::Commit(_))
        }
        ManagerError::RewriteSnapshot { .. }
        | ManagerError::Revision(_)
        | ManagerError::NotLoaded(_)
        | ManagerError::RepoNotOpen(_)
        | ManagerError::RepoGone { .. } => true,
        _ => false,
    }
}

fn drop_pending_row(state: &AppState, repo: RepoId, id: &str) {
    if let Err(error) = state.db.delete_pending_transition(repo, id) {
        tracing::warn!(error = %ErrorChain(&error), "cannot drop a pending transition; the next start does");
    }
}

/// At start, before the socket serves: commits every pending transition
/// whose operation exists, and drops the others. A repository that is not
/// open keeps its pending rows for the next start.
pub(crate) async fn resolve_pending(state: &AppState) {
    let pending = match state.db.pending_transitions() {
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(error = %ErrorChain(&error), "cannot read pending lifecycle transitions");
            return;
        }
    };
    let mut by_repo: HashMap<RepoId, Vec<TransitionRow>> = HashMap::new();
    for row in pending {
        by_repo.entry(row.repo_id).or_default().push(row);
    }
    for (repo, rows) in by_repo {
        let Some(handle) = state.repos.get(repo) else {
            continue;
        };
        let ids: BTreeSet<String> = rows.iter().map(|row| row.id.clone()).collect();
        let oldest = rows
            .iter()
            .map(|row| row.created_at)
            .min()
            .unwrap_or(Timestamp(0));
        let not_before = (std::time::UNIX_EPOCH
            + Duration::from_millis(u64::try_from(oldest.0).unwrap_or(0)))
        .checked_sub(PENDING_SLACK)
        .unwrap_or(std::time::UNIX_EPOCH);
        let found = handle
            .call_async(move |head| {
                async move {
                    let repo = head.refresh().await?;
                    Ok::<_, LifecycleError>(
                        jj_lifecycle::find_transitions(&repo, &ids, not_before).await?,
                    )
                }
                .boxed_local()
            })
            .await;
        let found = match found {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => {
                tracing::warn!(%repo, error = %ErrorChain(&error), "cannot look for pending transitions' operations");
                continue;
            }
            Err(error) => {
                tracing::warn!(%repo, error = %ErrorChain(&error), "cannot look for pending transitions' operations");
                continue;
            }
        };
        let (mut committed, mut dropped) = (0, 0);
        for mut row in rows {
            let outcome = match found.get(&row.id) {
                Some(op) => {
                    let recorded_at = Timestamp::from(op.end);
                    if row.commit_id.is_empty() && !op.commit.is_empty() {
                        if let Err(error) = state
                            .db
                            .set_pending_transition_commit(repo, &row.id, &op.commit)
                        {
                            tracing::warn!(%repo, transition = %row.id, error = %ErrorChain(&error), "cannot set a pending transition's commit");
                        }
                        row.commit_id.clone_from(&op.commit);
                    }
                    state
                        .db
                        .lifecycle_row(repo, &row.change_id)
                        .and_then(|existing| {
                            // Committed late: its state change applies only
                            // if nothing moved the change since; the row is
                            // kept for the record either way.
                            let update = if row.from_state == state_of_row(existing.as_ref()).as_str() {
                                update_for(&row, existing.as_ref(), recorded_at, None)
                            } else {
                                tracing::warn!(%repo, transition = %row.id, "a transition committed late no longer applies; recorded, state unchanged");
                                LifecycleUpdate::Keep
                            };
                            state.db.commit_transition(
                                repo,
                                &row.id,
                                op.op_id.as_str(),
                                recorded_at,
                                &update,
                            )
                        })
                        .map(|_| committed += 1)
                }
                None => state
                    .db
                    .delete_pending_transition(repo, &row.id)
                    .map(|()| dropped += 1),
            };
            if let Err(error) = outcome {
                tracing::warn!(%repo, transition = %row.id, error = %ErrorChain(&error), "cannot resolve a pending transition");
            }
        }
        tracing::info!(%repo, committed, dropped, "resolved pending lifecycle transitions");
    }
}

/// GC's step after its jj step: maps the operation ids of `repo`'s
/// transitions through the rewrite (old to new), marking those it dropped.
pub(crate) fn map_operations(
    state: &AppState,
    repo: RepoId,
    rewritten: &[(OperationIdHex, OperationIdHex)],
) {
    let map: HashMap<String, String> = rewritten
        .iter()
        .map(|(old, new)| (old.to_string(), new.to_string()))
        .collect();
    match state.db.map_transition_operations(repo, &map) {
        Ok((mapped, collected)) if mapped + collected > 0 => {
            tracing::info!(%repo, mapped, collected, "mapped lifecycle transitions' operation ids");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot map lifecycle transitions' operation ids");
        }
    } // Landings' operations follow the same rewrite (R3.13).
    match state.db.map_landing_operations(repo, &map) {
        Ok((mapped, collected)) if mapped + collected > 0 => {
            tracing::info!(%repo, mapped, collected, "mapped landings' operation ids");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot map landings' operation ids");
        }
    }
    // And pushes' (R3.17).
    if let Err(error) = state.db.map_push_operations(repo, &map) {
        tracing::warn!(%repo, error = %ErrorChain(&error), "cannot map landing pushes' operation ids");
    }
    // And batches' (R3.14).
    match state.db.map_batch_operations(repo, &map) {
        Ok((mapped, collected)) if mapped + collected > 0 => {
            tracing::info!(%repo, mapped, collected, "mapped batches' operation ids");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot map batches' operation ids");
        }
    }
}

/// A `ListProposals` page: rows matching `filter` after `after`.
pub fn proposals(
    state: &AppState,
    repo: RepoId,
    filter: &LifecycleFilter,
    after: Option<(Timestamp, String)>,
    limit: usize,
) -> Result<Vec<LifecycleRow>, LifecycleError> {
    Ok(state.db.lifecycle_page(repo, filter, after, limit)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // R3.09 test 2: the transition table.
    #[test]
    fn the_table() {
        use LifecycleState as S;
        let allowed_pairs = [
            (S::Draft, S::Proposed),
            (S::Withdrawn, S::Proposed),
            (S::Declined, S::Proposed),
            (S::Proposed, S::Proposed),
            (S::Proposed, S::Withdrawn),
            (S::Queued, S::Withdrawn),
            (S::Proposed, S::Declined),
            (S::Queued, S::Declined),
            (S::Proposed, S::Superseded),
            (S::Queued, S::Superseded),
        ];
        for from in LifecycleState::ALL {
            for to in LifecycleState::ALL {
                assert_eq!(
                    allowed(from, to),
                    allowed_pairs.contains(&(from, to)),
                    "{from} -> {to}"
                );
            }
        }
        for state in [S::Landed, S::Superseded] {
            assert!(LifecycleState::ALL.iter().all(|to| !allowed(state, *to)));
        }
        assert!(reserved(S::Queued) && reserved(S::Landed) && reserved(S::Draft));
        assert!(!reserved(S::Proposed));
        assert_eq!(verb(S::Draft, S::Proposed), "propose");
        assert_eq!(verb(S::Queued, S::Proposed), "dequeue");
        assert_eq!(verb(S::Queued, S::Landed), "land");
    }

    #[test]
    fn reasons() {
        assert!(valid_reason("line one\n\tline two"));
        assert!(valid_reason(&"x".repeat(MAX_REASON_BYTES)));
        assert!(!valid_reason(&"x".repeat(MAX_REASON_BYTES + 1)));
        assert!(!valid_reason("bell \u{7}"));
        assert!(!valid_reason("csi \u{9b}"));
    }

    #[test]
    fn every_refusal_has_a_reason() {
        let errors = [
            LifecycleError::TargetRequired,
            LifecycleError::Reserved {
                to: "queued".into(),
            },
            LifecycleError::NotAllowed {
                change: "ab".into(),
                state: LifecycleState::Landed,
                to: LifecycleState::Proposed,
            },
            LifecycleError::ExpectedState {
                expected: LifecycleState::Draft,
                state: LifecycleState::Proposed,
            },
            LifecycleError::InvalidReason,
            LifecycleError::InvalidDestination {
                destination: "x".into(),
            },
            LifecycleError::NoDestination,
            LifecycleError::SupersededByRequired,
            LifecycleError::InvalidSupersededBy {
                superseded_by: "x".into(),
            },
            LifecycleError::Empty {
                change: "ab".into(),
                below: false,
            },
            LifecycleError::StackTooLarge { size: 33, max: 32 },
            LifecycleError::StackNotAllowed,
            LifecycleError::Conflicted {
                change: "ab".into(),
            },
            LifecycleError::Divergent {
                change: "ab".into(),
            },
            LifecycleError::InReview {
                change: "ab".into(),
                state: LifecycleState::Proposed,
            },
            LifecycleError::RemoteNotOwned {
                change: "ab".into(),
            },
            LifecycleError::RemoteHuman,
        ];
        for error in errors {
            let status = crate::error::status(error);
            let detail = reef_api::error::detail(&status).unwrap();
            assert!(!detail.reason.is_empty(), "{status:?}");
        }
    }
}
