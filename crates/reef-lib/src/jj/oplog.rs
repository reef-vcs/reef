//! Reading the operation log, and recognizing the snapshot operations Reef
//! writes (R1.16).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt as _;
use jj_lib::backend::{BackendError, Timestamp};
use jj_lib::default_index::DefaultReadonlyIndex;
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::{OpStoreError, OperationId};
use jj_lib::op_walk::walk_ancestors;
use jj_lib::operation::Operation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoaderError};
use jj_lib::transaction::{Transaction, TransactionCommitError};
use serde::{Deserialize, Serialize};

use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, Repo};
use crate::error::{Classify, ErrorKind, classify_by_source};

/// One operation in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpEntry {
    /// The operation's id.
    pub id: OperationIdHex,
    /// Parent operations; more than one for a merge of divergent heads.
    pub parents: Vec<OperationIdHex>,
    /// The operation's description, such as `snapshot working copy`.
    pub description: String,
    /// When the operation started.
    pub start: SystemTime,
    /// When the operation ended.
    pub end: SystemTime,
    /// Host recorded by the writer: the machine's hostname for operations
    /// the daemon writes, empty for settings built without a
    /// [`SettingsSpec`](super::settings::SettingsSpec).
    pub hostname: String,
    /// User recorded by the writer: the OS user for operations the daemon
    /// writes, empty for settings built without a
    /// [`SettingsSpec`](super::settings::SettingsSpec).
    pub username: String,
    /// Whether the operation only snapshotted the working copy.
    pub is_snapshot: bool,
    /// The workspace the operation ran in, if recorded.
    pub workspace: Option<String>,
    /// jj's operation attributes (`jj op log -T attributes`), verbatim.
    pub attributes: BTreeMap<String, String>,
}

/// What [`Repo::walk_op_log`] walked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpWalk {
    /// Operations visited.
    pub walked: u64,
    /// The limit stopped the walk before the root operation.
    pub truncated: bool,
}

/// A snapshot operation Reef wrote, recognized by its description (the
/// operation itself has no field to mark it with; ADR 0008).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotMark {
    /// The Reef workspace id, in hex: from the description, else from the
    /// jj workspace name `reef-<id>`.
    pub workspace_id: String,
    /// Which description it carries.
    pub kind: SnapshotMarkKind,
}

/// The description forms of [`is_reef_snapshot`]. Watcher and explicit
/// snapshots share one form, as do final and shutdown ones, so the daemon
/// keeps the finer kind in its index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotMarkKind {
    /// `reef: snapshot workspace <id>`, or any other description on a
    /// snapshot of a `reef-<id>` jj workspace.
    Snapshot,
    /// `reef: final snapshot of workspace <id> (<reason>)`.
    Final,
    /// `reef: move workspace <id> to <change>`.
    Move,
}

/// Prefix of watcher and explicit snapshot descriptions.
const SNAPSHOT_PREFIX: &str = "reef: snapshot workspace ";
/// Prefix of final (and shutdown) snapshot descriptions.
const FINAL_PREFIX: &str = "reef: final snapshot of workspace ";
/// Prefix of move snapshot descriptions.
const MOVE_PREFIX: &str = "reef: move workspace ";
/// Prefix of the description of an operation that records a push to a store.
pub const STORE_PUSH_PREFIX: &str = "reef: push bookmark ";
/// Prefix of the jj workspace names of Reef workspaces.
const WORKSPACE_PREFIX: &str = "reef-";

/// Whether `entry` is a snapshot operation of a Reef workspace, and of
/// which one: a snapshot operation (`is_snapshot`) with one of the daemon's
/// descriptions (R1.13), or with any other description recorded in a
/// `reef-<id>` jj workspace. The second covers a snapshot given a custom
/// description through the `Snapshot` RPC; it also covers `jj` run inside a
/// Reef workspace, whose snapshot holds that workspace's local edits as
/// much as one the daemon took. `None` for anything else, such as jj's
/// `snapshot working copy` in the user's `default` workspace.
pub fn is_reef_snapshot(entry: &OpEntry) -> Option<SnapshotMark> {
    if !entry.is_snapshot {
        return None;
    }
    described(&entry.description).or_else(|| {
        let id = entry.workspace.as_deref()?.strip_prefix(WORKSPACE_PREFIX)?;
        is_hex(id).then(|| SnapshotMark {
            workspace_id: id.to_owned(),
            kind: SnapshotMarkKind::Snapshot,
        })
    })
}

fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The mark one of the daemon's snapshot descriptions carries.
fn described(description: &str) -> Option<SnapshotMark> {
    let (workspace_id, kind) = if let Some(id) = description.strip_prefix(SNAPSHOT_PREFIX) {
        (id, SnapshotMarkKind::Snapshot)
    } else if let Some(rest) = description.strip_prefix(FINAL_PREFIX) {
        let (id, reason) = rest.split_once(' ')?;
        let reason = reason.strip_prefix('(')?.strip_suffix(')')?;
        if reason.is_empty() {
            return None;
        }
        (id, SnapshotMarkKind::Final)
    } else {
        let (id, change) = description.strip_prefix(MOVE_PREFIX)?.split_once(" to ")?;
        if change.is_empty() {
            return None;
        }
        (id, SnapshotMarkKind::Move)
    };
    is_hex(workspace_id).then(|| SnapshotMark {
        workspace_id: workspace_id.to_owned(),
        kind,
    })
}

/// Failure to read the operation log.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpLogError {
    /// An operation could not be read from the op store.
    #[error("failed to read the operation log")]
    OpStore(#[from] OpStoreError),
    /// An operation's view named a commit that could not be read.
    #[error("failed to read a commit named by the operation log")]
    Commit(#[from] BackendError),
    /// An operation id is not one of this store's.
    #[error("{0} is not an operation id of this repository")]
    InvalidOperationId(OperationIdHex),
    /// The repository could not be loaded at an operation.
    #[error("failed to load the repository at an operation")]
    Load(#[from] RepoLoaderError),
}

impl Classify for OpLogError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::OpStore(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::InvalidOperationId(_) => ErrorKind::InvalidArgument,
            Self::Load(error) => classify_by_source(error),
        }
    }
}

impl Repo {
    /// Up to `limit` operations from the loaded head back through its
    /// ancestors, newest first by end time.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn op_log(&self, limit: usize) -> Result<Vec<OpEntry>, OpLogError> {
        let mut entries = Vec::new();
        self.walk_op_log_unlogged(limit, |entry| entries.push(entry))
            .await
            .inspect_err(|error| crate::log_failure!(error))?;
        Ok(entries)
    }

    /// Calls `visit` with each of up to `limit` operations from the loaded
    /// head back through its ancestors, newest first by end time, and says
    /// whether the limit cut the walk short. Streams, so a long log is never
    /// held in memory.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn walk_op_log(
        &self,
        limit: usize,
        visit: impl FnMut(OpEntry),
    ) -> Result<OpWalk, OpLogError> {
        self.walk_op_log_unlogged(limit, visit)
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }

    async fn walk_op_log_unlogged(
        &self,
        limit: usize,
        mut visit: impl FnMut(OpEntry),
    ) -> Result<OpWalk, OpLogError> {
        // One past the limit, to tell a log of exactly `limit` operations
        // from a longer one.
        let mut ops = std::pin::pin!(
            walk_ancestors(std::slice::from_ref(self.repo.operation()))
                .take(limit.saturating_add(1))
        );
        let mut walked = 0;
        while let Some(op) = ops.next().await {
            let op = op?;
            if walked == limit {
                return Ok(OpWalk {
                    walked: u64::try_from(walked).unwrap_or(u64::MAX),
                    truncated: true,
                });
            }
            walked += 1;
            visit(entry_of(&op));
        }
        Ok(OpWalk {
            walked: u64::try_from(walked).unwrap_or(u64::MAX),
            truncated: false,
        })
    }

    /// The operation `id` (full hex), which need not be an ancestor of the
    /// loaded head.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), op_id = %id))]
    pub async fn operation(&self, id: &OperationIdHex) -> Result<OpEntry, OpLogError> {
        self.operation_unlogged(id)
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }

    async fn operation_unlogged(&self, id: &OperationIdHex) -> Result<OpEntry, OpLogError> {
        let op_id = OperationId::try_from_hex(id.as_str())
            .ok_or_else(|| OpLogError::InvalidOperationId(id.clone()))?;
        let operation = self.repo.loader().load_operation(&op_id).await?;
        Ok(entry_of(&operation))
    }

    /// The working-copy commit of the jj workspace `workspace` in operation
    /// `op`'s view, and its change; `None` if the view has none for it.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), op_id = %op))]
    pub async fn wc_commit_at(
        &self,
        op: &OperationIdHex,
        workspace: &str,
    ) -> Result<Option<(CommitIdHex, ChangeIdHex)>, OpLogError> {
        self.wc_commit_at_unlogged(op, workspace)
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }

    async fn wc_commit_at_unlogged(
        &self,
        op: &OperationIdHex,
        workspace: &str,
    ) -> Result<Option<(CommitIdHex, ChangeIdHex)>, OpLogError> {
        let id = OperationId::try_from_hex(op.as_str())
            .ok_or_else(|| OpLogError::InvalidOperationId(op.clone()))?;
        let operation = self.repo.loader().load_operation(&id).await?;
        let view = operation.view().await?;
        let Some(commit_id) = view.get_wc_commit_id(WorkspaceName::new(workspace)) else {
            return Ok(None);
        };
        let commit = self.repo.store().get_commit_async(commit_id).await?;
        Ok(Some((
            CommitIdHex::of(commit.id()),
            ChangeIdHex::of(commit.change_id()),
        )))
    }
}

/// The operation attribute naming what Reef wrote an operation for, one of
/// [`OpKind::as_str`]'s values. R2.03 writes it; R2.02 reads it.
pub const ATTR_KIND: &str = "reef.kind";
/// The attribute naming a snapshot's kind: `watcher`, `explicit`, `final`,
/// `move` or `shutdown`.
pub const ATTR_SNAPSHOT_KIND: &str = "reef.snapshot-kind";
/// The attribute naming the Reef workspace an operation was recorded for.
pub const ATTR_WORKSPACE: &str = "reef.workspace";
/// The attribute naming the agent that caused an operation.
pub const ATTR_AGENT: &str = "reef.agent";
/// The attribute naming the remote token whose call caused an operation:
/// its id (R2.08).
pub const ATTR_REMOTE_TOKEN: &str = "reef.remote-token";
/// The name the remote token in [`ATTR_REMOTE_TOKEN`] had then (R2.08).
pub const ATTR_REMOTE_TOKEN_NAME: &str = "reef.remote-token-name";
/// The attribute naming the web UI session whose call caused an operation
/// (R3.31): 16 hex digits of its token's digest, never the token.
pub const ATTR_WEB_SESSION: &str = "reef.web-session";
/// The attribute recording lifecycle transitions (R3.09): a
/// [`LifecycleRecord`](super::lifecycle::LifecycleRecord) as compact JSON.
pub const ATTR_LIFECYCLE: &str = "reef.lifecycle";
/// The attribute naming the landing an operation recorded (R3.13): its id,
/// `lnd_<16 hex>`.
pub const ATTR_LANDING: &str = "reef.landing";
/// The attribute recording comment events (R3.12): a
/// [`CommentRecord`](super::comments::CommentRecord) as compact JSON, with
/// ids and states only, never a comment's text.
pub const ATTR_COMMENT: &str = "reef.comment";
/// The attribute naming the batch an operation tested or landed (R3.14):
/// its id, `bat_<16 hex>`.
pub const ATTR_BATCH: &str = "reef.batch";
/// The attribute announcing resolver assignment events (R3.27): an
/// [`AssignmentRecord`](super::assignment::AssignmentRecord) as compact
/// JSON.
pub const ATTR_CONFLICT: &str = "reef.conflict";
/// The attribute recording who undid an operation and on whose authority
/// (R3.26): an [`UndoAttr`] as compact JSON, format 1.
pub const ATTR_UNDO: &str = "reef.undo";

/// An operation's [`ATTR_UNDO`] value (R3.26): the format, the actor and
/// the scope of the undo, the daemon's record of it, and the changes built
/// on what it took back. Unknown keys are ignored, and another format is
/// unreadable, as for [`LifecycleRecord`](super::lifecycle::LifecycleRecord).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoAttr {
    /// 1.
    pub format: u32,
    /// Who undid it: `human` or `agent`.
    pub actor: String,
    /// On whose authority: `own` (its own operation) or `person` (a
    /// person's undo).
    pub scope: String,
    /// The daemon's record of the undo (`und_<16 hex>`), when it made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The changes built on it that the undo rebased (R3.26), omitted when
    /// none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<UndoneDependent>,
}

/// A change an undo rebased because it was built on what the undo took
/// back (R3.26), as [`UndoAttr`] records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoneDependent {
    /// The change, in hex.
    pub change: String,
    /// The nearest change the undone operation wrote, below it, in hex.
    pub below: String,
    /// Its commit before the undo.
    pub from: String,
    /// And after it.
    pub to: String,
    /// It no longer applies: jj's conflict in `to`.
    pub conflicted: bool,
}

impl UndoAttr {
    /// The format this build reads and writes.
    pub const FORMAT: u32 = 1;

    /// With `actor` and `scope`, in format 1.
    pub fn new(actor: impl Into<String>, scope: impl Into<String>) -> UndoAttr {
        UndoAttr {
            format: Self::FORMAT,
            actor: actor.into(),
            scope: scope.into(),
            id: None,
            dependents: Vec::new(),
        }
    }

    /// With the daemon's record of the undo.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> UndoAttr {
        self.id = Some(id.into());
        self
    }

    /// `self` as the attribute's value.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The attribute's value, or `None` when it is not format 1 (another
    /// tool wrote it, or a later Reef), which is logged.
    pub fn decode(value: &str) -> Option<UndoAttr> {
        match serde_json::from_str::<UndoAttr>(value) {
            Ok(attr) if attr.format == Self::FORMAT => Some(attr),
            Ok(attr) => {
                tracing::debug!(
                    "an undo record of format {} is not {}",
                    attr.format,
                    Self::FORMAT
                );
                None
            }
            Err(error) => {
                tracing::debug!(error = %error, "an unreadable undo record");
                None
            }
        }
    }
}

/// Separates an agent from the remote token it carries; see
/// [`RemoteToken::mark`].
const REMOTE_MARK: char = '\u{1}';
/// Separates an agent from the web UI session it carries; see
/// [`mark_web`].
const WEB_MARK: char = '\u{2}';

/// `agent` carrying the web UI session `session` (R3.31), as
/// [`RemoteToken::mark`] carries a remote token: every operation a call
/// through the web listener records names its session. `agent` may be
/// empty: a browser sends no `reef-agent`.
pub fn mark_web(agent: &str, session: &str) -> String {
    format!("{agent}{WEB_MARK}{session}")
}

/// `marked`, with `fallback` as its agent when it names none: a web call
/// names no agent, and an operation it causes in a workspace records the
/// workspace's owner as `reef.agent` beside its web session, as a socket
/// call naming no agent does.
pub fn agent_or(marked: Option<String>, fallback: &str) -> String {
    let Some(marked) = marked else {
        return fallback.to_owned();
    };
    match unmark(&marked) {
        Marked {
            agent: None,
            web: Some(session),
            ..
        } => mark_web(fallback, session),
        _ => marked,
    }
}

/// What an agent string carries: the agent, and the remote token or the
/// web UI session its call came through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marked<'a> {
    /// The agent; `None` when the call named none.
    pub agent: Option<&'a str>,
    /// The remote token, through the remote listener (R2.08).
    pub remote: Option<RemoteToken>,
    /// The web UI session, through the web listener (R3.31).
    pub web: Option<&'a str>,
}

/// Splits `marked` ([`RemoteToken::mark`], [`mark_web`]) into its parts.
pub fn unmark(marked: &str) -> Marked<'_> {
    if let Some((agent, session)) = marked.split_once(WEB_MARK) {
        return Marked {
            agent: Some(agent).filter(|agent| !agent.is_empty()),
            remote: None,
            web: Some(session),
        };
    }
    let mut parts = marked.splitn(3, REMOTE_MARK);
    let agent = parts.next().filter(|agent| !agent.is_empty());
    let remote = match (parts.next(), parts.next()) {
        (Some(id), Some(name)) => Some(RemoteToken {
            id: id.to_owned(),
            name: name.to_owned(),
        }),
        _ => None,
    };
    Marked {
        agent,
        remote,
        web: None,
    }
}

/// The remote token a call through the daemon's remote listener presented
/// (R2.08).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteToken {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
}

impl RemoteToken {
    /// `agent` carrying this token, for [`OpMeta::agent`]: how a remote
    /// caller reaches every operation its call records, the snapshots it
    /// takes first included, through the paths that already carry the
    /// agent. `OpMeta` splits it back into [`ATTR_AGENT`] and the
    /// token's attributes. A `reef-agent` value is visible ASCII, so none
    /// can carry the mark: a client cannot forge a token this way.
    pub fn mark(&self, agent: &str) -> String {
        format!("{agent}{REMOTE_MARK}{}{REMOTE_MARK}{}", self.id, self.name)
    }
}

/// What an operation did, as Reef classifies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    /// A snapshot of a workspace's files.
    Snapshot,
    /// A workspace was created.
    CreateWorkspace,
    /// A workspace was released or reclaimed.
    ReleaseWorkspace,
    /// A workspace was moved to another change.
    MoveWorkspace,
    /// A change's description was set.
    Describe,
    /// A change was abandoned.
    Abandon,
    /// An operation was undone.
    Undo,
    /// Files were edited without a directory.
    Edit,
    /// Git refs were imported.
    ImportRefs,
    /// A change's lifecycle state changed (R3.09).
    Transition,
    /// The landing service moved a destination bookmark onto a change
    /// (R3.13).
    Land,
    /// The landing service wrote or abandoned a batch's trial commits
    /// (R3.14).
    Batch,
    /// A comment was written or an instruction moved (R3.12).
    Comment,
    /// A resolver assignment changed (R3.27).
    ConflictAssignment,
    /// A change was published to a git remote (#258).
    Publish,
    /// Changes were rebased onto a destination, or a workspace on a landed
    /// change started a new one (#259).
    Rebase,
    /// Branches were fetched from a git remote (#259).
    Fetch,
    /// A change reversing commits of a destination was made on its head
    /// (R3.47).
    Revert,
    /// Written by another jj client.
    External,
    /// Written by Reef, and none of the above.
    Other,
}

impl OpKind {
    /// Every kind Reef writes in [`ATTR_KIND`] (all but `External`).
    pub const WRITTEN: [OpKind; 19] = [
        OpKind::Snapshot,
        OpKind::CreateWorkspace,
        OpKind::ReleaseWorkspace,
        OpKind::MoveWorkspace,
        OpKind::Describe,
        OpKind::Abandon,
        OpKind::Undo,
        OpKind::Edit,
        OpKind::ImportRefs,
        OpKind::Transition,
        OpKind::Land,
        OpKind::Batch,
        OpKind::Comment,
        OpKind::ConflictAssignment,
        OpKind::Publish,
        OpKind::Rebase,
        OpKind::Fetch,
        OpKind::Revert,
        OpKind::Other,
    ];

    /// The [`ATTR_KIND`] value.
    pub fn as_str(self) -> &'static str {
        match self {
            OpKind::Snapshot => "snapshot",
            OpKind::CreateWorkspace => "create-workspace",
            OpKind::ReleaseWorkspace => "release-workspace",
            OpKind::MoveWorkspace => "move-workspace",
            OpKind::Describe => "describe",
            OpKind::Abandon => "abandon",
            OpKind::Undo => "undo",
            OpKind::Edit => "edit",
            OpKind::ImportRefs => "import-refs",
            OpKind::Transition => "transition",
            OpKind::Land => "land",
            OpKind::Comment => "comment",
            OpKind::Batch => "batch",
            OpKind::ConflictAssignment => "conflict-assignment",
            OpKind::Publish => "publish",
            OpKind::Rebase => "rebase",
            OpKind::Fetch => "fetch",
            OpKind::Revert => "revert",
            OpKind::External => "external",
            OpKind::Other => "other",
        }
    }

    fn from_attribute(value: &str) -> OpKind {
        OpKind::WRITTEN
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .unwrap_or(OpKind::Other)
    }
}

/// What Reef records about an operation it writes (R2.03): its
/// description and the `reef.*` attributes. Every transaction Reef commits
/// records it through this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpMeta {
    /// The operation's description.
    pub description: String,
    /// [`ATTR_KIND`].
    pub kind: OpKind,
    /// [`ATTR_SNAPSHOT_KIND`], for a snapshot.
    pub snapshot_kind: Option<String>,
    /// [`ATTR_WORKSPACE`]: the Reef workspace id the operation was for.
    pub workspace: Option<String>,
    /// [`ATTR_AGENT`]: who caused it; it may carry a remote token
    /// ([`RemoteToken::mark`]).
    pub agent: Option<String>,
    /// [`ATTR_LIFECYCLE`]: the lifecycle transitions it records (R3.09);
    /// empty for none.
    pub transitions: Vec<super::lifecycle::TransitionRecord>,
    /// [`ATTR_LANDING`]: the landing it records (R3.13).
    pub landing: Option<String>,
    /// [`ATTR_COMMENT`]: the comment events it records (R3.12); empty for
    /// none.
    pub comment_events: Vec<super::comments::CommentEventRecord>,
    /// [`ATTR_BATCH`]: the batch it tests or lands (R3.14).
    pub batch: Option<String>,
    /// [`ATTR_CONFLICT`]: the assignment events it announces (R3.27);
    /// empty for none.
    pub conflict_events: Vec<super::assignment::AssignmentNotice>,
    /// [`ATTR_UNDO`]: who undid an operation and on whose authority
    /// (R3.26); `None` for an operation that is not an undo.
    pub undo: Option<UndoAttr>,
}

impl OpMeta {
    /// An operation of `kind` described by `description`, with no other
    /// attributes.
    pub fn new(kind: OpKind, description: impl Into<String>) -> OpMeta {
        OpMeta {
            description: description.into(),
            kind,
            snapshot_kind: None,
            workspace: None,
            agent: None,
            transitions: Vec::new(),
            landing: None,
            comment_events: Vec::new(),
            batch: None,
            conflict_events: Vec::new(),
            undo: None,
        }
    }

    /// With [`ATTR_SNAPSHOT_KIND`].
    #[must_use]
    pub fn snapshot_kind(mut self, kind: impl Into<String>) -> OpMeta {
        self.snapshot_kind = Some(kind.into());
        self
    }

    /// With [`ATTR_WORKSPACE`].
    #[must_use]
    pub fn workspace(mut self, id: impl Into<String>) -> OpMeta {
        self.workspace = Some(id.into());
        self
    }

    /// With [`ATTR_AGENT`].
    #[must_use]
    pub fn agent(mut self, agent: impl Into<String>) -> OpMeta {
        self.agent = Some(agent.into());
        self
    }

    /// With [`ATTR_UNDO`].
    #[must_use]
    pub fn undo(mut self, undo: UndoAttr) -> OpMeta {
        self.undo = Some(undo);
        self
    }

    /// Sets the attributes on `tx`: [`ATTR_KIND`] unless the kind is
    /// [`OpKind::External`] (which stands for another jj client, so it
    /// writes none: tests use it to write as one), the others when present
    /// and not empty.
    pub(crate) fn apply(&self, tx: &mut Transaction) {
        if self.kind != OpKind::External {
            tx.set_attribute(ATTR_KIND.to_owned(), self.kind.as_str().to_owned());
        }
        let Marked { agent, remote, web } = self.agent.as_deref().map_or(
            Marked {
                agent: None,
                remote: None,
                web: None,
            },
            unmark,
        );
        let optional = [
            (ATTR_SNAPSHOT_KIND, self.snapshot_kind.as_deref()),
            (ATTR_WORKSPACE, self.workspace.as_deref()),
            (ATTR_LANDING, self.landing.as_deref()),
            (ATTR_BATCH, self.batch.as_deref()),
            (ATTR_AGENT, agent),
            (ATTR_REMOTE_TOKEN, remote.as_ref().map(|r| r.id.as_str())),
            (
                ATTR_REMOTE_TOKEN_NAME,
                remote.as_ref().map(|r| r.name.as_str()),
            ),
            (ATTR_WEB_SESSION, web),
        ];
        for (key, value) in optional {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                tx.set_attribute(key.to_owned(), value.to_owned());
            }
        }
        if !self.transitions.is_empty() {
            tx.set_attribute(
                ATTR_LIFECYCLE.to_owned(),
                super::lifecycle::LifecycleRecord::encode(&self.transitions),
            );
        }
        if !self.comment_events.is_empty() {
            tx.set_attribute(
                ATTR_COMMENT.to_owned(),
                super::comments::CommentRecord::encode(&self.comment_events),
            );
        }
        if !self.conflict_events.is_empty() {
            tx.set_attribute(
                ATTR_CONFLICT.to_owned(),
                super::assignment::AssignmentRecord::encode(&self.conflict_events),
            );
        }
        if let Some(undo) = &self.undo {
            tx.set_attribute(ATTR_UNDO.to_owned(), undo.encode());
        }
    }

    /// Applies the attributes and commits `tx` with the description.
    pub(crate) async fn commit(
        &self,
        mut tx: Transaction,
    ) -> Result<Arc<ReadonlyRepo>, TransactionCommitError> {
        self.apply(&mut tx);
        tx.commit(self.description.as_str()).await
    }
}

/// How Reef reads an operation it did not just write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpClass {
    /// What it did; `None` for the root operation, which is not classified.
    pub kind: Option<OpKind>,
    /// For a snapshot, its kind as [`ATTR_SNAPSHOT_KIND`] spells it, when
    /// the attribute or the description says (`final`, `shutdown`, `move`);
    /// `None` when not known (watcher and explicit snapshots share a
    /// description).
    pub snapshot_kind: Option<String>,
    /// The Reef workspace it was for: [`ATTR_WORKSPACE`], else jj's
    /// workspace `reef-<id>`, else the id in one of Reef's descriptions.
    pub workspace_id: Option<String>,
}

/// Descriptions Reef writes that are not snapshots, with the kind each
/// means; each is followed by a workspace id (and, for some, more text).
const DESCRIBED: [(&str, OpKind); 4] = [
    ("reef: create workspace ", OpKind::CreateWorkspace),
    ("reef: release workspace ", OpKind::ReleaseWorkspace),
    (MOVE_PREFIX, OpKind::MoveWorkspace),
    ("reef: rematerialize workspace ", OpKind::Other),
];
/// The description of a ref import before a create.
const IMPORT_REFS: &str = "reef: import git refs";
/// The descriptions of the write RPCs (R2.03), each followed by a full
/// commit or operation id.
const WRITES: [(&str, OpKind); 32] = [
    (DESCRIBE_PREFIX, OpKind::Describe),
    (ABANDON_PREFIX, OpKind::Abandon),
    (REVERT_PREFIX, OpKind::Undo),
    (EDIT_PREFIX, OpKind::Edit),
    (NEW_CHANGE_PREFIX, OpKind::Edit),
    ("reef: propose change ", OpKind::Transition),
    ("reef: withdraw change ", OpKind::Transition),
    ("reef: decline change ", OpKind::Transition),
    ("reef: supersede change ", OpKind::Transition),
    ("reef: land change ", OpKind::Transition),
    ("reef: queue change ", OpKind::Transition),
    ("reef: dequeue change ", OpKind::Transition),
    ("reef: unpropose change ", OpKind::Transition),
    ("reef: comment comment ", OpKind::Comment),
    ("reef: instruct comment ", OpKind::Comment),
    ("reef: confirm comment ", OpKind::Comment),
    ("reef: claim comment ", OpKind::Comment),
    ("reef: start comment ", OpKind::Comment),
    ("reef: finish comment ", OpKind::Comment),
    ("reef: cancel comment ", OpKind::Comment),
    ("reef: release comment ", OpKind::Comment),
    ("reef: ask comment ", OpKind::Comment),
    ("reef: answer comment ", OpKind::Comment),
    ("reef: withdraw comment ", OpKind::Comment),
    ("reef: reopen comment ", OpKind::Comment),
    (TEST_BATCH_PREFIX, OpKind::Batch),
    (END_BATCH_PREFIX, OpKind::Batch),
    (PUBLISH_PREFIX, OpKind::Publish),
    (PUSH_LANDED_PREFIX, OpKind::Publish),
    (REBASE_PREFIX, OpKind::Rebase),
    (FETCH_PREFIX, OpKind::Fetch),
    (REVERT_COMMITS_PREFIX, OpKind::Revert),
];
/// The description of the check-out of git's `HEAD` that registering a
/// git repository writes, of kind [`OpKind::Other`].
pub const IMPORT_GIT_HEAD: &str = "import git head";
/// The description of a rebase (#259), before the change id:
/// `reef: rebase change <id> onto <destination>`.
pub const REBASE_PREFIX: &str = "reef: rebase change ";
/// The description of a revert of a destination's commits (R3.47), before
/// the count: `reef: revert <n> commit(s) onto <destination>`.
pub const REVERT_COMMITS_PREFIX: &str = "reef: revert ";
/// The description of a fetch (#259), before the branches:
/// `reef: fetch <branches> from <remote>`.
pub const FETCH_PREFIX: &str = "reef: fetch ";
/// The description of a publish (#258), before the change id, the remote
/// and the branch: `reef: publish change <id> to <remote>/<branch>`, with
/// ` (forced)` after a forced update.
pub const PUBLISH_PREFIX: &str = "reef: publish change ";
/// The description of a landing push (R3.17), before the destination:
/// `reef: push landed <branch> to <remote>/<branch> (<n> commits)`.
pub const PUSH_LANDED_PREFIX: &str = "reef: push landed ";
/// The description of an operation writing a batch's trial commit (R3.14),
/// before the batch id.
pub const TEST_BATCH_PREFIX: &str = "reef: test batch ";
/// The description of an operation abandoning a batch's trial commits
/// without landing (R3.14), before the batch id.
pub const END_BATCH_PREFIX: &str = "reef: end batch ";
/// The description of a transition (R3.09): `reef: <verb> change <change
/// id>`, where the verb is `propose`, `withdraw`, `decline`, `supersede` or
/// `land`, which [`classify`] reads back.
pub fn transition_description(verb: &str, change: &str) -> String {
    format!("reef: {verb} change {change}")
}
/// The description of a describe, before the commit id it rewrote.
pub const DESCRIBE_PREFIX: &str = "reef: describe commit ";
/// The description of an abandon, before the commit id it abandoned.
pub const ABANDON_PREFIX: &str = "reef: abandon commit ";
/// The description of an undo, before the operation id it reverted.
pub const REVERT_PREFIX: &str = "reef: undo operation ";
/// The description of an edit that rewrote a commit (R2.04), before the
/// commit id it rewrote.
pub const EDIT_PREFIX: &str = "reef: edit commit ";
/// The description of an edit that created a change (R2.04), before its
/// parent's commit id.
pub const NEW_CHANGE_PREFIX: &str = "reef: new change on ";
/// Every description Reef writes starts so, except jj's own texts.
const REEF_PREFIX: &str = "reef: ";

/// The workspace id at the start of `rest`, up to a space or the end.
fn leading_id(rest: &str) -> Option<String> {
    let id = rest.split(' ').next()?;
    is_hex(id).then(|| id.to_owned())
}

/// Classifies `entry`: by [`ATTR_KIND`], else by the descriptions Reef
/// writes, else [`OpKind::External`]; the root operation is unclassified.
/// The jj CLI's `jj undo` is external, though `Repo::undo_last` copies its
/// description: only [`ATTR_KIND`] says an undo is Reef's (#357).
pub fn classify(entry: &OpEntry) -> OpClass {
    let workspace_id = entry
        .attributes
        .get(ATTR_WORKSPACE)
        .filter(|id| is_hex(id))
        .cloned()
        .or_else(|| {
            let id = entry.workspace.as_deref()?.strip_prefix(WORKSPACE_PREFIX)?;
            is_hex(id).then(|| id.to_owned())
        });
    if let Some(kind) = entry.attributes.get(ATTR_KIND) {
        let kind = OpKind::from_attribute(kind);
        return OpClass {
            kind: Some(kind),
            snapshot_kind: (kind == OpKind::Snapshot)
                .then(|| entry.attributes.get(ATTR_SNAPSHOT_KIND).cloned())
                .flatten(),
            workspace_id,
        };
    }
    if let Some(mark) = is_reef_snapshot(entry) {
        let snapshot_kind = match mark.kind {
            SnapshotMarkKind::Snapshot => None,
            SnapshotMarkKind::Final if entry.description.ends_with(" (shutdown)") => {
                Some("shutdown".to_owned())
            }
            SnapshotMarkKind::Final => Some("final".to_owned()),
            SnapshotMarkKind::Move => Some("move".to_owned()),
        };
        return OpClass {
            kind: Some(OpKind::Snapshot),
            snapshot_kind,
            workspace_id: workspace_id.or(Some(mark.workspace_id)),
        };
    }
    let class = |kind, id: Option<String>| OpClass {
        kind: Some(kind),
        snapshot_kind: None,
        workspace_id: workspace_id.clone().or(id),
    };
    let description = entry.description.as_str();
    for (prefix, kind) in DESCRIBED {
        if let Some(rest) = description.strip_prefix(prefix)
            && let Some(id) = leading_id(rest)
        {
            return class(kind, Some(id));
        }
    }
    if description == IMPORT_REFS {
        return class(OpKind::ImportRefs, None);
    }
    for (prefix, kind) in WRITES {
        if description.starts_with(prefix) {
            return class(kind, None);
        }
    }
    if description.starts_with(REEF_PREFIX) {
        return class(OpKind::Other, None);
    }
    if entry.parents.is_empty() {
        return OpClass {
            kind: None,
            snapshot_kind: None,
            workspace_id,
        };
    }
    class(OpKind::External, None)
}

/// Failure to find an operation a request names.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpLookupError {
    /// Not lowercase hex, or empty.
    #[error("{0:?} is not an operation id: give a full id or a prefix in lowercase hex")]
    Invalid(String),
    /// No operation has this id or prefix.
    #[error("no operation {0} in this repository")]
    NotFound(String),
    /// Several operations share this prefix.
    #[error("operation id prefix {0} is ambiguous")]
    Ambiguous(String),
    /// A walk from an operation reached ancestors garbage collection
    /// removed: the operation is a copy GC kept from before its rewrite
    /// (R2.12).
    #[error("the walk reached operations garbage collection removed")]
    Collected,
    /// The operation could not be read.
    #[error(transparent)]
    OpLog(#[from] OpLogError),
}

impl Classify for OpLookupError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Invalid(_) | Self::Ambiguous(_) => ErrorKind::InvalidArgument,
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::Collected => ErrorKind::Conflict,
            Self::OpLog(error) => error.kind(),
        }
    }
}

impl From<OpStoreError> for OpLookupError {
    fn from(error: OpStoreError) -> Self {
        OpLookupError::OpLog(error.into())
    }
}

/// What [`walk_from`] walked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedWalk {
    /// Operations taken from the walk, the skipped ones included.
    pub examined: usize,
    /// The last operation skipped, to check a page token against.
    pub last_skipped: Option<OperationIdHex>,
    /// The walk reached the root operation.
    pub ended: bool,
}

/// The operation `text` names in `repo`'s store: a full id, or a unique
/// prefix of lowercase hex. Any operation qualifies, not only ancestors of
/// the head.
pub async fn resolve_operation(
    repo: &ReadonlyRepo,
    text: &str,
) -> Result<Operation, OpLookupError> {
    let text = text.trim();
    let valid = !text.is_empty() && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(OpLookupError::Invalid(text.to_owned()));
    }
    let full = 2 * repo.op_store().root_operation_id().as_bytes().len();
    let id = match text.len().cmp(&full) {
        std::cmp::Ordering::Equal => OperationId::try_from_hex(text)
            .ok_or_else(|| OpLookupError::Invalid(text.to_owned()))?,
        std::cmp::Ordering::Greater => return Err(OpLookupError::NotFound(text.to_owned())),
        std::cmp::Ordering::Less => {
            let prefix = HexPrefix::try_from_hex(text)
                .ok_or_else(|| OpLookupError::Invalid(text.to_owned()))?;
            match repo.op_store().resolve_operation_id_prefix(&prefix).await? {
                PrefixResolution::NoMatch => return Err(OpLookupError::NotFound(text.to_owned())),
                PrefixResolution::AmbiguousMatch => {
                    return Err(OpLookupError::Ambiguous(text.to_owned()));
                }
                PrefixResolution::SingleMatch(id) => id,
            }
        }
    };
    match repo.loader().load_operation(&id).await {
        Ok(operation) => Ok(operation),
        Err(OpStoreError::ObjectNotFound { .. }) => Err(OpLookupError::NotFound(text.to_owned())),
        Err(error) => Err(error.into()),
    }
}

/// [`resolve_operation`] as an [`OpEntry`].
pub async fn lookup(repo: &ReadonlyRepo, text: &str) -> Result<OpEntry, OpLookupError> {
    Ok(entry_of(&resolve_operation(repo, text).await?))
}

/// The operation `repo` is loaded at.
pub fn op_id_of(repo: &ReadonlyRepo) -> OperationIdHex {
    OperationIdHex::of(repo.op_id())
}

/// The current operation heads in `repo`'s store, sorted, read without
/// loading or merging them: more than one while concurrent operations
/// are unmerged.
pub async fn op_heads(repo: &ReadonlyRepo) -> Result<Vec<OperationIdHex>, OpLogError> {
    let heads = repo
        .op_heads_store()
        .get_op_heads()
        .await
        .map_err(|error| OpLogError::Load(error.into()))?;
    let mut heads: Vec<OperationIdHex> = heads.iter().map(OperationIdHex::of).collect();
    heads.sort();
    Ok(heads)
}

/// Walks the operation log from `heads` as `jj op log` does (newest end
/// time first among operations whose children were all listed), skipping
/// `skip` operations, then calling `visit` with each until it breaks.
/// Never loads a repository and never writes.
pub async fn walk_from(
    repo: &ReadonlyRepo,
    heads: &[OperationIdHex],
    skip: usize,
    mut visit: impl AsyncFnMut(&Operation) -> ControlFlow<()>,
) -> Result<PinnedWalk, OpLookupError> {
    let mut ops = Vec::with_capacity(heads.len());
    for head in heads {
        match repo.loader().load_operation(&head.to_id()).await {
            Ok(op) => ops.push(op),
            Err(OpStoreError::ObjectNotFound { .. }) => {
                return Err(OpLookupError::NotFound(head.to_string()));
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut stream = std::pin::pin!(walk_ancestors(&ops));
    let mut walk = PinnedWalk {
        examined: 0,
        last_skipped: None,
        ended: true,
    };
    while let Some(op) = stream.next().await {
        let op = op.map_err(collected)?;
        walk.examined += 1;
        if walk.examined <= skip {
            walk.last_skipped = Some(OperationIdHex::of(op.id()));
            continue;
        }
        if visit(&op).await.is_break() {
            walk.ended = false;
            break;
        }
    }
    Ok(walk)
}

/// A walk's failure to read an operation: [`OpLookupError::Collected`]
/// when the operation is gone, which in a walk means GC removed an
/// ancestor of an operation it kept.
fn collected(error: OpStoreError) -> OpLookupError {
    match error {
        OpStoreError::ObjectNotFound { .. } => OpLookupError::Collected,
        error => error.into(),
    }
}

/// What [`locate`] found.
#[derive(Clone, Debug)]
pub enum Located {
    /// The newest operation that ended at or before the time.
    Found(Operation),
    /// Only the root operation is that old: the time is before the oldest
    /// operation the log keeps, which ended at `oldest_end`.
    BeforeRetained {
        /// When the oldest kept operation ended.
        oldest_end: SystemTime,
    },
    /// `budget` operations were examined without reaching the time.
    Exhausted {
        /// When the last operation examined ended.
        examined_to: SystemTime,
    },
}

/// The newest operation that ended at or before `at`, walking from `from`
/// (the op heads when empty) in [`walk_from`]'s order, examining at most
/// `budget` operations (R2.12). The root operation, whose time is the
/// epoch, is found only when the log holds nothing else.
pub async fn locate(
    repo: &ReadonlyRepo,
    from: &[OperationIdHex],
    at: SystemTime,
    budget: usize,
) -> Result<Located, OpLookupError> {
    let heads = if from.is_empty() {
        op_heads(repo).await?
    } else {
        from.to_vec()
    };
    let root = repo.op_store().root_operation_id().clone();
    let mut examined = 0usize;
    let mut last_end = None;
    let mut found = None;
    let mut exhausted = false;
    walk_from(repo, &heads, 0, async |op| {
        if *op.id() == root && last_end.is_some() {
            return ControlFlow::Break(());
        }
        if examined == budget {
            exhausted = true;
            return ControlFlow::Break(());
        }
        examined += 1;
        let end = system_time(op.metadata().time.end);
        if end <= at {
            found = Some(op.clone());
            return ControlFlow::Break(());
        }
        last_end = Some(end);
        ControlFlow::Continue(())
    })
    .await?;
    Ok(match (found, last_end) {
        (Some(op), _) => Located::Found(op),
        (None, Some(end)) if exhausted => Located::Exhausted { examined_to: end },
        (None, Some(oldest_end)) => Located::BeforeRetained { oldest_end },
        (None, None) => Located::Exhausted {
            examined_to: SystemTime::now(),
        },
    })
}

/// Where a reader of the operation log stands (R2.09): the operations up
/// to which it has seen every one, as a set because the log is a graph.
/// Sorted full ids, one unless the log had concurrent heads; an operation
/// is behind the frontier when it is a member or an ancestor of one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Frontier(Vec<OperationIdHex>);

impl Frontier {
    /// A frontier at `ids`.
    pub fn new(ids: impl IntoIterator<Item = OperationIdHex>) -> Frontier {
        let mut ids: Vec<OperationIdHex> = ids.into_iter().collect();
        ids.sort();
        ids.dedup();
        Frontier(ids)
    }

    /// The members, sorted.
    pub fn ids(&self) -> &[OperationIdHex] {
        &self.0
    }

    /// Moves past `entry`, whose parents are behind the frontier or among
    /// the operations already moved past: they leave, it joins. A merge
    /// collapses its parents into one member.
    pub fn advance(&mut self, entry: &OpEntry) {
        self.0.retain(|id| !entry.parents.contains(id));
        if let Err(at) = self.0.binary_search(&entry.id) {
            self.0.insert(at, entry.id.clone());
        }
    }
}

/// What [`walk_after`] found.
#[derive(Clone, Debug)]
pub struct OpRange {
    /// The operations after the frontier, each after its parents.
    pub operations: Vec<Operation>,
    /// Frontier members that are not heads and that no operation in the
    /// range has as a parent: not in the history the heads reach (dropped
    /// from the op heads, or rewritten). Empty when `truncated`.
    pub unreached: Vec<OperationIdHex>,
    /// More than the limit's operations are after the frontier;
    /// `operations` is empty.
    pub truncated: bool,
}

/// An operation ordered by end time, then id, as jj's own walks order
/// them.
struct ByEnd(Operation);

impl ByEnd {
    fn key(&self) -> (i64, &OperationId) {
        (self.0.metadata().time.end.timestamp.0, self.0.id())
    }
}

impl PartialEq for ByEnd {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for ByEnd {}

impl PartialOrd for ByEnd {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ByEnd {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

/// Where [`walk_after`] has got to with one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// Queued, not behind the frontier as far as the walk knows.
    Wanted,
    /// Behind the frontier, not walked yet: queued, or only marked.
    Unwanted { queued: bool },
    /// Behind the frontier and walked.
    Behind,
    /// Walked and kept.
    Kept,
}

/// The operations that are ancestors of `heads` (or heads) and not behind
/// `frontier`, each after its parents; with `frontier` empty, every
/// ancestor of `heads`. Walks newest end time first from the heads and the
/// frontier together, marking the frontier's ancestors as it reaches them,
/// and stops when only those are left to walk, so it reads about as many
/// operations as it returns; jj-lib's `walk_ancestors_range` does the same
/// but reads its first chunk without a bound. Past `limit` kept operations
/// it stops with `truncated`. An operation behind the frontier whose
/// parent is gone from the store (collected by GC) is walked no further.
/// Never loads a repository and never writes.
pub async fn walk_after(
    repo: &ReadonlyRepo,
    heads: &[OperationIdHex],
    frontier: &Frontier,
    limit: usize,
) -> Result<OpRange, OpLookupError> {
    let mut seen: HashMap<OperationId, Seen> = HashMap::new();
    let mut queue = BinaryHeap::new();
    let mut kept: HashMap<OperationId, Operation> = HashMap::new();
    let mut wanted_queued = 0_usize;
    for id in frontier.ids() {
        let op = load_named(repo, id).await?;
        seen.insert(op.id().clone(), Seen::Unwanted { queued: true });
        queue.push(ByEnd(op));
    }
    for id in heads {
        let op = load_named(repo, id).await?;
        if !seen.contains_key(op.id()) {
            seen.insert(op.id().clone(), Seen::Wanted);
            wanted_queued += 1;
            queue.push(ByEnd(op));
        }
    }
    let mut truncated = false;
    while wanted_queued > 0 {
        let Some(ByEnd(op)) = queue.pop() else { break };
        if seen.get(op.id()) == Some(&Seen::Unwanted { queued: true }) {
            seen.insert(op.id().clone(), Seen::Behind);
            for parent in op.parent_ids() {
                unwant(parent, &mut seen, &mut kept, &mut wanted_queued);
            }
        } else {
            wanted_queued -= 1;
            if kept.len() == limit {
                truncated = true;
                break;
            }
            seen.insert(op.id().clone(), Seen::Kept);
            kept.insert(op.id().clone(), op.clone());
        }
        for parent in parents(&op, seen.get(op.id()) == Some(&Seen::Behind)).await? {
            match seen.get(parent.id()) {
                None => {
                    seen.insert(parent.id().clone(), Seen::Wanted);
                    wanted_queued += 1;
                    queue.push(ByEnd(parent));
                }
                // Marked through a child, not walked: walk it so its own
                // ancestors get marked.
                Some(Seen::Unwanted { queued: false }) => {
                    seen.insert(parent.id().clone(), Seen::Unwanted { queued: true });
                    queue.push(ByEnd(parent));
                }
                Some(_) => {}
            }
        }
    }
    if truncated {
        return Ok(OpRange {
            operations: Vec::new(),
            unreached: Vec::new(),
            truncated,
        });
    }
    let operations = parents_first(kept);
    let reached: HashSet<&OperationId> = operations
        .iter()
        .flat_map(|op| op.parent_ids().iter())
        .collect();
    let unreached = frontier
        .ids()
        .iter()
        .filter(|id| !heads.contains(id) && !reached.contains(&id.to_id()))
        .cloned()
        .collect();
    Ok(OpRange {
        operations,
        unreached,
        truncated,
    })
}

/// `op`'s parents. Behind the frontier, a missing one is skipped: GC keeps
/// everything the heads reach, so what it collected is behind the frontier
/// too, and a frontier from before a GC (its old operations kept by the undo
/// window, their oldest parent collected) is then reported as unreached.
async fn parents(op: &Operation, behind: bool) -> Result<Vec<Operation>, OpLookupError> {
    if !behind {
        return Ok(op.parents().await?);
    }
    let store = op.op_store();
    let mut found = Vec::with_capacity(op.parent_ids().len());
    for id in op.parent_ids() {
        match store.read_operation(id).await {
            Ok(data) => found.push(Operation::new(Arc::clone(&store), id.clone(), data)),
            Err(OpStoreError::ObjectNotFound { .. }) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(found)
}

/// Marks `id` and, if the walk kept them, its kept ancestors as behind the
/// frontier: an operation kept before a later-ending descendant of the
/// frontier reached it (clocks out of step) is taken back.
fn unwant(
    id: &OperationId,
    seen: &mut HashMap<OperationId, Seen>,
    kept: &mut HashMap<OperationId, Operation>,
    wanted_queued: &mut usize,
) {
    let mut pending = vec![id.clone()];
    while let Some(id) = pending.pop() {
        match seen.get(&id).copied() {
            None => {
                seen.insert(id, Seen::Unwanted { queued: false });
            }
            Some(Seen::Wanted) => {
                *wanted_queued -= 1;
                seen.insert(id, Seen::Unwanted { queued: true });
            }
            Some(Seen::Kept) => {
                if let Some(op) = kept.remove(&id) {
                    pending.extend(op.parent_ids().iter().cloned());
                }
                seen.insert(id, Seen::Behind);
            }
            Some(Seen::Unwanted { .. } | Seen::Behind) => {}
        }
    }
}

/// `ops` with every operation after its parents among them, oldest end
/// time first where the graph leaves a choice.
fn parents_first(mut ops: HashMap<OperationId, Operation>) -> Vec<Operation> {
    let mut waiting: HashMap<OperationId, usize> = HashMap::new();
    let mut children: HashMap<OperationId, Vec<OperationId>> = HashMap::new();
    let mut ready = BinaryHeap::new();
    for op in ops.values() {
        let parents = op
            .parent_ids()
            .iter()
            .filter(|parent| ops.contains_key(*parent))
            .count();
        for parent in op.parent_ids().iter().filter(|p| ops.contains_key(*p)) {
            children
                .entry(parent.clone())
                .or_default()
                .push(op.id().clone());
        }
        if parents == 0 {
            ready.push(Reverse(ByEnd(op.clone())));
        } else {
            waiting.insert(op.id().clone(), parents);
        }
    }
    let mut ordered = Vec::with_capacity(ops.len());
    while let Some(Reverse(ByEnd(op))) = ready.pop() {
        for child in children.remove(op.id()).unwrap_or_default() {
            if let Some(count) = waiting.get_mut(&child) {
                *count -= 1;
                if *count == 0 {
                    waiting.remove(&child);
                    if let Some(child) = ops.remove(&child) {
                        ready.push(Reverse(ByEnd(child)));
                    }
                }
            }
        }
        ops.remove(op.id());
        ordered.push(op);
    }
    ordered
}

/// The operation `id` names, which must exist.
async fn load_named(repo: &ReadonlyRepo, id: &OperationIdHex) -> Result<Operation, OpLookupError> {
    match repo.loader().load_operation(&id.to_id()).await {
        Ok(op) => Ok(op),
        Err(OpStoreError::ObjectNotFound { .. }) => Err(OpLookupError::NotFound(id.to_string())),
        Err(error) => Err(error.into()),
    }
}

/// `repo`'s store loaded at `operation`, with that operation's view and an
/// index covering it.
pub async fn load_at(
    repo: &ReadonlyRepo,
    operation: &Operation,
) -> Result<Arc<ReadonlyRepo>, OpLogError> {
    Ok(repo.loader().load_at(operation).await?)
}

/// Repositories [`load_at_shared`] built over a borrowed index, while they
/// live.
static SHARED: std::sync::Mutex<Vec<std::sync::Weak<ReadonlyRepo>>> =
    std::sync::Mutex::new(Vec::new());

/// Whether `repo` borrows a later head's commit index ([`load_at_shared`]).
pub fn is_shared(repo: &ReadonlyRepo) -> bool {
    SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|weak| std::ptr::eq(weak.as_ptr(), repo))
}

/// `head`'s store loaded at `operation`, borrowing `head`'s commit index
/// when that index holds every commit `operation`'s view references
/// (R2.12): reads start from the view's heads and working copies, and the
/// index is closed under ancestry, so a superset changes no visible set.
/// Three lookups do see the later commits: one named by commit id resolves
/// as hidden instead of not found, and change offsets (`<id>/<n>`) and the
/// uniqueness of a prefix count them; [`super::revset`] resolves the last
/// two against jj's own index ([`is_shared`]). Otherwise [`load_at`], which
/// has jj build and save an index for that operation: after GC's `reinit`,
/// a full one per operation.
pub async fn load_at_shared(
    head: &Arc<ReadonlyRepo>,
    operation: &Operation,
) -> Result<Arc<ReadonlyRepo>, OpLogError> {
    if operation.id() == head.op_id() {
        return Ok(Arc::clone(head));
    }
    let view = operation.view().await?;
    let Some(index) = head.readonly_index().downcast_ref::<DefaultReadonlyIndex>() else {
        return load_at(head, operation).await;
    };
    for id in view.all_referenced_commit_ids() {
        let known = head
            .index()
            .has_id(id)
            .await
            .map_err(|error| OpLogError::Commit(BackendError::Other(error.into())))?;
        if !known {
            return load_at(head, operation).await;
        }
    }
    let repo = head
        .loader()
        .create_from(operation.clone(), view, Box::new(index.clone()));
    let mut shared = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    shared.retain(|weak| weak.strong_count() > 0);
    shared.push(Arc::downgrade(&repo));
    Ok(repo)
}

/// `operation` as an [`OpEntry`].
pub fn entry(operation: &Operation) -> OpEntry {
    entry_of(operation)
}

fn entry_of(op: &Operation) -> OpEntry {
    let metadata = op.metadata();
    OpEntry {
        id: OperationIdHex::of(op.id()),
        parents: op.parent_ids().iter().map(OperationIdHex::of).collect(),
        description: metadata.description.clone(),
        start: system_time(metadata.time.start),
        end: system_time(metadata.time.end),
        hostname: metadata.hostname.clone(),
        username: metadata.username.clone(),
        is_snapshot: metadata.is_snapshot,
        workspace: metadata
            .workspace_name
            .as_ref()
            .map(|name| name.as_str().to_owned()),
        attributes: metadata.attributes.clone(),
    }
}

/// A jj timestamp as a [`SystemTime`].
pub(crate) fn system_time(timestamp: Timestamp) -> SystemTime {
    let millis = timestamp.timestamp.0;
    let offset = Duration::from_millis(millis.unsigned_abs());
    if millis >= 0 {
        UNIX_EPOCH + offset
    } else {
        UNIX_EPOCH - offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef";

    #[test]
    fn marks_split_back_and_a_web_call_takes_the_owner() {
        let token = RemoteToken {
            id: "tok".to_owned(),
            name: "phone".to_owned(),
        };
        let remote = token.mark("claude");
        assert_eq!(unmark(&remote).agent, Some("claude"));
        assert_eq!(unmark(&remote).remote, Some(token));
        let web = mark_web("", "0123456789abcdef");
        assert_eq!(unmark(&web).agent, None);
        assert_eq!(unmark(&web).web, Some("0123456789abcdef"));
        assert_eq!(unmark("claude").agent, Some("claude"));
        let owned = agent_or(Some(web), "owner@host");
        assert_eq!(unmark(&owned).agent, Some("owner@host"));
        assert_eq!(unmark(&owned).web, Some("0123456789abcdef"));
        assert_eq!(agent_or(None, "owner@host"), "owner@host");
        assert_eq!(agent_or(Some(remote.clone()), "owner@host"), remote);
    }

    fn entry(description: &str, is_snapshot: bool) -> OpEntry {
        in_workspace(description, is_snapshot, "default")
    }

    fn in_workspace(description: &str, is_snapshot: bool, workspace: &str) -> OpEntry {
        OpEntry {
            id: "00".parse().unwrap(),
            parents: Vec::new(),
            description: description.to_owned(),
            start: UNIX_EPOCH,
            end: UNIX_EPOCH,
            hostname: String::new(),
            username: String::new(),
            is_snapshot,
            workspace: Some(workspace.to_owned()),
            attributes: BTreeMap::new(),
        }
    }

    fn child(id: &str, parents: &[&str]) -> OpEntry {
        OpEntry {
            id: id.parse().unwrap(),
            parents: parents.iter().map(|p| p.parse().unwrap()).collect(),
            ..entry("op", false)
        }
    }

    fn ids(frontier: &Frontier) -> Vec<&str> {
        frontier.ids().iter().map(OperationIdHex::as_str).collect()
    }

    #[test]
    fn frontiers_advance() {
        let mut frontier = Frontier::new(["bb".parse().unwrap(), "aa".parse().unwrap()]);
        assert_eq!(ids(&frontier), ["aa", "bb"], "sorted");
        // A branch from an older operation adds a member.
        frontier.advance(&child("cc", &["00"]));
        assert_eq!(ids(&frontier), ["aa", "bb", "cc"]);
        frontier.advance(&child("dd", &["aa"]));
        assert_eq!(ids(&frontier), ["bb", "cc", "dd"]);
        // A merge collapses its parents.
        frontier.advance(&child("ee", &["bb", "cc", "dd"]));
        assert_eq!(ids(&frontier), ["ee"]);
        frontier.advance(&child("ee", &["bb"]));
        assert_eq!(ids(&frontier), ["ee"], "no duplicates");
    }

    fn mark(description: &str) -> Option<SnapshotMarkKind> {
        let mark = is_reef_snapshot(&entry(description, true))?;
        assert_eq!(mark.workspace_id, ID, "{description}");
        Some(mark.kind)
    }

    #[test]
    fn snapshot_descriptions_are_recognized() {
        assert_eq!(
            mark(&format!("reef: snapshot workspace {ID}")),
            Some(SnapshotMarkKind::Snapshot)
        );
        for reason in ["released", "lease expired", "shutdown"] {
            assert_eq!(
                mark(&format!(
                    "reef: final snapshot of workspace {ID} ({reason})"
                )),
                Some(SnapshotMarkKind::Final),
                "{reason}"
            );
        }
        assert_eq!(
            mark(&format!("reef: move workspace {ID} to 0a1b2c3d")),
            Some(SnapshotMarkKind::Move)
        );
    }

    #[test]
    fn other_operations_are_not_reef_snapshots() {
        for description in [
            "snapshot working copy",
            "reef: create workspace 0123456789abcdef",
            "reef: release workspace 0123456789abcdef",
            "reef: snapshot workspace ",
            "reef: snapshot workspace 0123456789abcdef extra",
            "reef: final snapshot of workspace 0123456789abcdef",
            "reef: final snapshot of workspace 0123456789abcdef ()",
            "reef: move workspace 0123456789abcdef to ",
            "reef: move workspace 0123456789abcdef",
            "custom description",
        ] {
            assert_eq!(
                is_reef_snapshot(&entry(description, true)),
                None,
                "{description:?}"
            );
        }
        // The right description on an operation that is not a snapshot.
        let description = format!("reef: snapshot workspace {ID}");
        assert_eq!(is_reef_snapshot(&entry(&description, false)), None);
        // Not a Reef workspace's name.
        for workspace in ["reef-", "reef-xyz", "agent-0123456789abcdef"] {
            let op = in_workspace("custom description", true, workspace);
            assert_eq!(is_reef_snapshot(&op), None, "{workspace}");
        }
    }

    // A custom description given through the `Snapshot` RPC, and `jj` run
    // inside a Reef workspace: the workspace name marks them.
    #[test]
    fn reef_workspace_snapshots_are_recognized_by_name() {
        let name = format!("reef-{ID}");
        for description in ["wip before refactor", "snapshot working copy"] {
            let mark = is_reef_snapshot(&in_workspace(description, true, &name)).unwrap();
            assert_eq!(mark.workspace_id, ID);
            assert_eq!(mark.kind, SnapshotMarkKind::Snapshot);
        }
        assert_eq!(
            is_reef_snapshot(&in_workspace("wip", false, &name)),
            None,
            "not a snapshot"
        );
        // The description's own form still sets the kind.
        let fin = format!("reef: final snapshot of workspace {ID} (released)");
        let mark = is_reef_snapshot(&in_workspace(&fin, true, &name)).unwrap();
        assert_eq!(mark.kind, SnapshotMarkKind::Final);
    }

    #[test]
    fn undo_attribute_encodes_format_one() {
        let attr = UndoAttr::new("agent", "own");
        assert_eq!(
            attr.encode(),
            r#"{"format":1,"actor":"agent","scope":"own"}"#
        );
        assert_eq!(UndoAttr::decode(&attr.encode()), Some(attr.clone()));
        // The record's id and the dependents are read; unknown keys are
        // ignored.
        assert_eq!(
            UndoAttr::decode(
                r#"{"format":1,"actor":"human","scope":"person","id":"und_0123456789abcdef"}"#
            ),
            Some(UndoAttr::new("human", "person").with_id("und_0123456789abcdef"))
        );
        // Another format, or nonsense, reads as none.
        assert_eq!(
            UndoAttr::decode(r#"{"format":2,"actor":"agent","scope":"own"}"#),
            None
        );
        assert_eq!(UndoAttr::decode("not json"), None);
    }

    #[test]
    fn op_meta_carries_the_undo_attribute() {
        let meta = OpMeta::new(OpKind::Undo, "test: undo").undo(UndoAttr::new("agent", "own"));
        assert_eq!(
            meta.undo,
            Some(UndoAttr {
                format: 1,
                actor: "agent".to_owned(),
                scope: "own".to_owned(),
                id: None,
                dependents: Vec::new(),
            })
        );
        assert_eq!(OpMeta::new(OpKind::Undo, "test: undo").undo, None);
    }

    #[test]
    fn write_descriptions_classify_without_attributes() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for (description, kind) in [
            (format!("{DESCRIBE_PREFIX}{commit}"), OpKind::Describe),
            (format!("{ABANDON_PREFIX}{commit}"), OpKind::Abandon),
            (format!("{REVERT_PREFIX}{commit}"), OpKind::Undo),
            (format!("{EDIT_PREFIX}{commit}"), OpKind::Edit),
            (format!("{NEW_CHANGE_PREFIX}{commit}"), OpKind::Edit),
        ] {
            let mut op = entry(&description, false);
            op.workspace = None;
            op.parents = vec!["01".parse().unwrap()];
            let class = classify(&op);
            assert_eq!(class.kind, Some(kind), "{description}");
            assert_eq!(class.workspace_id, None, "{description}");
        }
    }
}
