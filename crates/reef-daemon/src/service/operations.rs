//! `reef.api.v1.OperationService`: `ListOperations` and `GetOperation`
//! (R2.02), `UndoOperation` (R2.03, through
//! [`crate::workspace::Manager::rewrite`]), and `SubscribeOperations`
//! (R2.09), which resolves its start here and streams from a
//! [`crate::subscribe`] session.
//!
//! Operation reads never reload the repository and never merge concurrent
//! operation heads: they walk from the heads the op heads store lists, or
//! from `at_operation` (R2.12). A page token pins those heads, and its cursor is `<examined>:<id>`: how
//! many operations the walk has taken so far and the last one's id, which
//! the next page checks after skipping as many.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use futures::Stream;
use prost::Message as _;
use reef_api::v1::operation_service_server::OperationService;
use reef_api::v1::subscribe_operations_request::Start as StartAt;
use reef_api::v1::{
    self, GetOperationRequest, GetOperationResponse, ListOperationsRequest, ListOperationsResponse,
    PlanUndoRequest, PlanUndoResponse, StartUndoRequest, StartUndoResponse,
    SubscribeOperationsRequest, SubscribeOperationsResponse, UndoOperationRequest,
    UndoOperationResponse,
};
use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::effects::OpEffects;
use reef_lib::jj::oplog::{self, Frontier, OpEntry, OpLookupError};
use reef_lib::jj::{OperationIdHex, ReadonlyRepo};
use tonic::{Request, Response, Status};

use super::convert;
use super::op_filter::OpMatcher;
use super::page::{MAX_PAGE_BYTES, PageRequest};
use super::reading::{Records, bad_token, target};
use crate::daemon::AppState;
use crate::error::status;
use crate::model::{RepoId, WorkspaceState};
use crate::read::{PinnedGone, Reads, Stop};
use crate::subscribe::broker::BrokerSource;
use crate::subscribe::events::RepoView;
use crate::subscribe::feed::LogSource;
use crate::subscribe::session::{self, Position, Source as SessionSource};
use crate::subscribe::{SubscribeError, cursor};

/// Operations a page examines at most.
const MAX_EXAMINED: usize = 10_000;
/// Uncached effects a page computes at most for a `changes` filter.
const MAX_EFFECTS_COMPUTED: usize = 200;

const LIST_OPERATIONS: &str = "/reef.api.v1.OperationService/ListOperations";

/// Serves `OperationService`.
#[derive(Debug)]
pub struct OperationsHandler {
    state: Arc<AppState>,
}

impl OperationsHandler {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> OperationsHandler {
        OperationsHandler { state }
    }
}

type SubscribeOperationsStream =
    Pin<Box<dyn Stream<Item = Result<SubscribeOperationsResponse, Status>> + Send>>;

/// A `filter.changes` value that is not a change id prefix: reason
/// `INVALID_CHANGE_ID`.
#[derive(Debug, thiserror::Error)]
#[error("{change:?} is not a change id prefix in hex or reverse hex")]
pub struct InvalidChangeFilter {
    /// The value.
    pub change: String,
}

impl Classify for InvalidChangeFilter {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// The operation `text` names when it records comment events (R3.12),
/// which no undo reverts; `None` otherwise.
async fn comment_operation(target: &super::reading::Target, text: &str) -> Option<OpEntry> {
    use futures::FutureExt as _;
    let text = text.to_owned();
    target
        .handle
        .call_async(move |head| {
            async move {
                let repo = head.refresh().await.ok()?;
                reef_lib::jj::comments::comment_operation(&repo, &text).await
            }
            .boxed_local()
        })
        .await
        .ok()
        .flatten()
}

/// The operation `text` names, as the undo resolves it: every channel
/// undoes this entry's full id, and a web undo's passkey touch approves it
/// (R3.26, R3.47).
async fn operation_entry(target: &super::reading::Target, text: &str) -> Result<OpEntry, Status> {
    use futures::FutureExt as _;
    let text = text.to_owned();
    target
        .handle
        .call_async(move |head| {
            async move {
                let repo = head.refresh().await.map_err(status)?;
                let operation = oplog::resolve_operation(&repo, &text)
                    .await
                    .map_err(status)?;
                Ok::<_, Status>(oplog::entry(&operation))
            }
            .boxed_local()
        })
        .await
        .map_err(status)?
}

/// The operation `text` names when it records lifecycle transitions
/// (R3.09), which the daemon undoes in its own records, with whether it also
/// changed the view (R3.11); `None` otherwise, including when it does not
/// resolve (the view's undo reports that).
async fn lifecycle_operation(
    target: &super::reading::Target,
    text: &str,
) -> Option<(OpEntry, bool)> {
    use futures::FutureExt as _;
    let text = text.to_owned();
    target
        .handle
        .call_async(move |head| {
            async move {
                let repo = head.refresh().await.ok()?;
                reef_lib::jj::lifecycle::transition_operation(&repo, &text).await
            }
            .boxed_local()
        })
        .await
        .ok()
        .flatten()
}

/// The marks an undo's caller carries: its agent, a remote token, or the web
/// UI session whose call recorded it (R3.31).
#[derive(Clone, Copy)]
struct Marks<'a> {
    agent: Option<&'a str>,
    remote: Option<&'a crate::remote::Caller>,
    web: Option<&'a str>,
}

impl Marks<'_> {
    /// The remote token's id and name, as a transition row records them.
    fn token(&self) -> Option<(String, String)> {
        self.remote
            .map(|caller| (caller.token_id.clone(), caller.token_name.clone()))
    }
}

/// Who asks to undo `target`'s operation (R3.26): a web page or a person
/// with no agent name, a remote listener's token, or an agent naming its
/// workspace. `name` is the unmarked agent a record states.
fn undo_caller(
    target: &super::reading::Target,
    marks: &Marks<'_>,
    declared: Option<crate::lifecycle::Actor>,
) -> (crate::undo::scope::UndoCaller, Option<String>) {
    use crate::undo::scope::UndoCaller;
    let (name, _, web) = crate::lifecycle::caller_parts(marks.agent);
    let caller = if web.is_some() {
        // A web undo is a person's, with its touch checked separately.
        UndoCaller::Person
    } else if let Some((id, _)) = &marks.token() {
        // Through the remote listener the caller is its token's, whatever
        // it declares.
        UndoCaller::Token {
            id: id.clone(),
            workspace: target.workspace.as_ref().map(|record| record.id),
        }
    } else if crate::lifecycle::person_caller(declared, name.as_deref(), false) {
        UndoCaller::Person
    } else {
        UndoCaller::Agent {
            workspace: target.workspace.as_ref().map(|record| record.id),
        }
    };
    (caller, name)
}

/// What `UndoOperation` would refuse before it writes (#480), in its own
/// order: comments, who may undo it (R3.26), the inverse rows of a lifecycle
/// operation, and the view's revert. Writes nothing.
async fn plan_undo(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    entry: &OpEntry,
    caller: &crate::undo::scope::UndoCaller,
    marks: &Marks<'_>,
) -> Result<(), Status> {
    if let Some(entry) = comment_operation(target, &entry.id.to_string()).await {
        return Err(status(reef_lib::jj::undo::UndoError::NotUndoable {
            op: entry.id,
            why: "it records comments; cancel an instruction with `reef comment cancel` instead",
        }));
    }
    let owner = crate::undo::scope::OpOwner::of(entry);
    let facts = crate::undo::scope::facts(state, &owner, caller).map_err(status)?;
    crate::undo::scope::check(&entry.id.to_string(), &owner, caller, &facts)
        .map_err(|refusal| status(refusal.in_repo(target.repo.id)))?;
    let lifecycle = lifecycle_operation(target, &entry.id.to_string()).await;
    if let Some((_, view)) = &lifecycle {
        let token = marks.token();
        crate::lifecycle::plan_rows(
            state,
            target.repo.id,
            &entry.id,
            (marks.agent, token.as_ref()),
            match caller {
                crate::undo::scope::UndoCaller::Person => crate::lifecycle::Actor::Human,
                _ => crate::lifecycle::Actor::Agent,
            },
        )
        .await
        .map_err(status)?;
        if !view {
            return Ok(());
        }
    }
    // The view's revert, as `Write::Undo` plans it, with what landings
    // recorded (S-348).
    let head = state.reads.loaded(&target.handle).await.map_err(status)?;
    let landings = state.db.undo_landings(target.repo.id).map_err(status)?;
    let with_transitions = lifecycle.is_some();
    let op_id = entry.id.clone();
    let plan = state
        .reads
        .run(&target.handle, move || async move {
            reef_lib::jj::undo::check_revert(&head, &op_id, with_transitions, &landings)
                .await
                .map_err(status)
        })
        .await
        .map_err(status)?;
    plan.map(|_| ())
}

/// Whether `error` is one of an undo's refusals, which `PlanUndo` answers as
/// data, rather than a failure to read.
fn refusal_of(error: &Status) -> bool {
    use reef_api::error as reason;
    crate::error::detail_of(error).is_some_and(|detail| {
        [
            reason::OPERATION_SUPERSEDED,
            reason::OPERATION_NOT_UNDOABLE,
            reason::OPERATION_NOT_IN_HISTORY,
            reason::OPERATION_NOT_OWNED,
        ]
        .contains(&detail.reason.as_str())
    })
}

/// What an undo wrote: its response, its own operation, and the changes it
/// rebased because they were built on what it took back.
struct UndoneWrite {
    response: UndoOperationResponse,
    operation_id: Option<String>,
    dependents: Vec<reef_lib::jj::undo::UndoneDependent>,
}

/// `UndoOperation` of an operation that recorded lifecycle transitions
/// (R3.09): the named workspace snapshotted first, as every undo does, then
/// the inverse transitions, with the view reverted too when the operation
/// changed it (`view`, R3.11).
#[expect(
    clippy::too_many_arguments,
    reason = "the caller's resolved actor and undo record sit beside the operation and its token slot"
)]
async fn undo_transitions(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    agent: Option<String>,
    remote: Option<(String, String)>,
    (entry, view): (&OpEntry, bool),
    actor: crate::lifecycle::Actor,
    record: oplog::UndoAttr,
    slot: Option<crate::remote::tokens::Use>,
) -> Result<UndoneWrite, Status> {
    let snapshot = super::reading::snapshot_first(
        state,
        target,
        true,
        std::time::Instant::now(),
        agent.clone(),
        slot.clone(),
    )
    .await?
    .operation;
    let undone = crate::lifecycle::undo(
        state,
        target.repo.id,
        target.workspace.clone(),
        agent.clone(),
        remote,
        (entry.id.clone(), view),
        actor,
        record,
        slot,
    )
    .await
    .map_err(status)?;
    let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
    let owner = target
        .workspace
        .as_ref()
        .map(|record| record.owner.as_str());
    let op_id = undone.op_id.to_string();
    let operation = super::written_operation(
        state,
        target.repo.id,
        Some(op_id.as_str()),
        convert::Written {
            kind: v1::OperationKind::Undo,
            snapshot: None,
            workspace: workspace_id.as_deref(),
            agent: agent.as_deref().or(owner).unwrap_or_default(),
        },
    )
    .await?;
    Ok(UndoneWrite {
        response: UndoOperationResponse {
            operation,
            snapshot,
            undone_operation_id: entry.id.to_string(),
            dependents: Vec::new(),
        },
        operation_id: Some(op_id),
        dependents: undone.dependents,
    })
}

/// Whether an undo's error is one of its refusals, all made before it
/// writes its undo operation; any other error may come after it.
fn refused_before_writing(error: &Status) -> bool {
    use reef_api::error as reason;
    crate::error::detail_of(error).is_some_and(|detail| {
        [
            reason::OPERATION_SUPERSEDED,
            reason::OPERATION_NOT_UNDOABLE,
            reason::OPERATION_NOT_IN_HISTORY,
            reason::OPERATION_NOT_OWNED,
            reason::SNAPSHOT_FAILED,
        ]
        .contains(&detail.reason.as_str())
    })
}

/// `UndoOperation` of `operation_id`, a full id once a web undo's touch
/// was checked over it: comments refused, transitions undone in the
/// daemon's records, anything else reverted in the view.
#[expect(
    clippy::too_many_arguments,
    reason = "the caller's resolved actor and undo record sit beside the operation and its token slot"
)]
async fn undo_now(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    agent: Option<String>,
    remote: Option<(String, String)>,
    operation_id: String,
    actor: crate::lifecycle::Actor,
    record: oplog::UndoAttr,
    slot: Option<crate::remote::tokens::Use>,
) -> Result<UndoneWrite, Status> {
    if let Some(entry) = comment_operation(target, &operation_id).await {
        // A delivered instruction cannot be unsent, nor a note unsaid
        // (R3.12).
        return Err(status(reef_lib::jj::undo::UndoError::NotUndoable {
            op: entry.id,
            why: "it records comments; cancel an instruction with `reef comment cancel` instead",
        }));
    }
    if let Some((entry, view)) = lifecycle_operation(target, &operation_id).await {
        return undo_transitions(
            state,
            target,
            agent,
            remote,
            (&entry, view),
            actor,
            record,
            slot,
        )
        .await;
    }
    let write = crate::workspace::Write::Undo {
        operation: operation_id,
        transitions: Vec::new(),
        record,
    };
    let (rewritten, operation) = super::changes::write_change(
        state,
        target,
        agent.clone(),
        slot,
        write,
        v1::OperationKind::Undo,
    )
    .await?;
    let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
    let owner = target
        .workspace
        .as_ref()
        .map(|record| record.owner.as_str());
    let snapshot = super::written_operation(
        state,
        target.repo.id,
        rewritten.snapshot_op_id.as_deref(),
        convert::Written {
            kind: v1::OperationKind::Snapshot,
            snapshot: Some(crate::snapshot::SnapshotKind::Explicit),
            workspace: workspace_id.as_deref(),
            agent: agent.as_deref().or(owner).unwrap_or_default(),
        },
    )
    .await?;
    Ok(UndoneWrite {
        response: UndoOperationResponse {
            operation,
            snapshot,
            undone_operation_id: rewritten
                .undone
                .map(|id| id.to_string())
                .unwrap_or_default(),
            dependents: Vec::new(),
        },
        operation_id: rewritten.op_id.clone(),
        dependents: rewritten.dependents,
    })
}

/// A change id prefix in hex: hex as given, reverse hex (`z` to `k`)
/// converted; `None` for anything else.
pub(crate) fn change_prefix(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Some(text.to_owned());
    }
    text.bytes()
        .map(|b| match b {
            b'k'..=b'z' => char::from_digit(u32::from(b'z' - b), 16),
            _ => None,
        })
        .collect()
}

/// A `google.protobuf.Timestamp` as a [`SystemTime`]; `None` when unset or
/// out of range.
fn system_time(timestamp: Option<&prost_types::Timestamp>) -> Option<SystemTime> {
    let timestamp = timestamp?;
    let nanos = std::time::Duration::from_nanos(u64::try_from(timestamp.nanos).ok()?);
    let seconds = std::time::Duration::from_secs(timestamp.seconds.unsigned_abs());
    let whole = if timestamp.seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(seconds)?
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(seconds)?
    };
    whole.checked_add(nanos)
}

/// An `ended_at_or_before` that is not a time.
#[derive(Debug, thiserror::Error)]
#[error("ended_at_or_before is not a valid time: nanos out of range, or too far from 1970")]
pub struct TimeOutOfRange;

impl Classify for TimeOutOfRange {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// The newest operation of `repo` that ended at or before `at`, walking
/// from the operation `from` names, or from the op heads when it is empty
/// (R2.12). Runs on the blocking pool.
async fn locate(
    head: &Arc<ReadonlyRepo>,
    repo: RepoId,
    from: &str,
    at: SystemTime,
) -> Result<reef_lib::jj::Operation, Status> {
    use super::at_operation::{ReplayError, locate_budget, walk_status};
    let start = if from.trim().is_empty() {
        Vec::new()
    } else {
        let operation = oplog::resolve_operation(head, from).await.map_err(status)?;
        vec![oplog::entry(&operation).id]
    };
    let budget = locate_budget();
    match oplog::locate(head, &start, at, budget)
        .await
        .map_err(|error| walk_status(repo, error))?
    {
        oplog::Located::Found(operation) => Ok(operation),
        oplog::Located::BeforeRetained { oldest_end } => Err(status(ReplayError::NotRetained {
            oldest_at: oldest_end.into(),
        })),
        oplog::Located::Exhausted { examined_to } => Err(status(ReplayError::TooFarBack {
            repo,
            examined_to: examined_to.into(),
            examined: budget,
        })),
    }
}

/// One operation a page returns.
struct Listed {
    entry: OpEntry,
    effects: Option<OpEffects>,
    /// Operations the walk had taken when it took this one.
    examined: usize,
}

/// What the blocking walk found.
struct WalkPage {
    listed: Vec<Listed>,
    /// Operations taken in all, skipped ones included.
    examined: usize,
    /// The last one taken.
    last: Option<String>,
    /// More operations follow.
    more: bool,
    /// The last operation skipped, to check the token against.
    last_skipped: Option<OperationIdHex>,
}

/// One page's walk, run on the blocking pool.
struct Walk {
    reads: Arc<Reads>,
    repo: RepoId,
    head: Arc<ReadonlyRepo>,
    heads: Vec<OperationIdHex>,
    skip: usize,
    limit: usize,
    filter: OpMatcher,
    ended_after: Option<SystemTime>,
    ended_before: Option<SystemTime>,
    owners: HashMap<String, String>,
    include_effects: bool,
    stop: Stop,
}

impl Walk {
    /// Whether the filter keeps `entry`, given its effects when the filter
    /// names changes.
    fn keeps(&self, entry: &OpEntry) -> bool {
        if self.ended_before.is_some_and(|before| entry.end >= before) {
            return false;
        }
        self.filter
            .keeps(entry, |id| self.owners.get(id).map(String::as_str))
    }

    async fn run(self) -> Result<WalkPage, OpLookupError> {
        let mut page = WalkPage {
            listed: Vec::new(),
            examined: self.skip,
            last: None,
            more: false,
            last_skipped: None,
        };
        let mut computed = 0;
        let walk = oplog::walk_from(&self.head, &self.heads, self.skip, async |operation| {
            let budget_spent = page.examined - self.skip >= MAX_EXAMINED
                || (self.filter.names_changes() && computed == MAX_EFFECTS_COMPUTED);
            if page.listed.len() == self.limit || budget_spent || self.stop.requested() {
                page.more = true;
                return ControlFlow::Break(());
            }
            let entry = oplog::entry(operation);
            if self.ended_after.is_some_and(|after| entry.end <= after) {
                // The walk emits in descending end time on one clock.
                return ControlFlow::Break(());
            }
            page.examined += 1;
            page.last = Some(entry.id.to_string());
            if !self.keeps(&entry) {
                return ControlFlow::Continue(());
            }
            let mut effects = None;
            if self.filter.names_changes() {
                computed += 1;
                effects = self.reads.effects(self.repo, &self.head, operation).await;
                if !self.filter.touches(&entry, effects.as_ref()) {
                    return ControlFlow::Continue(());
                }
            }
            if self.include_effects && effects.is_none() {
                effects = self.reads.effects(self.repo, &self.head, operation).await;
            }
            page.listed.push(Listed {
                entry,
                effects: effects.filter(|_| self.include_effects),
                examined: page.examined,
            });
            ControlFlow::Continue(())
        })
        .await?;
        page.last_skipped = walk.last_skipped;
        Ok(page)
    }
}

/// Where a page of the log starts.
struct Start {
    heads: Vec<OperationIdHex>,
    skip: usize,
    /// The id the skip must end on; empty when nothing is skipped.
    expected: String,
}

impl Start {
    fn of_token(pinned: &str, cursor: &str) -> Result<Start, Status> {
        let heads = pinned
            .split(',')
            .map(str::parse)
            .collect::<Result<Vec<OperationIdHex>, _>>()
            .map_err(|_| bad_token())?;
        let (skip, expected) = cursor.split_once(':').ok_or_else(bad_token)?;
        Ok(Start {
            heads,
            skip: skip.parse().map_err(|_| bad_token())?,
            expected: expected.to_owned(),
        })
    }
}

#[tonic::async_trait]
impl OperationService for OperationsHandler {
    type SubscribeOperationsStream = SubscribeOperationsStream;

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn list_operations(
        &self,
        request: Request<ListOperationsRequest>,
    ) -> Result<Response<ListOperationsResponse>, Status> {
        let request = request.into_inner();
        let page = PageRequest::new(
            LIST_OPERATIONS,
            request.page_size,
            &request.page_token,
            &ListOperationsRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let state = &self.state;
        let target = target(state, &request.repo, "")?;
        let filter = OpMatcher::resolve(
            state,
            &target.repo.id.as_hex(),
            request.filter.unwrap_or_default(),
        )?;
        let owners: HashMap<String, String> = state
            .manager
            .list(Some(target.repo.id), &[] as &[WorkspaceState], None)
            .map_err(status)?
            .into_iter()
            .map(|(record, _)| (record.id.as_hex(), record.owner))
            .collect();
        let head = state.reads.loaded(&target.handle).await.map_err(status)?;
        let start = if let (Some(pinned), Some(cursor)) = (page.pinned(), page.cursor()) {
            Start::of_token(pinned, cursor)?
        } else {
            let walk_head = Arc::clone(&head);
            let at_operation = request.at_operation.clone();
            let heads = state
                .reads
                .run(&target.handle, move || async move {
                    if at_operation.trim().is_empty() {
                        oplog::op_heads(&walk_head)
                            .await
                            .map_err(OpLookupError::from)
                    } else {
                        let operation = oplog::resolve_operation(&walk_head, &at_operation).await?;
                        Ok(vec![oplog::entry(&operation).id])
                    }
                })
                .await
                .map_err(status)?
                .map_err(status)?;
            Start {
                heads,
                skip: 0,
                expected: String::new(),
            }
        };
        let pinned = start
            .heads
            .iter()
            .map(OperationIdHex::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let (stop, _guard) = state.reads.stop();
        let walk = Walk {
            reads: Arc::clone(&state.reads),
            repo: target.repo.id,
            head,
            heads: start.heads,
            skip: start.skip,
            limit: page.size(),
            filter,
            ended_after: system_time(request.ended_after.as_ref()),
            ended_before: system_time(request.ended_before.as_ref()),
            owners,
            include_effects: request.include_effects,
            stop,
        };
        let found = state
            .reads
            .run(&target.handle, move || walk.run())
            .await
            .map_err(status)?
            .map_err(|error| match error {
                OpLookupError::NotFound(_) => status(PinnedGone(error)),
                error => super::at_operation::walk_status(target.repo.id, error),
            })?;
        let skipped = found.last_skipped.as_ref().map(OperationIdHex::as_str);
        if start.skip > 0 && skipped != Some(start.expected.as_str()) {
            return Err(bad_token());
        }

        let entries: Vec<OpEntry> = found
            .listed
            .iter()
            .map(|listed| listed.entry.clone())
            .collect();
        let records = Records::of(state, &entries)?;
        let mut operations = Vec::new();
        let mut bytes = 0;
        // Past the byte budget the page ends at the last operation kept;
        // otherwise at the last one the walk took.
        let mut kept = None;
        let mut trimmed = false;
        for listed in found.listed {
            let mut operation = records.operation(&listed.entry, target.repo.id);
            operation.effects = listed.effects.as_ref().map(convert::effects);
            let size = operation.encoded_len();
            if !operations.is_empty() && bytes + size > MAX_PAGE_BYTES {
                trimmed = true;
                break;
            }
            bytes += size;
            kept = Some((listed.examined, listed.entry.id.to_string()));
            operations.push(operation);
        }
        let cursor = if trimmed {
            kept
        } else {
            found.last.map(|last| (found.examined, last))
        };
        let next_page_token = match cursor {
            _ if !(found.more || trimmed) => String::new(),
            Some((examined, last)) => page.token_at(&format!("{examined}:{last}"), &pinned),
            None => page.token_at(&format!("{}:", start.skip), &pinned),
        };
        let at_operation = if request.at_operation.trim().is_empty() {
            String::new()
        } else {
            pinned
        };
        Ok(Response::new(ListOperationsResponse {
            operations,
            next_page_token,
            at_operation,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn get_operation(
        &self,
        request: Request<GetOperationRequest>,
    ) -> Result<Response<GetOperationResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let target = target(state, &request.repo, "")?;
        let head = state.reads.loaded(&target.handle).await.map_err(status)?;
        let reads = Arc::clone(&state.reads);
        let repo = target.repo.id;
        let text = request.operation_id;
        let at = request.ended_at_or_before;
        if at.is_some() && system_time(at.as_ref()).is_none() {
            return Err(status(TimeOutOfRange));
        }
        let (entry, effects) = state
            .reads
            .run(&target.handle, move || async move {
                let operation = match system_time(at.as_ref()) {
                    None => oplog::resolve_operation(&head, &text)
                        .await
                        .map_err(status)?,
                    Some(at) => locate(&head, repo, &text, at).await?,
                };
                let effects = reads.effects(repo, &head, &operation).await;
                Ok::<_, Status>((oplog::entry(&operation), effects))
            })
            .await
            .map_err(status)??;
        let records = Records::of(state, std::slice::from_ref(&entry))?;
        let mut operation = records.operation(&entry, repo);
        operation.effects = effects.as_ref().map(convert::effects);
        Ok(Response::new(GetOperationResponse {
            operation: Some(operation),
        }))
    }

    // #480: what an undo would refuse, before the pane offers one.
    #[tracing::instrument(skip_all, fields(repo))]
    async fn plan_undo(
        &self,
        request: Request<PlanUndoRequest>,
    ) -> Result<Response<PlanUndoResponse>, Status> {
        let state = &self.state;
        let request_ref = request.get_ref();
        let target = target(state, &request_ref.repo, "")?;
        let entry = operation_entry(&target, &request_ref.operation_id).await?;
        let agent = super::caller_of(&request)?;
        let web_session = super::web_of(&request).map(|caller| caller.session.clone());
        let marks = Marks {
            agent: agent.as_deref(),
            remote: super::remote_of(&request),
            web: web_session.as_deref(),
        };
        let (caller, _name) = undo_caller(&target, &marks, None);
        let operation_id = entry.id.to_string();
        match plan_undo(state, &target, &entry, &caller, &marks).await {
            Ok(()) => Ok(Response::new(PlanUndoResponse {
                operation_id,
                refusal: None,
            })),
            Err(refused) if refusal_of(&refused) => Ok(Response::new(PlanUndoResponse {
                operation_id,
                refusal: crate::error::detail_of(&refused),
            })),
            Err(error) => Err(error),
        }
    }

    // #478: the one-use challenge a web undo is made with.
    #[tracing::instrument(skip_all, fields(repo))]
    async fn start_undo(
        &self,
        request: Request<StartUndoRequest>,
    ) -> Result<Response<StartUndoResponse>, Status> {
        let channel = super::identity::channel_of(&self.state, &request);
        // The web UI's listener only, before any other refusal: no other
        // channel starts a touch.
        crate::identity::passkeys::web_only(&channel, "StartUndo").map_err(status)?;
        let state = &self.state;
        let request_ref = request.get_ref();
        // The challenge approves one operation by its full id, resolved now,
        // so the undo that uses it undoes that id and never a prefix resolved
        // again later.
        let target = target(state, &request_ref.repo, "")?;
        let entry = operation_entry(&target, &request_ref.operation_id).await?;
        // #480: what the undo would refuse is answered before the touch, so
        // nobody spends one on a refusal.
        let agent = super::caller_of(&request)?;
        let web_session = super::web_of(&request).map(|caller| caller.session.clone());
        let marks = Marks {
            agent: agent.as_deref(),
            remote: super::remote_of(&request),
            web: web_session.as_deref(),
        };
        let (caller, _name) = undo_caller(&target, &marks, None);
        plan_undo(state, &target, &entry, &caller, &marks).await?;
        let origin = state.web.origin().unwrap_or_default();
        let started = state
            .identity
            .start_undo(&channel, origin, target.repo.id, &entry.id.to_string())
            .map_err(status)?;
        Ok(Response::new(StartUndoResponse {
            challenge: started.nonce.to_vec(),
            expires_at: Some(convert::timestamp(started.expires)),
            assertion_challenge: started.assertion_challenge.to_vec(),
            rp_id: started.rp_id,
            credential_ids: started.credential_ids,
            operation_id: entry.id.to_string(),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn undo_operation(
        &self,
        mut request: Request<UndoOperationRequest>,
    ) -> Result<Response<UndoOperationResponse>, Status> {
        let agent = super::caller_of(&request)?;
        let web_session = super::web_of(&request).map(|caller| caller.session.clone());
        let marks = Marks {
            agent: agent.as_deref(),
            remote: super::remote_of(&request),
            web: web_session.as_deref(),
        };
        let remote = marks.token();
        // R3.47: an undo through the web listener names no workspace and
        // carries a passkey touch; `presence` is the web UI's alone.
        let channel = super::identity::channel_of(&self.state, &request);
        crate::web::rules::check_undo(super::web_of(&request).is_some(), request.get_ref())
            .map_err(status)?;
        if request.get_ref().presence.is_some() {
            crate::identity::passkeys::web_only(&channel, "UndoOperation").map_err(status)?;
        }
        let state = &self.state;
        let request_ref = request.get_ref();
        let target = target(state, &request_ref.repo, &request_ref.workspace)?;
        // R3.26: every channel checks who may undo the operation, over the
        // entry it resolved before writing anything.
        let entry = operation_entry(&target, &request_ref.operation_id).await?;
        if let Some(record) = &target.workspace {
            // A token names only a workspace it created, as ReleaseWorkspace
            // does (R3.26 decision 3).
            crate::remote::rules::check_owned(marks.remote, record)?;
        }
        let declared = crate::lifecycle::messages::actor_of(request_ref.actor);
        let (caller, name) = undo_caller(&target, &marks, declared);
        let owner = crate::undo::scope::OpOwner::of(&entry);
        let facts = crate::undo::scope::facts(state, &owner, &caller).map_err(status)?;
        let scope = crate::undo::scope::check(&entry.id.to_string(), &owner, &caller, &facts)
            .map_err(|refusal| status(refusal.in_repo(target.repo.id)))?;
        let actor = match caller {
            crate::undo::scope::UndoCaller::Person => crate::lifecycle::Actor::Human,
            _ => crate::lifecycle::Actor::Agent,
        };
        // The request's own fields take its body; the marks' borrows end
        // here.
        let web = marks.web.map(str::to_owned);
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        if matches!(channel, crate::identity::issue::Channel::Web { .. }) {
            // The touch approves one operation by its full id, over the
            // challenge `StartUndo` issued this page, and the undo undoes
            // that id, never a prefix resolved again later (#478).
            let origin = state.web.origin().unwrap_or_default();
            let nonce =
                crate::identity::passkeys::challenge_of(&request.challenge).map_err(status)?;
            state
                .identity
                .verify_undo(
                    &channel,
                    origin,
                    (&nonce, &target.repo.id.as_hex(), &entry.id.to_string()),
                    request.presence.as_ref(),
                )
                .map_err(status)?;
        }
        // R3.26: the record of the undo, pending before its operation and
        // carrying its id in the operation's `reef.undo` attribute.
        let pending = match crate::undo::records::begin(
            state,
            target.repo.id,
            &entry.id.to_string(),
            actor.as_str(),
            scope.as_str(),
            name.as_deref(),
            target.workspace.as_ref().map(|record| record.id),
            remote
                .as_ref()
                .map(|(id, name)| (id.as_str(), name.as_str())),
            web.as_deref(),
        ) {
            Ok(pending) => pending,
            Err(error) => return Err(status(error)),
        };
        let record = crate::undo::records::attribute(&pending);
        let written = undo_now(
            state,
            &target,
            agent,
            remote,
            entry.id.to_string(),
            actor,
            record,
            slot,
        )
        .await;
        let written = match written {
            Ok(written) => written,
            Err(refused) => {
                if refused_before_writing(&refused) {
                    // Nothing was undone: the record goes. A refused write
                    // spends its touch; the next try is a new challenge.
                    crate::undo::records::abandon(state, target.repo.id, &pending);
                }
                return Err(refused);
            }
        };
        let mut response = written.response;
        let marked = if let Some(operation_id) = written.operation_id {
            crate::undo::records::confirm(
                state,
                target.repo.id,
                &pending,
                &operation_id,
                &written.dependents,
            )
            .await
        } else {
            // Nothing to revert: no operation, no record.
            crate::undo::records::abandon(state, target.repo.id, &pending);
            std::collections::HashSet::new()
        };
        response.dependents = written
            .dependents
            .iter()
            .map(|dependent| v1::UndoneDependent {
                change_id: dependent.change.clone(),
                below_change_id: dependent.below.clone(),
                from_commit_id: dependent.from.clone(),
                to_commit_id: dependent.to.clone(),
                conflicted: dependent.conflicted,
                marked: marked.contains(&dependent.change),
            })
            .collect();
        Ok(Response::new(response))
    }

    #[tracing::instrument(skip_all)]
    async fn subscribe_operations(
        &self,
        request: Request<SubscribeOperationsRequest>,
    ) -> Result<Response<Self::SubscribeOperationsStream>, Status> {
        let subscriptions = &self.state.subscriptions;
        let max = self.state.config.subscribe.max_subscriptions;
        self.subscribe_admitted(request.into_inner(), || {
            subscriptions.admit(max).map_err(status)
        })
        .await
        .map(Response::new)
    }
}

/// The repositories a subscription names, each once; `None` follows all.
fn resolve_named(state: &AppState, repos: &[String]) -> Result<Option<Vec<RepoId>>, Status> {
    if repos.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::new();
    for repo in repos {
        let id = state.manager.resolve_repo(repo).map_err(status)?.id;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(Some(ids))
}

impl OperationsHandler {
    /// `SubscribeOperations` in the slot `admit` gives once the request is
    /// valid, so a request that can never succeed is refused as such
    /// first: the inbox's board (#372) passes a place it already holds.
    pub(crate) async fn subscribe_admitted(
        &self,
        request: SubscribeOperationsRequest,
        admit: impl FnOnce() -> Result<crate::subscribe::Slot, Status>,
    ) -> Result<SubscribeOperationsStream, Status> {
        let state = &self.state;
        let limits = state.config.subscribe.clone();
        let named = resolve_named(state, &request.repos)?;
        let scope = match named.as_deref() {
            Some([only]) => only.as_hex(),
            _ => String::new(),
        };
        let matcher = Arc::new(OpMatcher::resolve(
            state,
            &scope,
            request.filter.unwrap_or_default(),
        )?);
        let slot = admit()?;
        let (given, after_operation) = match request.start {
            None => (BTreeMap::new(), false),
            Some(StartAt::Cursor(text)) => (cursor::decode(&text).map_err(status)?, false),
            Some(StartAt::AfterOperation(text)) => {
                let Some([repo]) = named.as_deref() else {
                    return Err(status(SubscribeError::AfterNeedsOneRepo));
                };
                let found = blocking_read(state, *repo, move |tip| async move {
                    oplog::lookup(&tip, &text).await
                })
                .await?
                .map_err(status)?;
                (BTreeMap::from([(*repo, Frontier::new([found.id]))]), true)
            }
        };
        // The source first: each position's view is the source's, whose
        // version may be a ring's rather than `OpEvents`' (R2.22).
        let source = Source::new(state, matcher);
        let followed = named.clone().unwrap_or_else(|| state.events.repos());
        let mut positions = BTreeMap::new();
        for repo in followed {
            // The view before the heads: anything recorded in between
            // shows as a change.
            let Some(view) = source.view(repo) else {
                if named.is_some() {
                    return Err(status(SubscribeError::Forgotten(repo)));
                }
                continue;
            };
            let heads = blocking_read(
                state,
                repo,
                |tip| async move { oplog::op_heads(&tip).await },
            )
            .await?
            .map_err(status)?;
            let Some(frontier) = given.get(&repo) else {
                positions.insert(
                    repo,
                    Position {
                        frontier: Frontier::new(heads),
                        upto: None,
                        view: Some(view),
                    },
                );
                continue;
            };
            let (start, upto, behind) = (frontier.clone(), heads.clone(), limits.max_behind);
            let range = blocking_read(state, repo, move |tip| async move {
                oplog::walk_after(&tip, &upto, &start, behind).await
            })
            .await?;
            let gone = |frontier: &Frontier| match frontier.ids() {
                [only] if after_operation => SubscribeError::NotInHistory(only.clone()),
                _ => SubscribeError::Rewritten { repo },
            };
            match range {
                Ok(range) if range.truncated => {
                    return Err(status(SubscribeError::TooFarBehind {
                        repo,
                        limit: limits.max_behind,
                    }));
                }
                Ok(range) if !range.unreached.is_empty() => return Err(status(gone(frontier))),
                Ok(_) => {}
                Err(OpLookupError::NotFound(_)) => return Err(status(gone(frontier))),
                Err(error) => return Err(status(error)),
            }
            positions.insert(
                repo,
                Position {
                    frontier: frontier.clone(),
                    upto: Some(heads),
                    view: Some(view),
                },
            );
        }
        let start = session::Start { named, positions };
        let frames = match source {
            Source::Broker(source) => {
                session::spawn(source, limits, state.shutdown.clone(), slot, start)
            }
            Source::Log(source) => {
                session::spawn(source, limits, state.shutdown.clone(), slot, start)
            }
        };
        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(
            frames,
        )))
    }
}

/// Where a subscription's operations come from: the broker's rings (R2.22),
/// or the log alone when the broker is off.
enum Source {
    Broker(BrokerSource),
    Log(LogSource),
}

impl Source {
    fn new(state: &Arc<AppState>, matcher: Arc<OpMatcher>) -> Source {
        if state.broker.enabled() {
            Source::Broker(BrokerSource::new(Arc::clone(state), matcher))
        } else {
            Source::Log(LogSource {
                state: Arc::clone(state),
                matcher,
            })
        }
    }

    fn view(&self, repo: RepoId) -> Option<RepoView> {
        match self {
            Source::Broker(source) => SessionSource::view(source, repo),
            Source::Log(source) => SessionSource::view(source, repo),
        }
    }
}

/// Runs `read` over `repo` as its thread last loaded it, on the blocking
/// pool.
async fn blocking_read<T, F, Fut>(state: &AppState, repo: RepoId, read: F) -> Result<T, Status>
where
    T: Send + 'static,
    F: FnOnce(Arc<ReadonlyRepo>) -> Fut + Send + 'static,
    Fut: Future<Output = T>,
{
    let handle = state.manager.handle(repo).map_err(status)?;
    let tip = match state.events.tip(repo) {
        Some(tip) => tip,
        None => state.reads.loaded(&handle).await.map_err(status)?,
    };
    state
        .reads
        .run(&handle, move || read(tip))
        .await
        .map_err(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    // R3.47: a synced passkey's approval comes back only for the undo's
    // refusals, never for an error that may follow its write.
    #[test]
    fn only_refusals_give_an_approval_back() {
        use reef_lib::jj::undo::UndoError;
        let op: OperationIdHex = "ef".repeat(64).parse().unwrap();
        for refused in [
            status(crate::workspace::ManagerError::Undo(
                UndoError::NotUndoable {
                    op: op.clone(),
                    why: "it is the root operation",
                },
            )),
            status(crate::workspace::ManagerError::Undo(
                UndoError::NotInHistory(op.clone()),
            )),
            status(crate::workspace::ManagerError::Undo(
                UndoError::Superseded {
                    op: op.clone(),
                    what: "bookmark main".into(),
                },
            )),
            status(crate::workspace::ManagerError::Undo(UndoError::Landed {
                op: op.clone(),
                commit: "ab".repeat(20).parse().unwrap(),
                bookmark: "main".into(),
                moved_off: false,
            })),
        ] {
            assert!(refused_before_writing(&refused), "{refused:?}");
        }
        for failed in [
            status(crate::workspace::ManagerError::Undo(
                UndoError::RootOperation,
            )),
            Status::internal("database or disk is full"),
            Status::failed_precondition("no detail"),
        ] {
            assert!(!refused_before_writing(&failed), "{failed:?}");
        }
    }

    #[test]
    fn change_prefixes_take_both_alphabets() {
        assert_eq!(change_prefix("0a1b").as_deref(), Some("0a1b"));
        assert_eq!(change_prefix("zyxk").as_deref(), Some("012f"));
        assert_eq!(change_prefix(""), None);
        assert_eq!(change_prefix("xyz9"), None, "mixed alphabets");
        assert_eq!(change_prefix("ABCD"), None);
    }

    #[test]
    fn timestamps_become_system_times() {
        let at = prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 5,
        };
        assert_eq!(
            system_time(Some(&at)),
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 5))
        );
        assert_eq!(system_time(None), None);
    }
}
