//! [`Manager::rewrite`]: describe, abandon and undo (R2.03, ADR 0031), and
//! file edits (R2.04, ADR 0032), with the live workspaces they move held
//! still around the write.
//!
//! 0. Check what needs no repository: an edit's paths and shape, a
//!    description.
//! 1. Plan, on the repository thread: resolve and check the request, and
//!    list the jj workspaces whose working copy the write would move (for
//!    an edit that creates a change, those on its parent). An edit is
//!    applied as a dry run against the tree as it is now, so a request
//!    wrong against it records nothing, unless a workspace sits on the
//!    commit itself: its snapshot at step 3 may change that tree, and step
//!    4 decides. Nothing is written (a colocated repository's ref import
//!    aside).
//! 2. Lock: the repository's create lock shared (so GC and a forget wait,
//!    as for a move), then, for each active Reef workspace among them (and
//!    an undo's named workspace), automatic snapshots paused and its scan
//!    lock taken, in workspace id order, as GC does.
//! 3. Snapshot (abandon, undo and edit): each locked workspace, so no
//!    unsnapshotted edit is overwritten. A failure stops the write before
//!    anything is written. Describe changes no tree and takes none: its
//!    service has already synced a workspace whose `@` it names (#327).
//! 4. Write, on the repository thread: resolve and check again, then one
//!    operation with the request's [`OpMeta`]. An edit that wrote the named
//!    workspace's own change records its provenance before the operation is
//!    announced (#673).
//! 5. Follow: each locked workspace whose working-copy commit moved takes
//!    the new commit, descendants first: a row update when its row was on
//!    the moved commit and the tree is the same, else a snapshot, which
//!    finds the working copy stale and checks the new tree out, carrying
//!    any edits made since step 3 onto it in the same change (issue #80,
//!    ADR 0039). The snapshot reads from the operation log that the move
//!    was this write's (ADR 0084), as does the next snapshot of a
//!    workspace the write moved without locking it. Then the rows'
//!    divergent marks are reconciled with the new head.
//!
//! Without the locks, a describe committed between a snapshot's scan and
//! its commit would make the change divergent (ADR 0018).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use futures::FutureExt as _;
use reef_lib::error::ErrorChain;
use reef_lib::jj::files;
use reef_lib::jj::land::{LandPlan, LandedMember};
use reef_lib::jj::lifecycle::TransitionRecord;
use reef_lib::jj::log::{ChangeInfo, Describer};
use reef_lib::jj::rebase::{self, RebaseMode, RebasePlan, Rebased};
use reef_lib::jj::revert;
use reef_lib::jj::revset::{Destinations, RevisionError, RevsetScope};
use reef_lib::jj::rewrite::{self, RewriteError, WorkingCopy};
use reef_lib::jj::{CommitIdHex, OpKind, OpMeta, OperationIdHex, ReadonlyRepo, oplog, undo};
use reef_lib::telemetry::elapsed_ms;
use tracing::Instrument as _;

use super::create::{import_meta, refresh_for_resolve};
use super::last_snapshots::LastSnapshots;
use super::{Manager, ManagerError, MovedWorkspace, WorkspaceEntry, base_moves};
use crate::db::Db;
use crate::model::{Attention, RepoId, Timestamp, WorkspaceId, WorkspaceRecord, WorkspaceState};
use crate::remote::tokens::Use;
use crate::repo::{RepoHandle, RepoHead};
use crate::snapshot::{SnapshotKind, description};

/// What a write does.
#[derive(Clone, Debug)]
pub enum Write {
    /// Set a commit's description.
    Describe {
        /// The revision naming the commit.
        revision: String,
        /// The new description, as given; with `signoff` or `reset_author`,
        /// empty keeps the current one.
        description: String,
        /// The commit the caller expects the revision to name; empty for
        /// no check.
        expected: String,
        /// Add a `Signed-off-by:` trailer for this identity (#258).
        signoff: Option<reef_lib::jj::settings::Identity>,
        /// Set the author to the committer (#258).
        reset_author: bool,
    },
    /// Abandon a commit, or resolve its divergent change.
    Abandon {
        /// The revision naming the commit.
        revision: String,
        /// As for `Describe`.
        expected: String,
    },
    /// Revert one operation.
    Undo {
        /// A full operation id or a unique prefix.
        operation: String,
        /// The inverse of the transitions it recorded, recorded in the same
        /// operation: a supersede that moved its dependents (R3.11). Only
        /// the daemon's lifecycle undo sets them.
        transitions: Vec<TransitionRecord>,
        /// Who undid it and on whose authority, for `reef.undo` (R3.26).
        record: oplog::UndoAttr,
    },
    /// Land a queued change on its destination bookmark (R3.13): rebase
    /// it onto the bookmark's head when needed, give workspaces on it a new
    /// working-copy commit, and move the bookmark, with the landing's
    /// transitions.
    Land {
        /// What to land: changes in order onto the bookmark's head they
        /// were judged against, and a batch's trial commits to abandon
        /// (R3.14).
        plan: LandPlan,
        /// The landing id, for `reef.landing`, when one change lands.
        landing: Option<String>,
        /// The batch id, for `reef.batch` (R3.14).
        batch: Option<String>,
        /// The transitions; one with no commit names its change's landed
        /// commit.
        transitions: Vec<TransitionRecord>,
    },
    /// Rebase changes onto a destination, keeping their change ids (#259):
    /// the set `reef_lib::jj::rebase::plan` computes, with every workspace
    /// on it snapshotted first and following afterwards.
    Rebase {
        /// The revision naming the change.
        revision: String,
        /// The destination revision; empty for `trunk()`, or its remote
        /// bookmark when that is ahead.
        onto: String,
        /// Which commits move.
        mode: RebaseMode,
        /// As for `Describe`.
        expected: String,
        /// The remote whose bookmark may stand for a local `trunk()`
        /// behind it; `None` for `origin`.
        remote: Option<String>,
        /// Transitions to record in the same operation, which is then of
        /// kind `transition` and described by `description`: a supersede
        /// that moves its change's dependents onto the superseding change
        /// (R3.11, [`RebaseMode::Children`]).
        transitions: Vec<TransitionRecord>,
        /// The description with `transitions`.
        description: String,
    },
    /// Give each of `workspaces` whose working-copy commit has landed (is
    /// immutable) a new empty change on it, with `transitions` recorded in
    /// the same operation (issue #248). Takes no step-3 snapshot: it would
    /// be the amendment this prevents. A working copy's tree is unchanged,
    /// so its follow is a row update, and its next snapshot is fresh against
    /// the new commit, so edits made meanwhile go into the new change.
    StartOnLanded {
        /// jj workspace names.
        workspaces: Vec<String>,
        /// Transitions to record in the operation (an observed landing).
        transitions: Vec<TransitionRecord>,
        /// The operation's description.
        description: String,
    },
    /// Make one new change on a destination's head that reverses commits
    /// of its first-parent history (R3.47), with `transitions` (its
    /// proposal) recorded in the same operation. Checked again on the
    /// repository thread: the destination must still be at `expected`.
    /// Moves no workspace.
    Revert {
        /// The local bookmark.
        destination: String,
        /// Its head as the caller read it, a full commit id.
        expected: String,
        /// The commits, full hex, in request order.
        commits: Vec<String>,
        /// The new change's id, which `transitions` name.
        change_id: reef_lib::jj::ChangeIdHex,
        /// Its description.
        description: String,
        /// Transitions to record in the operation; one with no commit names
        /// the new one.
        transitions: Vec<TransitionRecord>,
    },
    /// Edit files without a workspace (R2.04).
    Edit {
        /// The commit to rewrite, or to build a new change on.
        target: EditTarget,
        /// As for `Describe`.
        expected: String,
        /// The edits, in order; shared, since a write is cloned into each
        /// step.
        edits: Arc<[files::Edit]>,
        /// The new description; `None` keeps the target's (empty for a new
        /// change).
        description: Option<String>,
        /// The workspace whose provenance the edit records, when it names an
        /// active workspace whose own token makes the request (R3.04); boxed
        /// to keep the enum small. The edit records only when it wrote that
        /// workspace's own change.
        provenance: Option<Box<WorkspaceRecord>>,
    },
}

/// What an edit writes to.
#[derive(Clone, Debug)]
pub enum EditTarget {
    /// Rewrite the commit this revision names, keeping its change id.
    Rewrite(String),
    /// Create a new change on the commit this revision names.
    NewOn(String),
}

impl EditTarget {
    fn revision(&self) -> &str {
        match self {
            EditTarget::Rewrite(revision) | EditTarget::NewOn(revision) => revision,
        }
    }
}

impl Write {
    fn kind(&self) -> OpKind {
        match self {
            Write::Describe { .. } => OpKind::Describe,
            Write::Abandon { .. } => OpKind::Abandon,
            Write::Undo { .. } => OpKind::Undo,
            Write::Edit { .. } => OpKind::Edit,
            Write::Land { .. } => OpKind::Land,
            Write::StartOnLanded { transitions, .. } if !transitions.is_empty() => {
                OpKind::Transition
            }
            Write::StartOnLanded { .. } => OpKind::MoveWorkspace,
            Write::Rebase { transitions, .. } if !transitions.is_empty() => OpKind::Transition,
            Write::Rebase { .. } => OpKind::Rebase,
            Write::Revert { .. } => OpKind::Revert,
        }
    }
}

/// A write and whom it is for.
#[derive(Clone, Debug)]
pub struct WriteRequest {
    /// The repository.
    pub repo: RepoId,
    /// The workspace the request names: `@`'s, the operation's
    /// `reef.workspace`, and for an undo the one checked out afterwards.
    pub workspace: Option<WorkspaceId>,
    /// The `reef-agent`; `None` for the workspace's owner (none without a
    /// workspace).
    pub agent: Option<String>,
    /// What to do.
    pub write: Write,
}

/// What [`Manager::rewrite`] did.
#[derive(Clone, Debug, Default)]
pub struct Rewritten {
    /// The operation it recorded; `None` when there was nothing to write.
    pub op_id: Option<String>,
    /// For an undo, the snapshot of the named workspace taken first, if
    /// it recorded an operation.
    pub snapshot_op_id: Option<String>,
    /// For a describe or an edit, the change afterwards (the current commit
    /// when nothing changed).
    pub change: Option<ChangeInfo>,
    /// For an abandon, the commit abandoned.
    pub abandoned: Option<CommitIdHex>,
    /// For an undo, the operation reverted, in full.
    pub undone: Option<OperationIdHex>,
    /// For an undo, the changes built on what it took back that it rebased
    /// (R3.26).
    pub dependents: Vec<undo::UndoneDependent>,
    /// For a land, each change as it landed, in order (R3.14).
    pub landed: Vec<LandedMember>,
    /// For a start on landed commits, each jj workspace given a new change
    /// and the landed commit it is on (issue #248).
    pub started: Vec<(String, CommitIdHex)>,
    /// For a rebase, what it planned and wrote (#259).
    pub rebase: Option<RebaseOutcome>,
    /// For a revert, the commit it made (R3.47).
    pub made: Option<CommitIdHex>,
    /// The workspaces it moved, other than the one it named: each is told,
    /// and its notice names this write (#424, ADR 0117 decision 2).
    pub moved: Vec<MovedWorkspace>,
}

/// What a rebase planned at step 4 and wrote (#259).
#[derive(Clone, Debug)]
pub struct RebaseOutcome {
    /// The plan written.
    pub plan: RebasePlan,
    /// What it wrote.
    pub rebased: Rebased,
    /// The working copies afterwards, by jj workspace name: commit.
    pub working_copies: Vec<(String, CommitIdHex)>,
}

/// What step 1 found.
struct Planned {
    /// jj workspaces the write would move, descendants first
    /// ([`rewrite::descendants_first`]), the undo's named one among them.
    workspaces: Vec<String>,
    /// For an undo, the operation in full.
    undone: Option<OperationIdHex>,
}

/// What step 4 wrote.
struct Written {
    op_id: Option<OperationIdHex>,
    change: Option<ChangeInfo>,
    abandoned: Option<CommitIdHex>,
    dependents: Vec<undo::UndoneDependent>,
    landed: Vec<LandedMember>,
    started: Vec<(String, CommitIdHex)>,
    rebase: Option<RebaseOutcome>,
    made: Option<CommitIdHex>,
    /// The change the write is about, for the notices of the workspaces it
    /// moves (#424): the written change, or an abandon's target, which has
    /// no change afterwards.
    below_change: Option<String>,
    /// Working copies before and after.
    before: Vec<WorkingCopy>,
    after: Vec<WorkingCopy>,
}

impl Manager {
    /// Runs a describe, abandon or undo; see the module docs. Runs as its
    /// own task, so a caller that stops waiting cannot cut it between the
    /// write and the follow-up. `slot` is a remote request's token slot,
    /// held until the task ends (#614); `None` for a local or background
    /// caller, and for one whose own task already holds the slot.
    #[tracing::instrument(skip_all, fields(repo = %request.repo, kind = request.write.kind().as_str()))]
    pub async fn rewrite(
        &self,
        request: WriteRequest,
        slot: Option<Use>,
    ) -> Result<Rewritten, ManagerError> {
        self.rewrite_spawned(request, None, slot).await
    }

    /// [`Manager::rewrite`] for a caller that already holds the
    /// repository's create lock shared (`held`, from
    /// `Manager::repo_lock`), which step 2 then does not take again:
    /// taking it twice would wait behind GC's queued writer forever. The
    /// landing service holds it from its evaluation to its record (R3.13),
    /// and keeps a clone of `held` until then. The caller runs in a task
    /// that already holds any remote request's token slot until the write
    /// ends (#614): the lifecycle's transition, undo and revert tasks do,
    /// and the landing worker is not a remote request.
    pub async fn rewrite_held(
        &self,
        request: WriteRequest,
        held: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Result<Rewritten, ManagerError> {
        self.rewrite_spawned(request, Some(held), None).await
    }

    async fn rewrite_spawned(
        &self,
        request: WriteRequest,
        held: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
        slot: Option<Use>,
    ) -> Result<Rewritten, ManagerError> {
        let manager = self
            .scheduler
            .manager()
            .ok_or(ManagerError::RepoNotOpen(request.repo))?;
        #[cfg(any(test, feature = "testing"))]
        let cancelled = tokio_util::sync::CancellationToken::new();
        #[cfg(any(test, feature = "testing"))]
        let _cancel_when_dropped = cancelled.clone().drop_guard();
        let task = async move {
            // A remote request's token slot stays held until the rewrite
            // ends, even if the client resets the request first (#614).
            let _slot = slot;
            #[cfg(any(test, feature = "testing"))]
            crate::testing::rewrite_step(&cancelled).await;
            manager.rewrite_detached(request, held).await
        };
        crate::old_ids::spawn(task.instrument(tracing::Span::current())).await?
    }

    #[expect(clippy::too_many_lines, reason = "the write's steps, in order")]
    async fn rewrite_detached(
        self: &Arc<Self>,
        request: WriteRequest,
        held: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
    ) -> Result<Rewritten, ManagerError> {
        let begun = std::time::Instant::now();
        let WriteRequest {
            repo,
            workspace,
            agent,
            write,
        } = request;
        // 0.
        check(&write)?;
        // An undo never takes a landing back (S-348): what landings
        // recorded, beside `trunk()`.
        let landings = if matches!(write, Write::Undo { .. }) {
            self.db().undo_landings(repo)?
        } else {
            undo::Landings::default()
        };
        let destinations = self.db().landing_destinations(repo)?;
        let named = workspace.map(|id| self.active_entry(id)).transpose()?;
        // The write's own operation falls back to the named workspace's
        // owner; each snapshot falls back to its own workspace's.
        let op_agent = agent
            .clone()
            .or_else(|| named.as_ref().map(|entry| entry.record().owner));
        // Who a moved workspace's notice names: the named workspace's owner,
        // else the operation's agent (#424).
        let by_owner = named
            .as_ref()
            .map(|entry| entry.record().owner)
            .or_else(|| op_agent.as_deref().map(owner_of_marked))
            .unwrap_or_default();
        let handle = self.handle(repo)?;

        // 1.
        let planned = {
            let (write, op_agent) = (write.clone(), op_agent.clone());
            let (landings, destinations) = (landings.clone(), destinations.clone());
            handle
                .call_async(move |head| {
                    async move {
                        plan(
                            head,
                            &write,
                            (workspace, op_agent.as_deref()),
                            &landings,
                            &destinations,
                        )
                        .await
                    }
                    .boxed_local()
                })
                .await??
        };

        // 2.
        let _shared = match held {
            Some(held) => held,
            None => Arc::new(self.repo_lock(repo).read_owned().await),
        };
        // Locked in id order, as GC does; snapshotted in the plan's order.
        let order: Vec<WorkspaceId> = planned
            .workspaces
            .iter()
            .filter_map(|name| name.strip_prefix("reef-")?.parse().ok())
            .collect();
        let entries: Vec<Arc<WorkspaceEntry>> = (order.iter().copied().collect::<BTreeSet<_>>())
            .iter()
            .filter_map(|id| self.entry(*id))
            .filter(|entry| entry.record().repo_id == repo)
            .collect();
        let _paused: Vec<_> = entries
            .iter()
            .map(|entry| self.scheduler.pause(entry.paths.id))
            .collect();
        let mut scans = Vec::with_capacity(entries.len());
        for entry in &entries {
            scans.push(entry.scan_lock.lock().await);
        }
        let locked: Vec<&Arc<WorkspaceEntry>> = entries
            .iter()
            .filter(|entry| entry.record().state == WorkspaceState::Active)
            .collect();
        if let Some(id) = workspace
            && !locked.iter().any(|entry| entry.paths.id == id)
            && matches!(write, Write::Undo { .. })
        {
            // Released while this waited for its lock.
            return Err(self
                .active_entry(id)
                .err()
                .unwrap_or(ManagerError::NotLoaded(id)));
        }

        // 3.
        let snapshotted = if matches!(write, Write::Describe { .. } | Write::StartOnLanded { .. }) {
            Snapshotted::default()
        } else {
            self.snapshot_moved(&order, &locked, workspace, agent.as_ref())
                .await?
        };

        // 4.
        self.scheduler.write_hold_point().await;
        let target = Target {
            workspace,
            agent: op_agent,
            rewritten: snapshotted.rewritten,
            undone: planned.undone.clone(),
            records: (Arc::clone(&self.db), repo),
            manager: Arc::clone(self),
        };
        let written = write_on(&handle, write.clone(), target).await?;

        // 5.
        self.scheduler.follow_hold_point().await;
        let (moved, moved_workspaces) = self
            .follow(
                &order,
                &locked,
                &written,
                agent.as_deref(),
                Notice {
                    repo,
                    named: workspace,
                    by_owner: &by_owner,
                    kind: write.kind(),
                },
            )
            .await;
        self.reconcile_divergence(repo, &handle, &moved).await;
        drop(scans);

        let op_id = written.op_id.as_ref().map(ToString::to_string);
        tracing::info!(
            op_id = op_id.as_deref().unwrap_or(""),
            workspaces_count = locked.len(),
            elapsed_ms = elapsed_ms(begun),
            "{} written",
            write.kind().as_str()
        );
        Ok(Rewritten {
            op_id,
            snapshot_op_id: snapshotted.named_op,
            change: written.change,
            abandoned: written.abandoned,
            undone: planned.undone,
            dependents: written.dependents,
            landed: written.landed,
            started: written.started,
            rebase: written.rebase,
            made: written.made,
            moved: moved_workspaces,
        })
    }

    /// Step 3: snapshots each locked workspace, one at a time, in `order`
    /// (descendants first): concurrent snapshots, or an ancestor's first,
    /// rebase a workspace's commit under its scan. `agent` is the request's
    /// own, so each snapshot otherwise records its workspace's owner. A
    /// failure stops the write.
    async fn snapshot_moved(
        &self,
        order: &[WorkspaceId],
        locked: &[&Arc<WorkspaceEntry>],
        named: Option<WorkspaceId>,
        agent: Option<&String>,
    ) -> Result<Snapshotted, ManagerError> {
        let kind = SnapshotKind::Explicit;
        let mut snapshotted = Snapshotted::default();
        for id in order {
            let Some(entry) = locked.iter().find(|entry| entry.paths.id == *id) else {
                continue;
            };
            let before = entry.record().commit_id.parse::<CommitIdHex>().ok();
            let outcome = self
                .snapshot_locked(entry, kind, description(kind, *id, None), agent.cloned())
                .await
                .map_err(|error| ManagerError::RewriteSnapshot {
                    id: *id,
                    source: Box::new(error),
                })?;
            if !outcome.changed {
                continue;
            }
            if let Some(before) = before {
                snapshotted
                    .rewritten
                    .insert(before, outcome.commit_id.clone());
            }
            if Some(*id) == named {
                snapshotted.named_op = Some(outcome.op_id.to_string());
            }
        }
        Ok(snapshotted)
    }

    /// Step 5's follows: each locked workspace whose working-copy commit
    /// moved takes the new one, in `order` (descendants first, as step 3).
    /// Failures are logged; the workspace adopts, or carries, at its next
    /// snapshot. A commit made since step 4 may have moved a workspace
    /// again: it queued the workspace's follow, which runs once this write
    /// lets go of it. A
    /// Reef workspace the write moved without locking it (created or moved
    /// meanwhile) is logged; it follows, or carries, at its next snapshot.
    ///
    /// Each workspace the write moved, locked or not, other than the one it
    /// named and any on the change it wrote, gets the notice that this write
    /// moved its base (#424, ADR 0117 decisions 2 to 5); an undo and a
    /// landing record none. Returns the locked workspaces that moved, and
    /// the ones the answer names.
    async fn follow(
        &self,
        order: &[WorkspaceId],
        locked: &[&Arc<WorkspaceEntry>],
        written: &Written,
        agent: Option<&str>,
        notice: Notice<'_>,
    ) -> (BTreeSet<WorkspaceId>, Vec<MovedWorkspace>) {
        let copies = moved_copies(&written.before, &written.after);
        let moved: HashMap<&str, (&WorkingCopy, &WorkingCopy)> = copies
            .iter()
            .map(|(before, after)| (after.workspace.as_str(), (*before, *after)))
            .collect();
        let locked_names: BTreeSet<String> = locked
            .iter()
            .map(|entry| entry.paths.id.jj_workspace_name())
            .collect();
        for name in moved.keys() {
            if name.starts_with("reef-") && !locked_names.contains(*name) {
                tracing::info!(
                    workspace_id = name.trim_start_matches("reef-"),
                    "the write moved a working copy it did not lock; it follows, or carries, at its next snapshot"
                );
            }
        }
        let mut followed_ids = BTreeSet::new();
        for id in order {
            let Some(entry) = locked.iter().find(|entry| entry.paths.id == *id) else {
                continue;
            };
            let id = *id;
            let name = id.jj_workspace_name();
            let Some((before, after)) = moved.get(name.as_str()) else {
                continue;
            };
            followed_ids.insert(id);
            // The files are the row's commit's: only a row on the commit the
            // write moved, which kept its tree, needs no check-out.
            let current = entry.record().commit_id == before.commit_id.as_str();
            let followed = if current && before.tree == after.tree {
                self.follow_view(entry, &after.commit_id, &after.change_id)
            } else {
                let kind = SnapshotKind::Explicit;
                self.snapshot_locked(
                    entry,
                    kind,
                    description(kind, id, None),
                    agent.map(str::to_owned),
                )
                .await
                .map(|_| ())
            };
            if let Err(error) = followed {
                tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot take the rewritten commit now; the workspace adopts it at its next snapshot");
            }
        }
        // After the follows: a snapshot that carried a moved workspace's
        // edits rewrote its commit again, and the answer names where it is.
        let moved_workspaces = self.notice(&copies, written, &notice);
        (followed_ids, moved_workspaces)
    }

    /// Records the notice of each workspace the write moved, and returns the
    /// ones it names in its answer (#424): every moved Reef workspace other
    /// than the named one and any on the change the write is about. A
    /// named workspace the write moved is cleared instead, as is one whose
    /// change an abandon abandoned: the write decided its base, or ended
    /// it. An undo and a landing record nothing.
    fn notice(
        &self,
        copies: &[(&WorkingCopy, &WorkingCopy)],
        written: &Written,
        notice: &Notice<'_>,
    ) -> Vec<MovedWorkspace> {
        let Notice {
            repo,
            named,
            by_owner,
            kind,
        } = *notice;
        if !matches!(
            kind,
            OpKind::Describe | OpKind::Abandon | OpKind::Rebase | OpKind::Edit | OpKind::Transition
        ) {
            return Vec::new();
        }
        let (Some(operation), Some(below)) =
            (written.op_id.as_ref(), written.below_change.as_deref())
        else {
            return Vec::new();
        };
        let mut moved = Vec::new();
        for (before, after) in copies {
            let Some(text) = after.workspace.strip_prefix("reef-") else {
                continue;
            };
            let Ok(id) = text.parse::<WorkspaceId>() else {
                continue;
            };
            let owner = self
                .entry(id)
                .map(|entry| entry.record().owner)
                .or_else(|| self.db.workspace(id).ok().map(|record| record.owner))
                .unwrap_or_default();
            let own_change = after.change_id.as_str() == below;
            if Some(id) == named || (kind == OpKind::Abandon && own_change) {
                // Its own decision about its base, or its change abandoned.
                base_moves::clear(&self.db, id);
                continue;
            }
            if own_change {
                // The same change (ADR 0018): not a base move.
                continue;
            }
            let to = self
                .entry(id)
                .map(|entry| entry.record().commit_id)
                .filter(|commit| commit != before.commit_id.as_str())
                .unwrap_or_else(|| after.commit_id.to_string());
            base_moves::record(
                &self.db,
                &base_moves::BaseMove {
                    repo,
                    workspace: id,
                    by_workspace: named,
                    by_owner,
                    kind: kind_of(kind),
                    operation_id: operation.as_str(),
                    below_change: below,
                    from_commit: before.commit_id.as_str(),
                    to_commit: &to,
                },
            );
            moved.push(MovedWorkspace {
                id,
                owner,
                from_commit_id: before.commit_id.to_string(),
                to_commit_id: to,
            });
        }
        moved
    }

    /// Step 5's marks, read from the head after the follows (whose
    /// snapshots may have diverged): a workspace the write `moved` is
    /// marked divergent exactly when its change now is; any other active
    /// workspace of `repo` marked divergent whose change no longer is has
    /// the mark cleared. Failures are logged.
    async fn reconcile_divergence(
        &self,
        repo: RepoId,
        handle: &RepoHandle,
        moved: &BTreeSet<WorkspaceId>,
    ) {
        let copies = handle
            .call_async(|head| {
                async move {
                    let repo = head.refresh().await?;
                    Ok::<_, ManagerError>(rewrite::working_copies(&repo).await?)
                }
                .boxed_local()
            })
            .await;
        let copies = match copies {
            Ok(Ok(copies)) => copies,
            Ok(Err(error)) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot read the working copies to update divergent marks");
                return;
            }
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot read the working copies to update divergent marks");
                return;
            }
        };
        let divergent: HashMap<&str, bool> = copies
            .iter()
            .map(|copy| (copy.workspace.as_str(), copy.divergent))
            .collect();
        let entries: Vec<Arc<WorkspaceEntry>> = self
            .read_entries()
            .values()
            .filter(|entry| entry.record().repo_id == repo)
            .cloned()
            .collect();
        for entry in entries {
            let record = entry.record();
            if record.state != WorkspaceState::Active {
                continue;
            }
            let Some(&now) = divergent.get(record.id.jj_workspace_name().as_str()) else {
                continue;
            };
            let was_moved = moved.contains(&record.id);
            let attention = match (now, record.attention) {
                (true, None) if was_moved => Some(Attention::Divergent),
                (false, Some(Attention::Divergent)) => None,
                (_, attention) => attention,
            };
            let mark = if was_moved {
                now
            } else {
                record.divergent && now
            };
            if mark == record.divergent && attention == record.attention {
                continue;
            }
            match self
                .db
                .set_workspace_attention(record.id, attention, Some(mark))
            {
                Ok(()) => entry.update_record(|record| {
                    record.divergent = mark;
                    record.attention = attention;
                }),
                Err(error) => {
                    tracing::warn!(workspace_id = %record.id, error = %ErrorChain(&error), "cannot update the workspace's divergent mark");
                }
            }
        }
    }
}

/// Step 4, on the repository thread.
async fn write_on(
    handle: &RepoHandle,
    write: Write,
    target: Target,
) -> Result<Written, ManagerError> {
    handle
        .call_async(move |head| async move { commit(head, &write, target).await }.boxed_local())
        .await?
}

/// What step 3's snapshots did.
#[derive(Default)]
struct Snapshotted {
    /// The named workspace's snapshot operation, if it recorded one.
    named_op: Option<String>,
    /// Each working-copy commit a snapshot rewrote, to its new commit.
    rewritten: HashMap<CommitIdHex, CommitIdHex>,
}

/// What step 4 writes for.
struct Target {
    workspace: Option<WorkspaceId>,
    /// The write's agent: the request's, else the named workspace's owner.
    agent: Option<String>,
    /// Step 3's rewrites: a revision naming a commit step 3 rewrote follows
    /// it.
    rewritten: HashMap<CommitIdHex, CommitIdHex>,
    /// For an undo, the operation in full, as step 1 resolved it.
    undone: Option<OperationIdHex>,
    /// Where step 4 reads what landings recorded: an undo's landings,
    /// whose history it never moves (S-348), and the destinations, whose
    /// history no write rewrites (#479). Read again on the repository
    /// thread, where a land operation is written after its landing's row,
    /// so a landing step 1 did not see is seen.
    records: (Arc<Db>, RepoId),
    /// Where step 4 reads the workspaces' last snapshots.
    manager: Arc<Manager>,
}

/// Step 0: what a write can be refused for before it reads anything.
fn check(write: &Write) -> Result<(), ManagerError> {
    match write {
        Write::Describe { description, .. } | Write::Revert { description, .. } => {
            rewrite::normalize_description(description)?;
        }
        Write::Edit {
            edits, description, ..
        } => {
            if let Some(description) = description {
                rewrite::normalize_description(description)?;
            }
            files::check_edits(edits)?;
        }
        Write::Abandon { .. }
        | Write::Undo { .. }
        | Write::Land { .. }
        | Write::StartOnLanded { .. }
        | Write::Rebase { .. } => {}
    }
    Ok(())
}

/// What a write tells the workspaces it moves (#424, ADR 0117 decision 2).
struct Notice<'a> {
    /// The repository.
    repo: RepoId,
    /// The workspace the write named, whose own decision about its base the
    /// write is: it is not told.
    named: Option<WorkspaceId>,
    /// Who the notice names: the named workspace's owner, else the
    /// operation's agent.
    by_owner: &'a str,
    /// What the write is, not the operation kind a supersede has.
    kind: OpKind,
}

/// A write's kind as a notice records it.
/// Who to name when a write moved a workspace and named no workspace of its
/// own: the agent, else the remote token's name, else a person on the web.
/// The operation's agent carries the listener's marks; none reaches a notice.
fn owner_of_marked(marked: &str) -> String {
    let oplog::Marked { agent, remote, web } = oplog::unmark(marked);
    if let Some(agent) = agent {
        return agent.to_owned();
    }
    if let Some(remote) = remote {
        return remote.name;
    }
    if web.is_some() {
        return "a person on the web".to_owned();
    }
    String::new()
}

fn kind_of(kind: OpKind) -> reef_api::v1::OperationKind {
    match kind {
        OpKind::Describe => reef_api::v1::OperationKind::Describe,
        OpKind::Abandon => reef_api::v1::OperationKind::Abandon,
        OpKind::Rebase => reef_api::v1::OperationKind::Rebase,
        OpKind::Edit => reef_api::v1::OperationKind::Edit,
        OpKind::Transition => reef_api::v1::OperationKind::Transition,
        OpKind::Snapshot
        | OpKind::CreateWorkspace
        | OpKind::ReleaseWorkspace
        | OpKind::MoveWorkspace
        | OpKind::Undo
        | OpKind::ImportRefs
        | OpKind::Land
        | OpKind::Batch
        | OpKind::Comment
        | OpKind::ConflictAssignment
        | OpKind::Publish
        | OpKind::Fetch
        | OpKind::Revert
        | OpKind::External
        | OpKind::Other => reef_api::v1::OperationKind::Unspecified,
    }
}

/// `(before, after)` of every working copy whose commit changed.
fn moved_copies<'a>(
    before: &'a [WorkingCopy],
    after: &'a [WorkingCopy],
) -> Vec<(&'a WorkingCopy, &'a WorkingCopy)> {
    after
        .iter()
        .filter_map(|now| {
            let was = before.iter().find(|was| was.workspace == now.workspace)?;
            (was.commit_id != now.commit_id).then_some((was, now))
        })
        .collect()
}

fn scope<'a>(head: &'a RepoHead, workspace: Option<&'a str>) -> RevsetScope<'a> {
    RevsetScope {
        workspace,
        user_email: head.settings.user_email(),
        root: &head.root,
    }
}

/// Step 1, on the repository thread. The request is checked before a
/// colocated repository's ref import writes anything.
#[expect(clippy::too_many_lines, reason = "one arm per write")]
async fn plan(
    head: &mut RepoHead,
    write: &Write,
    (workspace, agent): (Option<WorkspaceId>, Option<&str>),
    landings: &undo::Landings,
    destinations: &Destinations,
) -> Result<Planned, ManagerError> {
    let jj_name = workspace.map(|id| id.jj_workspace_name());
    let jj_name = jj_name.as_deref();
    match write {
        Write::Describe {
            revision, expected, ..
        }
        | Write::Abandon { revision, expected } => {
            if revision.trim().is_empty() {
                return Err(RevisionError::Required.into());
            }
            let expected = rewrite::parse_expected(&head.repo.readonly(), expected)?;
            refresh_for_resolve(head, &import_meta(workspace, agent)).await?;
            let repo = head.repo.readonly();
            let target = rewrite::writable(
                &repo,
                revision,
                expected.as_ref(),
                &scope(head, jj_name),
                destinations,
            )
            .await?;
            Ok(Planned {
                workspaces: rewrite::descendants_first(&repo, &target.workspaces).await?,
                undone: None,
            })
        }
        Write::Land { plan, .. } => {
            refresh_for_resolve(head, &import_meta(workspace, agent)).await?;
            let repo = head.repo.readonly();
            let mut workspaces = Vec::new();
            for member in &plan.members {
                let found = rewrite::writable(
                    &repo,
                    member.target.commit.as_str(),
                    None,
                    &scope(head, jj_name),
                    destinations,
                )
                .await?;
                for name in found.workspaces {
                    if !workspaces.contains(&name) {
                        workspaces.push(name);
                    }
                }
            }
            Ok(Planned {
                workspaces: rewrite::descendants_first(&repo, &workspaces).await?,
                undone: None,
            })
        }
        Write::StartOnLanded { workspaces, .. } => {
            let repo = head.refresh().await?;
            Ok(Planned {
                workspaces: rewrite::descendants_first(&repo, workspaces).await?,
                undone: None,
            })
        }
        Write::Rebase { .. } => plan_rebase(head, write, workspace, agent, destinations).await,
        Write::Revert { .. } => {
            refresh_for_resolve(head, &import_meta(workspace, agent)).await?;
            Ok(Planned {
                workspaces: Vec::new(),
                undone: None,
            })
        }
        Write::Undo {
            operation,
            transitions,
            ..
        } => {
            let repo = head.refresh().await?;
            let op = oplog::resolve_operation(&repo, operation).await?;
            let op_id = oplog::entry(&op).id;
            let mut workspaces =
                undo::plan_revert(&repo, &op_id, !transitions.is_empty(), landings)
                    .await?
                    .workspaces;
            if let Some(name) = jj_name
                && !workspaces.iter().any(|known| known == name)
            {
                workspaces.push(name.to_owned());
            }
            Ok(Planned {
                workspaces: rewrite::descendants_first(&repo, &workspaces).await?,
                undone: Some(op_id),
            })
        }
        Write::Edit {
            target,
            expected,
            edits,
            ..
        } => {
            if target.revision().trim().is_empty() {
                return Err(RevisionError::Required.into());
            }
            let expected = rewrite::parse_expected(&head.repo.readonly(), expected)?;
            refresh_for_resolve(head, &import_meta(workspace, agent)).await?;
            let repo = head.repo.readonly();
            let scope = scope(head, jj_name);
            let found = match target {
                EditTarget::Rewrite(revision) => {
                    rewrite::writable(&repo, revision, expected.as_ref(), &scope, destinations)
                        .await?
                }
                EditTarget::NewOn(revision) => {
                    rewrite::buildable(&repo, revision, expected.as_ref(), &scope).await?
                }
            };
            if let Err(error) = files::dry_run(&repo, &found.commit_id, edits).await {
                // A Reef workspace on the commit itself is snapshotted at
                // step 3, which can change the tree the edits apply to: an
                // edit of `@` sees the files on disk, as a read of `@`
                // does. Step 4 decides then. Otherwise the refusal stands
                // before anything is recorded.
                let on_commit = rewrite::workspaces_at(&repo, &found.commit_id);
                let snapshotted = on_commit.iter().any(|name| name.starts_with("reef-"));
                if !snapshotted || !matches!(error, files::EditError::Edit { .. }) {
                    return Err(error.into());
                }
            }
            Ok(Planned {
                workspaces: rewrite::descendants_first(&repo, &found.workspaces).await?,
                undone: None,
            })
        }
    }
}

/// A rebase request over a write's fields.
fn rebase_request<'a>(
    revision: &'a str,
    onto: &'a str,
    mode: RebaseMode,
    expected: Option<&'a CommitIdHex>,
    remote: Option<&'a str>,
) -> rebase::RebaseRequest<'a> {
    rebase::RebaseRequest {
        revision,
        onto: (!onto.trim().is_empty()).then_some(onto),
        mode,
        expected,
        remote,
    }
}

/// Step 1 for a rebase: the plan's workspaces (those on the moved commits,
/// or the named one for a start on the destination).
async fn plan_rebase(
    head: &mut RepoHead,
    write: &Write,
    workspace: Option<WorkspaceId>,
    agent: Option<&str>,
    destinations: &Destinations,
) -> Result<Planned, ManagerError> {
    let Write::Rebase {
        revision,
        onto,
        mode,
        expected,
        remote,
        ..
    } = write
    else {
        return Ok(Planned {
            workspaces: Vec::new(),
            undone: None,
        });
    };
    if revision.trim().is_empty() {
        return Err(RevisionError::Required.into());
    }
    let expected = rewrite::parse_expected(&head.repo.readonly(), expected)?;
    refresh_for_resolve(head, &import_meta(workspace, agent)).await?;
    let repo = head.repo.readonly();
    let jj_name = workspace.map(|id| id.jj_workspace_name());
    let request = rebase_request(revision, onto, *mode, expected.as_ref(), remote.as_deref());
    let planned = rebase::plan(
        &repo,
        &request,
        &scope(head, jj_name.as_deref()),
        destinations,
    )
    .await?;
    let workspaces = match planned.action {
        rebase::Action::Move { workspaces, .. } => workspaces,
        rebase::Action::StartOn { workspace } => vec![workspace],
        rebase::Action::UpToDate => Vec::new(),
    };
    Ok(Planned {
        workspaces: rewrite::descendants_first(&repo, &workspaces).await?,
        undone: None,
    })
}

/// How a revision is checked at step 4.
#[derive(Clone, Copy)]
enum Check {
    /// A commit to rewrite: [`rewrite::writable`].
    Writable,
    /// A new change's parent: [`rewrite::buildable`].
    Buildable,
}

/// Resolves a write's revision again at step 4. A commit step 3's snapshot
/// rewrote (the caller named a working-copy commit by id and its workspace
/// had edits) is followed to its new commit; with an expected id, that is a
/// mismatch naming the new commit. A commit that a workspace was moved to
/// since its last snapshot, by a move that snapshot will not follow, is
/// refused ([`LastSnapshots::refuse_moved`]).
async fn resolve_target(
    head: &RepoHead,
    (repo, last): (&ReadonlyRepo, &LastSnapshots),
    (revision, check): (&str, Check),
    expected: &str,
    target: &Target,
    destinations: &Destinations,
) -> Result<rewrite::Writable, ManagerError> {
    let jj_name = target.workspace.map(|id| id.jj_workspace_name());
    let scope = scope(head, jj_name.as_deref());
    let expected = rewrite::parse_expected(repo, expected)?;
    let resolve = async |revision: &str, expected: Option<&CommitIdHex>| {
        let found = match check {
            Check::Writable => {
                rewrite::writable(repo, revision, expected, &scope, destinations).await
            }
            Check::Buildable => rewrite::buildable(repo, revision, expected, &scope).await,
        }?;
        last.refuse_moved(repo, &found.commit_id).await?;
        Ok(found)
    };
    let found = resolve(revision, expected.as_ref()).await;
    let Err(RewriteError::Hidden(old)) = &found else {
        return Ok(found?);
    };
    let Some(new) = target.rewritten.get(old) else {
        return Ok(found?);
    };
    if let Some(expected) = expected {
        return Err(RewriteError::Mismatch {
            expected,
            actual: new.clone(),
        }
        .into());
    }
    Ok(resolve(new.as_str(), None).await?)
}

/// Step 4 for an edit: resolve the target again, then rewrite it or build
/// a new change on it. Returns the operation (none when nothing changed)
/// and the commit the change is at afterwards.
async fn commit_edit(
    head: &mut RepoHead,
    repos: (&ReadonlyRepo, &LastSnapshots),
    edit_target: &EditTarget,
    expected: &str,
    (edits, description): (&[files::Edit], Option<&str>),
    (target, meta): (&Target, &mut OpMeta),
    destinations: &Destinations,
) -> Result<(Option<OperationIdHex>, CommitIdHex), ManagerError> {
    let check = match edit_target {
        EditTarget::Rewrite(_) => Check::Writable,
        EditTarget::NewOn(_) => Check::Buildable,
    };
    let found = resolve_target(
        head,
        repos,
        (edit_target.revision(), check),
        expected,
        target,
        destinations,
    )
    .await?;
    let edited = match edit_target {
        EditTarget::Rewrite(_) => {
            meta.description = format!("{}{}", oplog::EDIT_PREFIX, found.commit_id);
            head.repo
                .edit_commit(&found.commit_id, edits, description, meta)
                .await?
        }
        EditTarget::NewOn(_) => {
            meta.description = format!("{}{}", oplog::NEW_CHANGE_PREFIX, found.commit_id);
            Some(
                head.repo
                    .new_change_on(&found.commit_id, edits, description, meta)
                    .await?,
            )
        }
    };
    Ok(match edited {
        Some(edited) => (Some(edited.op_id), edited.commit_id),
        None => (None, found.commit_id),
    })
}

/// Records an edit's provenance (R3.04) for `workspace` when the edit wrote
/// the workspace's own change, which never fails the edit. Runs on the
/// repository thread before the operation is announced, so a reader woken by
/// it finds the record (#673).
async fn record_edit_provenance(
    head: &RepoHead,
    target: &Target,
    workspace: &WorkspaceRecord,
    commit: &CommitIdHex,
) {
    let Some(provenance) = target.manager.provenance() else {
        return;
    };
    let repo = head.repo.readonly();
    let (change_id, tree_id) = match files::commit_tree_id(&repo, commit).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(
                error = %ErrorChain(&error),
                "cannot read the edited commit to record its provenance"
            );
            return;
        }
    };
    if change_id.as_str() != workspace.change_id {
        return;
    }
    provenance.record(&crate::provenance::record::Commit {
        at: crate::provenance::session::For {
            repo_id: workspace.repo_id,
            workspace_id: workspace.id,
            owner: &workspace.owner,
            remote_token_id: workspace.remote_token_id.as_deref(),
        },
        commit_id: commit.as_str(),
        change_id: change_id.as_str(),
        tree_id: tree_id.as_deref(),
        backend: head.repo.backend_kind(),
        kind: "edit",
        recorded_at: Timestamp::now(),
    });
}

/// Step 4, on the repository thread: resolve and check again, then write.
/// Reads after the commit only degrade the answer: the write has happened.
#[expect(clippy::too_many_lines, reason = "one arm per write")]
async fn commit(
    head: &mut RepoHead,
    write: &Write,
    target: Target,
) -> Result<Written, ManagerError> {
    let mut meta = OpMeta::new(write.kind(), String::new());
    meta.workspace = target.workspace.map(|id| id.as_hex());
    meta.agent.clone_from(&target.agent);
    let last = target.manager.last_snapshots(head.id);
    let repo = head.refresh().await?;
    let (db, repo_id) = &target.records;
    let destinations = db.landing_destinations(*repo_id)?;
    let before = rewrite::working_copies(&repo).await?;
    let mut written = Written {
        op_id: None,
        change: None,
        abandoned: None,
        dependents: Vec::new(),
        landed: Vec::new(),
        started: Vec::new(),
        rebase: None,
        made: None,
        below_change: None,
        before,
        after: Vec::new(),
    };
    // The commit a describe or an edit leaves, for the response's change.
    let mut changed_commit = None;
    match write {
        Write::Describe {
            revision,
            description,
            expected,
            signoff,
            reset_author,
        } => {
            let found = resolve_target(
                head,
                (&repo, &last),
                (revision, Check::Writable),
                expected,
                &target,
                &destinations,
            )
            .await?;
            meta.description = format!("{}{}", oplog::DESCRIBE_PREFIX, found.commit_id);
            let keeps = description.is_empty() && (signoff.is_some() || *reset_author);
            let mut text = if keeps {
                head.repo.description_of(&found.commit_id).await?
            } else {
                description.clone()
            };
            if let Some(identity) = signoff {
                text = rewrite::with_signoff(&text, &identity.name, &identity.email)?;
            }
            let described = head
                .repo
                .describe_commit_with(&found.commit_id, &text, *reset_author, &meta)
                .await?;
            changed_commit = Some(
                described
                    .as_ref()
                    .map_or(&found.commit_id, |described| &described.commit_id)
                    .clone(),
            );
            written.op_id = described.map(|described| described.op_id);
        }
        Write::Abandon { revision, expected } => {
            let found = resolve_target(
                head,
                (&repo, &last),
                (revision, Check::Writable),
                expected,
                &target,
                &destinations,
            )
            .await?;
            // Read before the abandon hides the commit (#424).
            written.below_change = head
                .repo
                .change_id_of(&found.commit_id)
                .await
                .ok()
                .map(|change| change.to_string());
            meta.description = format!("{}{}", oplog::ABANDON_PREFIX, found.commit_id);
            let abandoned = head.repo.abandon_commit(&found.commit_id, &meta).await?;
            written.op_id = Some(abandoned.op_id);
            written.abandoned = Some(found.commit_id);
        }
        Write::Undo {
            operation,
            transitions,
            record,
        } => {
            let undone = match &target.undone {
                Some(undone) => undone.clone(),
                None => oplog::entry(&oplog::resolve_operation(&repo, operation).await?).id,
            };
            meta.description = format!("{}{undone}", oplog::REVERT_PREFIX);
            meta.transitions.clone_from(transitions);
            meta.undo = Some(record.clone());
            let landings = db.undo_landings(*repo_id)?;
            let reverted = head
                .repo
                .revert_operation(&undone, &meta, &landings)
                .await?;
            if let Some(reverted) = reverted {
                written.op_id = Some(reverted.op_id);
                written.dependents = reverted.dependents;
            }
        }
        Write::Land {
            plan,
            landing,
            batch,
            transitions,
        } => {
            meta.description = match (plan.members.as_slice(), batch) {
                ([one], _) => format!(
                    "{} on {}",
                    oplog::transition_description("land", one.target.change.as_str()),
                    plan.bookmark
                ),
                (members, Some(batch)) => format!(
                    "reef: land {} changes on {} (batch {batch})",
                    members.len(),
                    plan.bookmark
                ),
                (members, None) => {
                    format!("reef: land {} changes on {}", members.len(), plan.bookmark)
                }
            };
            meta.transitions.clone_from(transitions);
            meta.landing.clone_from(landing);
            meta.batch.clone_from(batch);
            let landed = head.repo.land_chain(plan, &meta).await?;
            changed_commit = landed.members.last().map(|member| member.commit.clone());
            written.op_id = Some(landed.op_id);
            written.landed = landed.members;
        }
        Write::Rebase {
            revision,
            onto,
            mode,
            expected,
            remote,
            transitions,
            description,
        } => {
            let expected = rewrite::parse_expected(&repo, expected)?;
            let jj_name = target.workspace.map(|id| id.jj_workspace_name());
            let request =
                rebase_request(revision, onto, *mode, expected.as_ref(), remote.as_deref());
            let scope = scope(head, jj_name.as_deref());
            let planned = match rebase::plan(&repo, &request, &scope, &destinations).await {
                // A commit step 3's snapshot rewrote (the caller named a
                // working-copy commit by id) is followed, as `resolve_target`
                // follows one; with an expected id it is a mismatch.
                Err(rebase::RebaseError::Hidden(old)) => {
                    let Some(new) = target.rewritten.get(&old) else {
                        return Err(rebase::RebaseError::Hidden(old).into());
                    };
                    if let Some(expected) = expected {
                        return Err(rebase::RebaseError::Mismatch {
                            expected,
                            actual: new.clone(),
                        }
                        .into());
                    }
                    let request =
                        rebase_request(new.as_str(), onto, *mode, None, remote.as_deref());
                    rebase::plan(&repo, &request, &scope, &destinations).await?
                }
                planned => planned?,
            };
            last.refuse_moved(&repo, &planned.commit_id).await?;
            meta.description = format!(
                "{}{} onto {}",
                oplog::REBASE_PREFIX,
                planned
                    .change_id
                    .as_str()
                    .get(..12)
                    .unwrap_or(planned.change_id.as_str()),
                planned.destination.name
            );
            if !transitions.is_empty() {
                meta.description.clone_from(description);
                meta.transitions.clone_from(transitions);
            }
            let rebased = head.repo.rebase(&planned, &meta).await?;
            changed_commit = Some(
                rebased
                    .started
                    .clone()
                    .unwrap_or_else(|| rebased.commit_id.clone()),
            );
            written.op_id.clone_from(&rebased.op_id);
            written.rebase = Some(RebaseOutcome {
                plan: planned,
                rebased,
                working_copies: Vec::new(),
            });
        }
        Write::Revert {
            destination,
            expected,
            commits,
            change_id,
            description,
            transitions,
        } => {
            let plan = revert::plan(&repo, destination, expected, commits, Some(change_id)).await?;
            let count = plan.commits.len();
            meta.description = format!(
                "{}{count} {} onto {destination}",
                oplog::REVERT_COMMITS_PREFIX,
                if count == 1 { "commit" } else { "commits" }
            );
            meta.transitions.clone_from(transitions);
            let reverted = head.repo.revert_on(&plan, description, &meta).await?;
            changed_commit = Some(reverted.commit_id.clone());
            written.made = Some(reverted.commit_id);
            written.op_id = Some(reverted.op_id);
        }
        Write::StartOnLanded {
            workspaces,
            transitions,
            description,
        } => {
            meta.description.clone_from(description);
            meta.transitions.clone_from(transitions);
            let started = head
                .repo
                .start_on_landed(workspaces, &destinations, &meta)
                .await?;
            written.op_id = started.op_id;
            written.started = started.started;
        }
        Write::Edit {
            target: edit_target,
            expected,
            edits,
            description,
            provenance,
        } => {
            let (op_id, commit) = commit_edit(
                head,
                (&repo, &last),
                edit_target,
                expected,
                (edits, description.as_deref()),
                (&target, &mut meta),
                &destinations,
            )
            .await?;
            if let Some(workspace) = provenance {
                record_edit_provenance(head, &target, workspace, &commit).await;
            }
            changed_commit = Some(commit);
            written.op_id = op_id;
        }
    }
    let repo = head.repo.readonly();
    if let Some(commit) = changed_commit {
        let jj_name = target.workspace.map(|id| id.jj_workspace_name());
        let described = match Describer::new(&repo, &scope(head, jj_name.as_deref())) {
            Ok(describer) => describer.describe(&commit).await,
            Err(error) => Err(error),
        };
        match described {
            Ok(change) => written.change = Some(change),
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot describe the change just written; answering without it");
            }
        }
    }
    if written.below_change.is_none() {
        written.below_change = written
            .change
            .as_ref()
            .map(|change| change.change_id.to_string());
    }
    match rewrite::working_copies(&repo).await {
        Ok(after) => {
            if let Some(outcome) = &mut written.rebase {
                outcome.working_copies = after
                    .iter()
                    .map(|copy| (copy.workspace.clone(), copy.commit_id.clone()))
                    .collect();
            }
            written.after = after;
        }
        Err(error) => {
            // No follows: each workspace adopts at its next snapshot.
            tracing::warn!(error = %ErrorChain(&error), "cannot read the working copies after the write; workspaces adopt it at their next snapshot");
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::owner_of_marked;

    // The operation's agent carries the listener's marks (`RemoteToken::mark`,
    // `oplog::mark_web`). A notice names the agent or the token, never the
    // marks (#424, S-408).
    #[test]
    fn a_notices_owner_carries_no_listener_mark() {
        assert_eq!(owner_of_marked("alice"), "alice");
        assert_eq!(owner_of_marked("alice\u{1}tok_1\u{1}laptop"), "alice");
        assert_eq!(owner_of_marked("\u{1}tok_1\u{1}laptop"), "laptop");
        assert_eq!(owner_of_marked("\u{2}session-1"), "a person on the web");
        assert_eq!(owner_of_marked(""), "");
    }
}
