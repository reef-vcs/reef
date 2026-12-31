//! The brief form of [`json`]'s values (issue #114, ADR 0045): what `reef`
//! prints on a pipe unless asked for `-o json`, and what `reef mcp`'s
//! `list_workspaces`, `get_status` and `get_diff` return. Each view borrows
//! the full value, so the two cannot drift, and holds to three rules:
//!
//! 1. **Subset.** Every key is where the full document has it, with the
//!    same value. Keys are only left out, never renamed; values are never
//!    shortened.
//! 2. **Zero values are left out**: `null`, `false`, `0`, `""` and `[]`. A
//!    reader takes a missing key as its zero value. A view keeps some keys
//!    whatever their value, such as a count that answers a question, where
//!    0 must show; each type says which.
//! 3. **Dropped keys** are left out whatever their value; each type lists
//!    them.
//!
//! A view of a read at an operation the request named (`--at-op`, `--at`)
//! keeps `at_operation` (`read_at`, #126); a read at head leaves it out,
//! since it would only name the head.
//!
//! The full JSON stays the interface for programs; which keys a view keeps
//! may change in a minor release, the rules may not.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::Serialize;

use crate::json::{self, FileSymbolDiff, Hunk, SymbolDiffSummary};

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A workspace: who holds it and how many files it changed. Always `id`
/// and `owner`; `changed_file_count` when counted, even 0; `state` when not
/// `active`; `divergent` and `attention` when set; `repo_id` only in a
/// list spanning several repositories ([`workspaces`]). Dropped: `purpose`,
/// `change_id`, `change_id_reverse_hex`, `commit_id`, `backend`, `path`,
/// `created_at`, `last_snapshot_at`, `last_snapshot_op`, `lease`,
/// `watcher`, `watch_state`, `local_snapshot_count`, `stores`; `ws inspect
/// <id>` has them. `disk` only while the disk level is not `ok` (#272), as
/// [`Disk`]. `overlaps` and `overlap_count` when there are any (#263), as
/// [`Overlap`]. `workspaces_above` and `workspaces_above_count` when
/// another workspace is built on its change (#771), as [`WorkspaceAbove`],
/// and `workspaces_above_unread` when that could not be read (#738).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Workspace")]
pub struct Workspace<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_id: Option<&'a str>,
    owner: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    divergent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    attention: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_file_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disk: Option<Disk>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<Overlap<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    overlap_count: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    workspaces_above: Vec<WorkspaceAbove<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    workspaces_above_count: u32,
    #[serde(skip_serializing_if = "is_false")]
    workspaces_above_unread: bool,
}

/// A workspace built on another's change (#424). Always `id` and `owner`.
/// Dropped: `commit_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.WorkspaceAbove")]
pub struct WorkspaceAbove<'a> {
    id: &'a str,
    owner: &'a str,
}

impl<'a> From<&'a json::WorkspaceAbove> for WorkspaceAbove<'a> {
    fn from(above: &'a json::WorkspaceAbove) -> Self {
        Self {
            id: &above.id,
            owner: &above.owner,
        }
    }
}

/// Another open change on the same paths (#263). Always
/// `change_id_reverse_hex`, `owner`, `paths` and `path_count`;
/// `workspace_id` and `active` when set. Dropped: `change_id`, `commit_id`,
/// `written_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Overlap")]
pub struct Overlap<'a> {
    change_id_reverse_hex: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
    owner: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    active: bool,
    paths: &'a [String],
    path_count: u32,
}

impl<'a> From<&'a json::Overlap> for Overlap<'a> {
    fn from(overlap: &'a json::Overlap) -> Self {
        Self {
            change_id_reverse_hex: &overlap.change_id_reverse_hex,
            workspace_id: overlap.workspace_id.as_deref(),
            owner: &overlap.owner,
            active: overlap.active,
            paths: &overlap.paths,
            path_count: overlap.path_count,
        }
    }
}

/// A workspace's disk figure, while the disk level is not `ok` (#272):
/// `unshared_bytes` where the filesystem tells, else `tracked_bytes` and
/// `build_bytes`. Dropped: `files`, `measured_at`, `incomplete`, `largest`,
/// `missing_dependencies`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.WorkspaceDisk")]
#[expect(clippy::struct_field_names, reason = "the full type's keys")]
pub struct Disk {
    #[serde(skip_serializing_if = "Option::is_none")]
    unshared_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracked_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_bytes: Option<u64>,
}

impl From<&json::WorkspaceDisk> for Disk {
    fn from(disk: &json::WorkspaceDisk) -> Self {
        match disk.unshared_bytes {
            Some(unshared) => Self {
                unshared_bytes: Some(unshared),
                tracked_bytes: None,
                build_bytes: None,
            },
            None => Self {
                unshared_bytes: None,
                tracked_bytes: Some(disk.tracked_bytes),
                build_bytes: Some(disk.build_bytes),
            },
        }
    }
}

/// Adds each workspace's `disk` to `views`, made from `list` in order: for
/// a list printed while the disk level is not `ok`.
pub fn show_disk<'a>(views: &mut [Workspace<'a>], list: &'a [json::Workspace]) {
    for (view, ws) in views.iter_mut().zip(list) {
        view.disk = ws.disk.as_ref().map(Disk::from);
    }
}

impl<'a> From<&'a json::Workspace> for Workspace<'a> {
    fn from(ws: &'a json::Workspace) -> Self {
        Self {
            id: &ws.id,
            repo_id: None,
            owner: &ws.owner,
            state: (!ws.state.is_empty() && ws.state != "active").then_some(ws.state.as_str()),
            divergent: ws.divergent,
            attention: ws.attention.map(|mark| mark.name),
            changed_file_count: ws.changed_file_count,
            disk: None,
            overlaps: ws.overlaps.iter().map(Overlap::from).collect(),
            overlap_count: ws.overlap_count,
            workspaces_above: ws
                .workspaces_above
                .iter()
                .map(WorkspaceAbove::from)
                .collect(),
            workspaces_above_count: ws.workspaces_above_count,
            workspaces_above_unread: ws.workspaces_above_unread,
        }
    }
}

/// `list`'s brief views, each with its `repo_id` when the list spans more
/// than one repository: for a list read whole, as `reef ws list` reads it.
pub fn workspaces(list: &[json::Workspace]) -> Vec<Workspace<'_>> {
    let repos: BTreeSet<&str> = list.iter().map(|ws| ws.repo_id.as_str()).collect();
    if repos.len() > 1 {
        workspaces_with_repo(list)
    } else {
        list.iter().map(Workspace::from).collect()
    }
}

/// `list`'s brief views, each with its `repo_id`: for a page of a list
/// that may span repositories, whose other pages this one cannot see.
pub fn workspaces_with_repo(list: &[json::Workspace]) -> Vec<Workspace<'_>> {
    list.iter()
        .map(|ws| Workspace {
            repo_id: Some(&ws.repo_id),
            ..Workspace::from(ws)
        })
        .collect()
}

/// A change. Always `change_id_reverse_hex`; `commit_id` only when
/// `divergent`, since then the change id names more than one commit; the
/// description and flags when set, `description_cut` when the daemon cut
/// the description to its listed bound (#431). Dropped: `change_id`,
/// `parent_commit_ids`, `parent_change_ids`, `author`, `committer`,
/// `tree_id`, `jj_workspaces`, and `subject`, except in
/// [`Change::summary`], which keeps `subject` and drops `description`.
/// `lifecycle` only when a transition was recorded (R3.09), as
/// [`Lifecycle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Change")]
#[expect(clippy::struct_excessive_bools, reason = "the full type's flags")]
#[expect(clippy::struct_field_names, reason = "the full type's keys")]
pub struct Change<'a> {
    change_id_reverse_hex: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_id: Option<&'a str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    description_cut: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    subject: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    empty: bool,
    #[serde(skip_serializing_if = "is_false")]
    conflict: bool,
    #[serde(skip_serializing_if = "is_false")]
    divergent: bool,
    #[serde(skip_serializing_if = "is_false")]
    immutable: bool,
    #[serde(skip_serializing_if = "is_false")]
    hidden: bool,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    bookmarks: &'a [String],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    workspace_ids: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle: Option<Lifecycle<'a>>,
}

/// A recorded lifecycle (R3.09). Always `state`; `round` and `amended` when
/// set; `superseded_by` when set. Dropped: `recorded` (always true here),
/// `commit_id`, `destination`, `last`, `visible`; `proposal show` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.ChangeLifecycle")]
pub struct Lifecycle<'a> {
    state: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    round: u32,
    #[serde(skip_serializing_if = "is_false")]
    amended: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<&'a str>,
}

impl<'a> Lifecycle<'a> {
    /// The brief view of `lifecycle` when it was recorded; `None` for a
    /// derived one.
    pub fn of(lifecycle: &'a json::ChangeLifecycle) -> Option<Self> {
        lifecycle.recorded.then(|| Self {
            state: &lifecycle.state,
            round: lifecycle.round,
            amended: lifecycle.amended,
            superseded_by: lifecycle.superseded_by.as_deref(),
        })
    }
}

/// A recorded transition (R3.09). Always `change_id_reverse_hex` and `to`;
/// `from`, `cause`, `round`, `reason`, `superseded_by`, `agent`, `actor`
/// and `recorded_at` when set. Dropped: `id`, `change_id`, `commit_id`,
/// `destination`, `undoes_operation_id`, `operation_id`,
/// `operation_collected`, `identity`, `session_id`, `remote`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.ChangeTransition")]
pub struct ChangeTransition<'a> {
    change_id_reverse_hex: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<&'a str>,
    #[serde(skip_serializing_if = "is_zero")]
    round: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_at: Option<&'a str>,
}

impl<'a> From<&'a json::ChangeTransition> for ChangeTransition<'a> {
    fn from(transition: &'a json::ChangeTransition) -> Self {
        Self {
            change_id_reverse_hex: &transition.change_id_reverse_hex,
            from: transition.from.as_deref(),
            to: transition.to.as_deref(),
            cause: transition.cause.as_deref(),
            round: transition.round,
            reason: transition.reason.as_deref(),
            superseded_by: transition.superseded_by.as_deref(),
            agent: transition.agent.as_deref(),
            actor: transition.actor.as_deref(),
            recorded_at: transition.recorded_at.as_deref(),
        }
    }
}

/// A recorded lifecycle in a listing (R3.09). Always
/// `change_id_reverse_hex`; `lifecycle` as [`Lifecycle`]; `proposed_by`
/// when set. Dropped: `change_id`, `change`; `proposal show` has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Proposal")]
pub struct Proposal<'a> {
    change_id_reverse_hex: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle: Option<Lifecycle<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposed_by: Option<&'a str>,
    /// What the automatic service is doing about it (R3.45).
    #[serde(skip_serializing_if = "Option::is_none")]
    automatic: Option<AutomaticStatus<'a>>,
}

impl<'a> From<&'a json::Proposal> for Proposal<'a> {
    fn from(proposal: &'a json::Proposal) -> Self {
        Self {
            change_id_reverse_hex: &proposal.change_id_reverse_hex,
            lifecycle: proposal.lifecycle.as_ref().and_then(Lifecycle::of),
            proposed_by: proposal.proposed_by.as_deref(),
            automatic: proposal.automatic.as_ref().map(AutomaticStatus::from),
        }
    }
}

/// What the automatic service is doing about a proposal (R3.45). Always
/// `state` and `message`; `job_ids`, `landing_id` and `next` when set.
/// Dropped: `missing` (the message names it), `reason`, `evaluated_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.AutomaticStatus")]
pub struct AutomaticStatus<'a> {
    state: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    job_ids: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    landing_id: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    next: &'a [String],
}

impl<'a> From<&'a json::AutomaticStatus> for AutomaticStatus<'a> {
    fn from(status: &'a json::AutomaticStatus) -> Self {
        Self {
            state: &status.state,
            message: &status.message,
            job_ids: &status.job_ids,
            landing_id: status.landing_id.as_deref(),
            next: &status.next,
        }
    }
}

/// What a transition recorded (R3.09). Always `change`; `lifecycle` when
/// recorded; `operation_id` when one was recorded; `transitions` when it
/// recorded a stack's: more than one, or one below an unchanged change
/// (R3.10). Dropped: `transition` (the
/// lifecycle's state and round say it), `snapshot_operation_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Transitioned")]
pub struct Transitioned<'a> {
    change: Change<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle: Option<Lifecycle<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<&'a str>,
    /// For a stack's transition, every change's (R3.10).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    transitions: Vec<ChangeTransition<'a>>,
}

impl<'a> From<&'a json::Transitioned> for Transitioned<'a> {
    fn from(transitioned: &'a json::Transitioned) -> Self {
        Self {
            change: Change::from(&transitioned.change),
            lifecycle: transitioned.lifecycle.as_ref().and_then(Lifecycle::of),
            operation_id: transitioned.operation_id.as_deref(),
            transitions: if transitioned.transitions.len() > 1
                || (transitioned.transition.is_none() && !transitioned.transitions.is_empty())
            {
                transitioned
                    .transitions
                    .iter()
                    .map(ChangeTransition::from)
                    .collect()
            } else {
                Vec::new()
            },
        }
    }
}

/// `reef proposal show` (R3.09): the change as [`Change`], its
/// transitions as [`ChangeTransition`], newest first, and the changes below
/// it in its stack as [`Change`], bottom first (R3.10).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.ProposalHistory")]
pub struct ProposalHistory<'a> {
    change: Change<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    transitions: Vec<ChangeTransition<'a>>,
    /// The changes below it in its stack (R3.10).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stack: Vec<Change<'a>>,
    /// What the automatic service is doing about it (R3.45).
    #[serde(skip_serializing_if = "Option::is_none")]
    automatic: Option<AutomaticStatus<'a>>,
    /// The conflicts it resolved (R3.28), in full.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    resolutions: &'a [json::ConflictResolution],
}

impl<'a> From<&'a json::ProposalHistory> for ProposalHistory<'a> {
    fn from(history: &'a json::ProposalHistory) -> Self {
        Self {
            change: Change::from(&history.change),
            transitions: history
                .transitions
                .iter()
                .map(ChangeTransition::from)
                .collect(),
            stack: history.stack.iter().map(Change::from).collect(),
            automatic: history.automatic.as_ref().map(AutomaticStatus::from),
            resolutions: &history.resolutions,
        }
    }
}

impl<'a> Change<'a> {
    /// A change that is not the reader's own, such as trunk or a parent in
    /// a status (#262): its `subject` instead of its `description`, which a
    /// squash-merged pull request can make kilobytes long.
    pub fn summary(change: &'a json::Change) -> Self {
        Self {
            description: "",
            // No description, so none of it is cut.
            description_cut: false,
            subject: &change.subject,
            ..Self::from(change)
        }
    }
}

impl<'a> From<&'a json::Change> for Change<'a> {
    fn from(change: &'a json::Change) -> Self {
        Self {
            change_id_reverse_hex: &change.change_id_reverse_hex,
            commit_id: change.divergent.then_some(change.commit_id.as_str()),
            description: &change.description,
            description_cut: change.description_cut,
            subject: "",
            empty: change.empty,
            conflict: change.conflict,
            divergent: change.divergent,
            immutable: change.immutable,
            hidden: change.hidden,
            bookmarks: &change.bookmarks,
            tags: &change.tags,
            workspace_ids: &change.workspace_ids,
            lifecycle: change.lifecycle.as_ref().and_then(Lifecycle::of),
        }
    }
}

/// A changed path. Always `path` and `kind`; `old_path` when set; a side's
/// type only when it is not `file`: a missing type is `file` when that side
/// exists, and no side when it does not (`added` has no old side, `deleted`
/// no new side).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.FileChange")]
pub struct FileChange<'a> {
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_type: Option<&'a str>,
}

/// A side's type as the brief keeps it: `None` for `file` and for no side.
fn entry_type(entry: Option<&str>) -> Option<&str> {
    entry.filter(|entry| *entry != "file")
}

impl<'a> From<&'a json::FileChange> for FileChange<'a> {
    fn from(change: &'a json::FileChange) -> Self {
        Self {
            path: &change.path,
            kind: change.kind.as_deref(),
            old_path: change.old_path.as_deref(),
            old_type: entry_type(change.old_type.as_deref()),
            new_type: entry_type(change.new_type.as_deref()),
        }
    }
}

/// One file of a diff: its [`FileChange`], and its flags, line counts,
/// hunks and symbols when set. Nothing is dropped: the view is lossless.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.FileDiff")]
#[expect(clippy::struct_excessive_bools, reason = "the full type's flags")]
pub struct FileDiff<'a> {
    #[serde(flatten)]
    change: FileChange<'a>,
    #[serde(skip_serializing_if = "is_false")]
    binary: bool,
    #[serde(skip_serializing_if = "is_false")]
    conflict: bool,
    #[serde(skip_serializing_if = "is_zero")]
    lines_added: u32,
    #[serde(skip_serializing_if = "is_zero")]
    lines_removed: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    hunks: &'a [Hunk],
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    old_no_final_newline: bool,
    #[serde(skip_serializing_if = "is_false")]
    new_no_final_newline: bool,
    #[serde(skip_serializing_if = "is_false")]
    too_large: bool,
    #[serde(skip_serializing_if = "is_false")]
    invalid_utf8: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<&'a FileSymbolDiff>,
}

impl<'a> From<&'a json::FileDiff> for FileDiff<'a> {
    fn from(diff: &'a json::FileDiff) -> Self {
        Self {
            change: FileChange::from(&diff.change),
            binary: diff.binary,
            conflict: diff.conflict,
            lines_added: diff.lines_added,
            lines_removed: diff.lines_removed,
            hunks: &diff.hunks,
            truncated: diff.truncated,
            old_no_final_newline: diff.old_no_final_newline,
            new_no_final_newline: diff.new_no_final_newline,
            too_large: diff.too_large,
            invalid_utf8: diff.invalid_utf8,
            symbols: diff.symbols.as_ref(),
        }
    }
}

/// `reef diff`: always the two sides, `total_files` and `files`; the symbol
/// summary when present. Dropped at head: `at_operation`, which
/// [`Diff::read_at`] keeps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Diff")]
pub struct Diff<'a> {
    from_commit_ids: &'a [String],
    to_commit_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    at_operation: Option<&'a str>,
    total_files: u32,
    files: Vec<FileDiff<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol_summary: Option<&'a SymbolDiffSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tests: Option<&'a json::TestChanges>,
}

impl<'a> From<&'a json::Diff> for Diff<'a> {
    fn from(diff: &'a json::Diff) -> Self {
        Self {
            from_commit_ids: &diff.from_commit_ids,
            to_commit_id: &diff.to_commit_id,
            at_operation: None,
            total_files: diff.total_files,
            files: diff.files.iter().map(FileDiff::from).collect(),
            symbol_summary: diff.symbol_summary.as_ref(),
            tests: diff.tests.as_ref(),
        }
    }
}

impl<'a> Diff<'a> {
    /// The view of a diff read at an operation the request named: lossless,
    /// `at_operation` included.
    #[must_use]
    pub fn read_at(diff: &'a json::Diff) -> Self {
        Self {
            at_operation: named(&diff.at_operation),
            ..Self::from(diff)
        }
    }
}

/// The operation a named read was answered at, unless empty (rule 2).
fn named(at_operation: &str) -> Option<&str> {
    (!at_operation.is_empty()).then_some(at_operation)
}

/// `reef status`. Dropped: `repository`; at head also `at_operation`,
/// which [`RepoStatus::read_at`] keeps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.RepoStatus")]
pub struct RepoStatus<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    at_operation: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_status: Option<RepositoryStatus<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_status: Option<WorkspaceStatus<'a>>,
}

impl<'a> From<&'a json::RepoStatus> for RepoStatus<'a> {
    fn from(status: &'a json::RepoStatus) -> Self {
        Self {
            at_operation: None,
            repository_status: status
                .repository_status
                .as_ref()
                .map(RepositoryStatus::from),
            workspace_status: status.workspace_status.as_ref().map(WorkspaceStatus::from),
        }
    }
}

impl<'a> RepoStatus<'a> {
    /// The view of a read at an operation the request named (`--at-op`,
    /// `--at`): [`From`]'s, with `at_operation`.
    #[must_use]
    pub fn read_at(status: &'a json::RepoStatus) -> Self {
        Self {
            at_operation: named(&status.at_operation),
            ..Self::from(status)
        }
    }
}

/// A repository's state. Always both counts; `trunk`, `trunk_bookmark` and
/// the conflicted and divergent change ids when set. Dropped:
/// `active_workspaces` (`reef ws list` has them, with counts), `heads`
/// (`reef log -r 'heads(mutable())'`), `last_operation` (`reef op log`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.RepositoryStatus")]
pub struct RepositoryStatus<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    trunk: Option<Change<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trunk_bookmark: Option<&'a str>,
    active_workspace_count: u32,
    head_count: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    conflicted_change_ids: &'a [String],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    divergent_change_ids: &'a [String],
}

impl<'a> From<&'a json::RepositoryStatus> for RepositoryStatus<'a> {
    fn from(status: &'a json::RepositoryStatus) -> Self {
        Self {
            trunk: status.trunk.as_ref().map(Change::summary),
            trunk_bookmark: status.trunk_bookmark.as_deref(),
            active_workspace_count: status.active_workspace_count,
            head_count: status.head_count,
            conflicted_change_ids: &status.conflicted_change_ids,
            divergent_change_ids: &status.divergent_change_ids,
        }
    }
}

/// A workspace's state. Always `changed_file_count`; the rest when set.
/// Dropped: `snapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.WorkspaceStatus")]
pub struct WorkspaceStatus<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<Workspace<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_copy: Option<Change<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parents: Vec<Change<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changed_files: Vec<FileChange<'a>>,
    changed_file_count: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    conflicted_paths: &'a [String],
    #[serde(skip_serializing_if = "is_zero")]
    conflicted_path_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    /// The open resolver assignments its session owns (R3.27).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conflict_assignments: Vec<AssignmentRef<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    conflict_assignment_count: u32,
}

/// A resolver assignment, as a status names it: its id, change and state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.ConflictAssignment")]
pub struct AssignmentRef<'a> {
    id: &'a str,
    change_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
}

impl<'a> From<&'a json::WorkspaceStatus> for WorkspaceStatus<'a> {
    fn from(status: &'a json::WorkspaceStatus) -> Self {
        Self {
            workspace: status.workspace.as_ref().map(Workspace::from),
            working_copy: status.working_copy.as_ref().map(Change::from),
            parents: status.parents.iter().map(Change::summary).collect(),
            changed_files: status.changed_files.iter().map(FileChange::from).collect(),
            changed_file_count: status.changed_file_count,
            conflicted_paths: &status.conflicted_paths,
            conflicted_path_count: status.conflicted_path_count,
            source: status.source.as_deref(),
            conflict_assignments: status
                .conflict_assignments
                .iter()
                .map(|row| AssignmentRef {
                    id: &row.id,
                    change_id: &row.change_id,
                    state: row.state.as_deref(),
                })
                .collect(),
            conflict_assignment_count: status.conflict_assignment_count,
        }
    }
}

/// What a publish did (#258). Always `publication.{git_remote, branch,
/// commit_id, update}`, `dry_run` when set; `notes` when any; `next` when
/// the host has a command. Dropped: the publication's other fields, the
/// operations, the change and the workspace; `-o json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Published")]
pub struct Published<'a> {
    publication: Publication<'a>,
    #[serde(skip_serializing_if = "<[json::MovedWorkspace]>::is_empty")]
    moved_workspaces: &'a [json::MovedWorkspace],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    notes: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<&'a str>,
}

/// [`Published`]'s publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Publication")]
pub struct Publication<'a> {
    git_remote: &'a str,
    branch: &'a str,
    commit_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    update: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    dry_run: bool,
}

impl<'a> From<&'a json::Published> for Published<'a> {
    fn from(published: &'a json::Published) -> Self {
        let publication = &published.publication;
        Self {
            publication: Publication {
                git_remote: &publication.git_remote,
                branch: &publication.branch,
                commit_id: &publication.commit_id,
                update: publication.update.as_deref(),
                dry_run: publication.dry_run,
            },
            moved_workspaces: &published.moved_workspaces,
            notes: &published.notes,
            next: published.next.as_deref(),
        }
    }
}

/// `reef rebase`'s brief view (#259): where the change is now, whether it
/// moved, its conflicts, and what next.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Rebased")]
#[expect(
    clippy::struct_field_names,
    reason = "the full type's key, which a brief view keeps (ADR 0045)"
)]
pub struct Rebased<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    change: Option<Change<'a>>,
    onto: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    up_to_date: bool,
    #[serde(skip_serializing_if = "is_false")]
    started_new_change: bool,
    rebased_count: u32,
    #[serde(skip_serializing_if = "is_zero")]
    conflict_count: u32,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    notes: &'a [String],
    #[serde(skip_serializing_if = "<[json::MovedWorkspace]>::is_empty")]
    moved_workspaces: &'a [json::MovedWorkspace],
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<&'a str>,
}

impl<'a> From<&'a json::Rebased> for Rebased<'a> {
    fn from(rebased: &'a json::Rebased) -> Self {
        Self {
            change: rebased.change.as_ref().map(Change::from),
            onto: &rebased.onto,
            up_to_date: rebased.up_to_date,
            started_new_change: rebased.started_new_change,
            rebased_count: rebased.rebased_count,
            conflict_count: rebased.conflict_count,
            notes: &rebased.notes,
            moved_workspaces: &rebased.moved_workspaces,
            next: rebased.next.as_deref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::json::{Lease, Signature};

    fn full_workspace(id: &str, repo: &str) -> json::Workspace {
        json::Workspace {
            id: id.into(),
            repo_id: repo.into(),
            owner: "bot-0".into(),
            purpose: "fix the parser".into(),
            change_id: "0123".into(),
            change_id_reverse_hex: "zyxw".into(),
            commit_id: "abcd".into(),
            backend: "apfs".into(),
            path: "/ws/1".into(),
            state: "active".into(),
            divergent: false,
            help_request_id: None,
            conflict_assignment_id: None,
            conflict_block_reason: None,
            attention: None,
            created_at: Some("2026-10-31T00:00:00.000Z".into()),
            last_snapshot_at: None,
            last_snapshot_op: Some("ff".repeat(64)),
            lease: Some(Lease {
                id: "00000000000000bb".into(),
                owner: "bot-0".into(),
                issued_at: None,
                expires_at: None,
                expires_at_ms: None,
                last_heartbeat_at: None,
                length_ms: 0,
                grace_ms: 0,
                state: "active".into(),
                end_reason: None,
                heartbeat_every_ms: None,
            }),
            watcher: "notify".into(),
            watch_state: Some("attaching".into()),
            local_snapshot_count: 2,
            stores: Vec::new(),
            changed_file_count: Some(3),
            remote_token_id: None,
            provenance: None,
            behind_trunk: None,
            disk: None,
            overlaps: Vec::new(),
            overlap_count: 0,
            base_move: None,
            workspaces_above: Vec::new(),
            workspaces_above_count: 0,
            workspaces_above_unread: false,
            missing_stores: Vec::new(),
            step: None,
            lifecycle: None,
            conflicted_path_count: 0,
            missing_dependency: None,
            undone_operation: None,
        }
    }

    fn overlapping(full: &json::Workspace) -> json::Workspace {
        json::Workspace {
            overlaps: vec![json::Overlap {
                change_id: "4567".into(),
                change_id_reverse_hex: "vuts".into(),
                commit_id: "ef01".into(),
                workspace_id: Some("00000000000000bb".into()),
                owner: "bot-1".into(),
                active: true,
                paths: vec!["src/lib.rs".into()],
                path_count: 1,
                written_at: Some("2026-11-18T00:00:00.000Z".into()),
            }],
            overlap_count: 1,
            ..full.clone()
        }
    }

    // #771: who is built on a change, with each one's owner and the count
    // past those listed; nothing when nobody is.
    #[test]
    fn a_workspace_names_who_is_built_on_it() {
        let alone = full_workspace("00000000000000aa", "r1");
        let view = serde_json::to_value(Workspace::from(&alone)).unwrap();
        assert_eq!(view.get("workspaces_above"), None, "{view}");
        assert_eq!(view.get("workspaces_above_count"), None, "{view}");

        let built_on = json::Workspace {
            workspaces_above: vec![json::WorkspaceAbove {
                id: "00000000000000bb".into(),
                owner: "bot-1".into(),
                commit_id: "ef01".into(),
            }],
            workspaces_above_count: 12,
            ..alone
        };
        let view = serde_json::to_value(Workspace::from(&built_on)).unwrap();
        assert_eq!(
            view["workspaces_above"],
            json!([{ "id": "00000000000000bb", "owner": "bot-1" }])
        );
        assert_eq!(view["workspaces_above_count"], 12);
    }

    fn signature() -> Signature {
        Signature {
            name: "A".into(),
            email: "a@example.com".into(),
            at: Some("2026-10-31T00:00:00.000Z".into()),
        }
    }

    fn full_change(description: &str) -> json::Change {
        json::Change {
            change_id: "0123".into(),
            change_id_reverse_hex: "zyxw".into(),
            commit_id: "abcd".into(),
            parent_commit_ids: vec!["ef01".into()],
            parent_change_ids: vec!["4567".into()],
            description: description.into(),
            description_cut: false,
            subject: json::subject(description).to_owned(),
            author: Some(signature()),
            committer: Some(signature()),
            tree_id: Some("9999".into()),
            empty: false,
            conflict: false,
            divergent: false,
            immutable: false,
            hidden: false,
            bookmarks: Vec::new(),
            tags: Vec::new(),
            workspace_ids: Vec::new(),
            jj_workspaces: vec!["reef-1".into()],
            lifecycle: None,
        }
    }

    fn file_change(
        path: &str,
        kind: &str,
        old: Option<&str>,
        new: Option<&str>,
    ) -> json::FileChange {
        json::FileChange {
            path: path.into(),
            kind: Some(kind.into()),
            old_path: None,
            old_type: old.map(Into::into),
            new_type: new.map(Into::into),
        }
    }

    fn file_diff(change: json::FileChange, all_set: bool) -> json::FileDiff {
        json::FileDiff {
            change,
            binary: all_set,
            conflict: all_set,
            lines_added: u32::from(all_set) * 4,
            lines_removed: u32::from(all_set) * 2,
            hunks: if all_set {
                vec![Hunk {
                    old_start: 1,
                    old_lines: 2,
                    new_start: 1,
                    new_lines: 4,
                    lines: "-a\n+b\n".into(),
                }]
            } else {
                Vec::new()
            },
            truncated: all_set,
            old_no_final_newline: all_set,
            new_no_final_newline: all_set,
            too_large: all_set,
            invalid_utf8: all_set,
            symbols: None,
        }
    }

    fn full_diff() -> json::Diff {
        let mut renamed = file_change("b.rs", "renamed", Some("file"), Some("file"));
        renamed.old_path = Some("a.rs".into());
        json::Diff {
            from_commit_ids: vec!["ef01".into()],
            to_commit_id: "abcd".into(),
            at_operation: "77".repeat(64),
            total_files: 5,
            files: vec![
                file_diff(
                    file_change("m.rs", "modified", Some("file"), Some("file")),
                    false,
                ),
                file_diff(
                    file_change("x.bin", "modified", Some("file"), Some("file")),
                    true,
                ),
                file_diff(renamed, false),
                file_diff(
                    file_change("link", "modified", Some("file"), Some("symlink")),
                    false,
                ),
                file_diff(file_change("new.rs", "added", None, Some("file")), true),
            ],
            symbol_summary: None,
            tests: None,
        }
    }

    fn full_status(workspace: bool) -> json::RepoStatus {
        json::RepoStatus {
            repository: None,
            at_operation: "77".repeat(64),
            repository_status: Some(json::RepositoryStatus {
                trunk: Some(json::Change {
                    immutable: true,
                    bookmarks: vec!["main".into()],
                    ..full_change("trunk")
                }),
                trunk_bookmark: Some("main".into()),
                active_workspaces: vec![full_workspace("00000000000000aa", "r1")],
                active_workspace_count: 1,
                heads: vec![full_change("a head")],
                head_count: 1,
                conflicted_change_ids: Vec::new(),
                divergent_change_ids: Vec::new(),
                last_operation: None,
            }),
            workspace_status: workspace.then(|| json::WorkspaceStatus {
                workspace: Some(json::Workspace {
                    changed_file_count: None,
                    ..full_workspace("00000000000000aa", "r1")
                }),
                working_copy: Some(full_change("")),
                parents: vec![full_change(
                    "the parent\n\nA body a squash merge makes long.\n",
                )],
                changed_files: vec![file_change("m.rs", "modified", Some("file"), Some("file"))],
                changed_file_count: 0,
                conflicted_paths: Vec::new(),
                conflicted_path_count: 0,
                source: Some("index".into()),
                walk_reason: None,
                snapshot: None,
                conflict_assignments: Vec::new(),
                conflict_assignment_count: 0,
            }),
        }
    }

    fn value<T: Serialize>(value: &T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    /// Every key path of `brief` is in `full`, with an equal value (rule 1).
    fn assert_subset(brief: &Value, full: &Value, at: &str) {
        match (brief, full) {
            (Value::Object(brief), Value::Object(full)) => {
                for (key, value) in brief {
                    let Some(full) = full.get(key) else {
                        panic!("{at}.{key} is not in the full document");
                    };
                    assert_subset(value, full, &format!("{at}.{key}"));
                }
            }
            (Value::Array(brief), Value::Array(full)) => {
                assert_eq!(brief.len(), full.len(), "{at}");
                for (index, (brief, full)) in brief.iter().zip(full).enumerate() {
                    assert_subset(brief, full, &format!("{at}[{index}]"));
                }
            }
            _ => assert_eq!(brief, full, "{at}"),
        }
    }

    /// Every key in `value`, at any depth.
    fn keys(value: &Value) -> BTreeSet<&str> {
        let mut found = BTreeSet::new();
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    found.insert(key.as_str());
                    found.extend(keys(value));
                }
            }
            Value::Array(values) => values.iter().for_each(|value| found.extend(keys(value))),
            _ => {}
        }
        found
    }

    #[test]
    fn brief_workspace_keeps_what_an_agent_acts_on() {
        let full = full_workspace("00000000000000aa", "r1");
        assert_eq!(
            serde_json::to_string(&Workspace::from(&full)).unwrap(),
            r#"{"id":"00000000000000aa","owner":"bot-0","changed_file_count":3}"#
        );
        let flagged = json::Workspace {
            state: "releasing".into(),
            divergent: true,
            attention: json::AttentionMark::of(reef_api::v1::Attention::Divergent.into()),
            ..full.clone()
        };
        let brief = value(&Workspace::from(&flagged));
        assert_eq!(brief["state"], "releasing");
        assert_eq!(brief["divergent"], true);
        assert_eq!(brief["attention"], "divergent");
        let none = json::Workspace {
            changed_file_count: Some(0),
            ..full.clone()
        };
        assert_eq!(value(&Workspace::from(&none))["changed_file_count"], 0);
        let uncounted = json::Workspace {
            changed_file_count: None,
            ..full
        };
        assert!(
            value(&Workspace::from(&uncounted))
                .get("changed_file_count")
                .is_none()
        );
    }

    #[test]
    fn brief_workspace_names_overlaps_only_when_there_are_some() {
        let full = full_workspace("00000000000000aa", "r1");
        // No overlap, no bytes (#263).
        assert!(
            !serde_json::to_string(&Workspace::from(&full))
                .unwrap()
                .contains("overlap")
        );
        assert_eq!(
            serde_json::to_string(&Workspace::from(&overlapping(&full))).unwrap(),
            r#"{"id":"00000000000000aa","owner":"bot-0","changed_file_count":3,"overlaps":[{"change_id_reverse_hex":"vuts","workspace_id":"00000000000000bb","owner":"bot-1","active":true,"paths":["src/lib.rs"],"path_count":1}],"overlap_count":1}"#
        );
    }

    #[test]
    fn brief_lists_name_the_repository_only_across_several() {
        let one = [
            full_workspace("00000000000000aa", "r1"),
            full_workspace("00000000000000bb", "r1"),
        ];
        for ws in workspaces(&one) {
            assert!(value(&ws).get("repo_id").is_none());
        }
        let two = [
            full_workspace("00000000000000aa", "r1"),
            full_workspace("00000000000000bb", "r2"),
        ];
        let listed: Vec<Value> = workspaces(&two).iter().map(value).collect();
        assert_eq!(listed[0]["repo_id"], "r1");
        assert_eq!(listed[1]["repo_id"], "r2");
        // A page names its repositories whatever it holds.
        for ws in workspaces_with_repo(&one) {
            assert_eq!(value(&ws)["repo_id"], "r1");
        }
    }

    #[test]
    fn brief_change_keeps_ids_description_and_set_flags() {
        let plain = full_change("fix the parser");
        assert_eq!(
            value(&Change::from(&plain)),
            json!({"change_id_reverse_hex": "zyxw", "description": "fix the parser"})
        );
        let undescribed = full_change("");
        assert_eq!(
            value(&Change::from(&undescribed)),
            json!({"change_id_reverse_hex": "zyxw"})
        );
        let trunk = json::Change {
            immutable: true,
            bookmarks: vec!["main".into()],
            ..plain.clone()
        };
        let brief = value(&Change::from(&trunk));
        assert_eq!(brief["immutable"], true);
        assert_eq!(brief["bookmarks"], json!(["main"]));
        assert!(brief.get("commit_id").is_none());
        let divergent = json::Change {
            divergent: true,
            ..plain
        };
        assert_eq!(value(&Change::from(&divergent))["commit_id"], "abcd");
    }

    // #431: a status over a pipe says when the daemon cut a description.
    #[test]
    fn brief_change_says_when_its_description_is_cut() {
        let whole = full_status(true);
        let brief = value(&WorkspaceStatus::from(
            whole.workspace_status.as_ref().unwrap(),
        ));
        assert!(
            brief["working_copy"].get("description_cut").is_none(),
            "{brief}"
        );

        let mut cut = full_status(true);
        let working_copy = cut
            .workspace_status
            .as_mut()
            .unwrap()
            .working_copy
            .as_mut()
            .unwrap();
        working_copy.description = "a".repeat(1 << 10);
        working_copy.description_cut = true;
        let brief = value(&WorkspaceStatus::from(
            cut.workspace_status.as_ref().unwrap(),
        ));
        assert_eq!(brief["working_copy"]["description_cut"], true);
    }

    #[test]
    fn brief_file_types_mean_file_when_missing() {
        let modified = file_change("m.rs", "modified", Some("file"), Some("file"));
        assert_eq!(
            value(&FileChange::from(&modified)),
            json!({"path": "m.rs", "kind": "modified"})
        );
        let link = file_change("l", "modified", Some("file"), Some("symlink"));
        assert_eq!(
            value(&FileChange::from(&link)),
            json!({"path": "l", "kind": "modified", "new_type": "symlink"})
        );
        let added = file_change("a.rs", "added", None, Some("file"));
        assert_eq!(
            value(&FileChange::from(&added)),
            json!({"path": "a.rs", "kind": "added"})
        );
        let deleted = file_change("d.rs", "deleted", Some("file"), None);
        assert_eq!(
            value(&FileChange::from(&deleted)),
            json!({"path": "d.rs", "kind": "deleted"})
        );
        let mut renamed = file_change("b.rs", "renamed", Some("file"), Some("file"));
        renamed.old_path = Some("a.rs".into());
        assert_eq!(value(&FileChange::from(&renamed))["old_path"], "a.rs");
    }

    /// `brief`, a file of a brief diff, with its zero values and types put
    /// back.
    fn expand_file(brief: &Value) -> Value {
        let mut file = brief.as_object().unwrap().clone();
        let kind = file["kind"].as_str().unwrap().to_owned();
        file.entry("old_path").or_insert(Value::Null);
        let side = |exists: bool| if exists { json!("file") } else { Value::Null };
        file.entry("old_type").or_insert(side(kind != "added"));
        file.entry("new_type").or_insert(side(kind != "deleted"));
        for key in [
            "binary",
            "conflict",
            "truncated",
            "old_no_final_newline",
            "new_no_final_newline",
            "too_large",
            "invalid_utf8",
        ] {
            file.entry(key).or_insert(json!(false));
        }
        for key in ["lines_added", "lines_removed"] {
            file.entry(key).or_insert(json!(0));
        }
        file.entry("hunks").or_insert(json!([]));
        Value::Object(file)
    }

    /// A brief diff's JSON with every zero value put back, which equals the
    /// full diff's without `at_operation`.
    fn expand_diff(brief: &Value) -> Value {
        let mut diff = brief.as_object().unwrap().clone();
        let files = diff["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(expand_file)
            .collect();
        diff.insert("files".into(), Value::Array(files));
        Value::Object(diff)
    }

    #[test]
    fn brief_diff_is_lossless() {
        let full = full_diff();
        let mut expected = value(&full);
        expected.as_object_mut().unwrap().remove("at_operation");
        assert_eq!(expand_diff(&value(&Diff::from(&full))), expected);
        let brief = value(&Diff::from(&full));
        assert_eq!(
            brief["files"][0],
            json!({"path": "m.rs", "kind": "modified"})
        );
    }

    #[test]
    fn brief_status_drops_the_repository_listing() {
        let full = full_status(true);
        let brief = value(&RepoStatus::from(&full));
        let keys = keys(&brief);
        for key in [
            "repository",
            "at_operation",
            "active_workspaces",
            "heads",
            "last_operation",
            "snapshot",
        ] {
            assert!(!keys.contains(key), "{key} in {brief}");
        }
        let repo = &brief["repository_status"];
        assert_eq!(repo["active_workspace_count"], 1);
        assert_eq!(repo["head_count"], 1);
        assert_eq!(repo["trunk_bookmark"], "main");
        // #262: trunk and the parents keep their subject, not a
        // description that a squash merge can make kilobytes long.
        assert_eq!(repo["trunk"]["subject"], "trunk");
        assert!(repo["trunk"].get("description").is_none(), "{brief}");
        let ws = &brief["workspace_status"];
        assert_eq!(ws["source"], "index");
        assert_eq!(ws["changed_file_count"], 0);
        assert_eq!(ws["parents"][0]["subject"], "the parent");
        assert!(ws["parents"][0].get("description").is_none(), "{brief}");
        assert_eq!(
            ws["workspace"],
            json!({"id": "00000000000000aa", "owner": "bot-0"})
        );
        let repository = full_status(false);
        assert!(
            value(&RepoStatus::from(&repository))
                .get("workspace_status")
                .is_none()
        );
    }

    #[test]
    fn brief_is_a_subset_of_full() {
        let workspace = full_workspace("00000000000000aa", "r1");
        let flagged = json::Workspace {
            state: "releasing".into(),
            divergent: true,
            attention: json::AttentionMark::of(reef_api::v1::Attention::Divergent.into()),
            ..workspace.clone()
        };
        let overlapped = overlapping(&workspace);
        for ws in [&workspace, &flagged, &overlapped] {
            assert_subset(&value(&Workspace::from(ws)), &value(ws), "workspace");
        }
        let two = [
            full_workspace("00000000000000aa", "r1"),
            full_workspace("00000000000000bb", "r2"),
        ];
        assert_subset(&value(&workspaces(&two)), &value(&two), "list");
        let divergent = json::Change {
            divergent: true,
            bookmarks: vec!["main".into()],
            ..full_change("x")
        };
        assert_subset(
            &value(&Change::from(&divergent)),
            &value(&divergent),
            "change",
        );
        let diff = full_diff();
        assert_subset(&value(&Diff::from(&diff)), &value(&diff), "diff");
        assert_subset(&value(&Diff::read_at(&diff)), &value(&diff), "diff");
        for status in [full_status(true), full_status(false)] {
            assert_subset(
                &value(&RepoStatus::from(&status)),
                &value(&status),
                "status",
            );
            assert_subset(
                &value(&RepoStatus::read_at(&status)),
                &value(&status),
                "status",
            );
        }
    }

    #[test]
    fn brief_status_read_at_keeps_the_operation() {
        for status in [full_status(true), full_status(false)] {
            let text = serde_json::to_string(&RepoStatus::read_at(&status)).unwrap();
            let id = "77".repeat(64);
            assert!(
                text.starts_with(&format!("{{\"at_operation\":\"{id}\",")),
                "{text}"
            );
            let mut brief = value(&RepoStatus::read_at(&status));
            brief.as_object_mut().unwrap().remove("at_operation");
            assert_eq!(brief, value(&RepoStatus::from(&status)));
        }
    }

    #[test]
    fn brief_diff_read_at_is_lossless() {
        let full = full_diff();
        assert_eq!(expand_diff(&value(&Diff::read_at(&full))), value(&full));
        let text = serde_json::to_string(&Diff::read_at(&full)).unwrap();
        assert!(
            text.starts_with(
                r#"{"from_commit_ids":["ef01"],"to_commit_id":"abcd","at_operation":"7777"#
            ),
            "{text}"
        );
    }

    #[test]
    fn brief_read_at_leaves_out_an_empty_operation() {
        let mut status = full_status(true);
        status.at_operation = String::new();
        assert_eq!(
            value(&RepoStatus::read_at(&status)),
            value(&RepoStatus::from(&status))
        );
        let mut diff = full_diff();
        diff.at_operation = String::new();
        assert_eq!(value(&Diff::read_at(&diff)), value(&Diff::from(&diff)));
    }
}

/// An evidence object (R3.01). Always `id`, `kind`, `result` and `key_id`;
/// `target` when set; `signature` only when it is not `valid`, so a row
/// changed behind the daemon still shows; `identity` when its key is
/// certified (R3.03, [`KeyIdentity`]), so an unbound key costs nothing.
/// Dropped: `tree_id`, the times, `duration_ms`, `added_by_agent`,
/// `remote_token_id`, `artifacts`, `change_ids`, `predicate_type`,
/// `current`, `statement`, `envelope`; `evidence show <id>` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Evidence")]
pub struct Evidence<'a> {
    id: &'a str,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,
    key_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<KeyIdentity<'a>>,
}

impl<'a> From<&'a json::Evidence> for Evidence<'a> {
    fn from(evidence: &'a json::Evidence) -> Self {
        Self {
            id: &evidence.id,
            kind: &evidence.kind,
            result: evidence.result.as_deref(),
            target: evidence.target.as_deref(),
            key_id: &evidence.key_id,
            signature: evidence.signature.as_deref().filter(|s| *s != "valid"),
            identity: evidence.identity.as_ref().and_then(KeyIdentity::of),
        }
    }
}

/// The identity of an evidence object's key (R3.03): `status` only when it
/// is not `bound` (`expired`, `revoked` or `invalid`), and `key`, the
/// session key's view, unless its certificate is invalid (nothing then
/// vouches for it). Left out for an unbound key. Dropped: `witnessed_at`;
/// `evidence show <id> -o json` has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.KeyIdentity")]
pub struct KeyIdentity<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<SessionKey<'a>>,
}

impl<'a> KeyIdentity<'a> {
    /// The view of `identity`; `None` for an unbound key.
    fn of(identity: &'a json::KeyIdentity) -> Option<Self> {
        let status = identity.status.as_deref();
        if identity.key.is_none() && status != Some("invalid") {
            return None;
        }
        Some(Self {
            status: status.filter(|status| *status != "bound"),
            key: identity
                .key
                .as_ref()
                .filter(|key| key.certificate_valid)
                .map(SessionKey::from),
        })
    }
}

/// An artifact's record (R3.02). Always `sha256`, `state` and `size`;
/// `collected_at` when collected, and `evidence_count`. Dropped: the other
/// times, `added_by_agent`, `remote_token_id`, `evidence_ids`;
/// `evidence artifact show -o json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Artifact")]
pub struct Artifact<'a> {
    sha256: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    collected_at: Option<&'a str>,
    evidence_count: u32,
}

impl<'a> From<&'a json::Artifact> for Artifact<'a> {
    fn from(artifact: &'a json::Artifact) -> Self {
        Self {
            sha256: &artifact.sha256,
            state: artifact.state.as_deref(),
            size: artifact.size,
            collected_at: artifact.collected_at.as_deref(),
            evidence_count: artifact.evidence_count,
        }
    }
}

/// An operator identity (R3.03). Always `name`, `kind` and
/// `live_session_keys`, even 0; `is_default` when it is the default, and
/// `revocation` when it is revoked. Dropped: `id`, `display_name`,
/// `email`, `created_at`, `remote_token_names`; `identity show <name> -o
/// json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Identity")]
pub struct Identity<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation: Option<&'a json::Revocation>,
    live_session_keys: u32,
}

impl<'a> From<&'a json::Identity> for Identity<'a> {
    fn from(identity: &'a json::Identity) -> Self {
        Self {
            name: &identity.name,
            kind: identity.kind.as_deref(),
            is_default: identity.is_default,
            revocation: identity.revocation.as_ref(),
            live_session_keys: identity.live_session_keys,
        }
    }
}

/// A session key (R3.03): the identity's name and kind, the actor, and
/// its validity: `not_after`, `revocation` when one applies, and
/// `certificate_valid` whatever its value, so an invalid certificate (whose
/// other fields are unset) shows. Dropped: `key_id`, `identity_id`,
/// `agent`, `session_id`, `presence`, `custody`, `issuer_kind`,
/// `authority_key_id`, `not_before`, `issued_at`, `remote_token_id`;
/// `identity session list -o json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.SessionKey")]
pub struct SessionKey<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    identity: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity_kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_after: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation: Option<&'a json::Revocation>,
    certificate_valid: bool,
}

impl<'a> From<&'a json::SessionKey> for SessionKey<'a> {
    fn from(key: &'a json::SessionKey) -> Self {
        Self {
            identity: &key.identity,
            identity_kind: key.identity_kind.as_deref(),
            actor: key.actor.as_deref(),
            not_after: key.not_after.as_deref(),
            revocation: key.revocation.as_ref(),
            certificate_valid: key.certificate_valid,
        }
    }
}

/// A provenance record (R3.04). Always `commit_id`, `change_id`, `kind`
/// and `recorded_at`; `context` when anything is declared; `signature`
/// only when it is not `valid`; `identity` as [`KeyIdentity`] (left out for
/// an unbound key). Dropped: `id`, `tree_id`, `workspace_id`, `session_id`,
/// `sequence`, `agent`, `key_id`, `statement`, `envelope`; `provenance show
/// -o json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.ProvenanceRecord")]
pub struct ProvenanceRecord<'a> {
    commit_id: &'a str,
    change_id: &'a str,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'a json::ProvenanceContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<KeyIdentity<'a>>,
}

impl<'a> From<&'a json::ProvenanceRecord> for ProvenanceRecord<'a> {
    fn from(record: &'a json::ProvenanceRecord) -> Self {
        let context = &record.context;
        let declared = context.model.is_some()
            || context.harness.is_some()
            || context.task.is_some()
            || context.instruction_sha256.is_some()
            || context.client_session.is_some();
        Self {
            commit_id: &record.commit_id,
            change_id: &record.change_id,
            kind: &record.kind,
            recorded_at: record.recorded_at.as_deref(),
            context: declared.then_some(context),
            signature: record.signature.as_deref().filter(|s| *s != "valid"),
            identity: record.identity.as_ref().and_then(KeyIdentity::of),
        }
    }
}

/// A job's spec in brief: the tree and the kinds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.JobSpec")]
pub struct JobSpec<'a> {
    tree_id: &'a str,
    kinds: &'a [String],
}

/// A job's executor in brief: its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.JobExecutor")]
pub struct JobExecutor<'a> {
    name: &'a str,
}

/// An executor job (R3.05). Always `id`, `state`, `spec` (`tree_id`,
/// `kinds`) and `evidence_count`; `outcome` and `end_reason` when set;
/// `executor` (`name`) once claimed. Dropped: everything else; `job show -o
/// json` has it, with the coverage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.Job")]
pub struct Job<'a> {
    id: &'a str,
    state: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_reason: Option<&'a str>,
    spec: JobSpec<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    executor: Option<JobExecutor<'a>>,
    evidence_count: u32,
}

impl<'a> From<&'a json::Job> for Job<'a> {
    fn from(job: &'a json::Job) -> Self {
        Self {
            id: &job.id,
            state: &job.state,
            outcome: job.outcome.as_deref(),
            end_reason: job.end_reason.as_deref(),
            spec: JobSpec {
                tree_id: &job.spec.tree_id,
                kinds: &job.spec.kinds,
            },
            executor: job.executor.as_ref().map(|executor| JobExecutor {
                name: &executor.name,
            }),
            evidence_count: job.evidence_count,
        }
    }
}

/// Where a repository's active workspaces are (R3.36). Always `workspaces`
/// and `workspace_count`; `landed` when trunk changed paths in the last
/// hour, `landed_commit_count` when it is not 0, `landed_cut` when the walk
/// hit its cap. Dropped: `repo_id`, `at_operation`, `trunk_commit_id`,
/// `path`, `landed_since`; `reef ws map -o json` has them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.WorkspaceMap")]
pub struct WorkspaceMap<'a> {
    workspaces: Vec<MappedWorkspace<'a>>,
    workspace_count: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    landed: &'a [json::MapArea],
    #[serde(skip_serializing_if = "is_zero")]
    landed_commit_count: u32,
    /// More than 200 trunk commits were written in the hour: `landed`
    /// covers the newest 200.
    #[serde(skip_serializing_if = "is_false")]
    landed_cut: bool,
}

impl<'a> From<&'a json::WorkspaceMap> for WorkspaceMap<'a> {
    fn from(map: &'a json::WorkspaceMap) -> Self {
        Self {
            workspaces: map.workspaces.iter().map(MappedWorkspace::from).collect(),
            workspace_count: map.workspace_count,
            landed: &map.landed,
            landed_commit_count: map.landed_commit_count,
            landed_cut: map.landed_cut,
        }
    }
}

/// One active workspace on the map (R3.36). Always `workspace_id`, `owner`,
/// `change_id_reverse_hex`, `areas` and `path_count`; `paths_cut` when set;
/// `overlaps` when there are any, `overlap_count` when it is not 0.
/// Dropped: `purpose`, `change_id`, `commit_id`, `written_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "brief.MappedWorkspace")]
pub struct MappedWorkspace<'a> {
    workspace_id: &'a str,
    owner: &'a str,
    change_id_reverse_hex: &'a str,
    areas: &'a [json::MapArea],
    path_count: u32,
    #[serde(skip_serializing_if = "is_false")]
    paths_cut: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<Overlap<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    overlap_count: u32,
}

impl<'a> From<&'a json::MappedWorkspace> for MappedWorkspace<'a> {
    fn from(mapped: &'a json::MappedWorkspace) -> Self {
        Self {
            workspace_id: &mapped.workspace_id,
            owner: &mapped.owner,
            change_id_reverse_hex: &mapped.change_id_reverse_hex,
            areas: &mapped.areas,
            path_count: mapped.path_count,
            paths_cut: mapped.paths_cut,
            overlaps: mapped.overlaps.iter().map(Overlap::from).collect(),
            overlap_count: mapped.overlap_count,
        }
    }
}
