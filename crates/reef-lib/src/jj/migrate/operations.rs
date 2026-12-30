//! Step 2 of ADR 0128 decision 14: every operation and view, rewritten parents first into
//! the staging op store, with every commit id mapped.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore as _;
use jj_lib::op_store::{
    OpStore as _, Operation, OperationId, RefTarget, RemoteRef, RemoteView, RootOperationData, View,
};
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;
use reef_objects::ObjectId;

use super::plan::Plan;
use super::source::Source;
use super::{MigrateError, Point, Result, Step, Watch, hit, io_at};

/// Old operation id to new, the root's included.
pub(super) type Rewritten = HashMap<OperationId, OperationId>;

/// `view` with each commit id passed through `map` and no `git_refs`, `git_heads` or `git`
/// remote: those describe the git repository left behind.
pub(super) fn map_view(view: &View, map: &impl Fn(&CommitId) -> Result<CommitId>) -> Result<View> {
    let target = |target: &RefTarget| -> Result<RefTarget> {
        let terms = target
            .iter()
            .map(|id| id.as_ref().map(map).transpose())
            .collect::<Result<Vec<_>>>()?;
        Ok(Merge::from_vec(terms))
    };
    let targets = |refs: &BTreeMap<_, RefTarget>| {
        refs.iter()
            .map(|(name, old)| Ok((Clone::clone(name), target(old)?)))
            .collect::<Result<BTreeMap<_, _>>>()
    };
    let remote_refs = |refs: &BTreeMap<_, RemoteRef>| {
        refs.iter()
            .map(|(name, old)| {
                let new = RemoteRef {
                    target: target(&old.target)?,
                    state: old.state,
                };
                Ok((Clone::clone(name), new))
            })
            .collect::<Result<BTreeMap<_, _>>>()
    };
    let remote_views = view
        .remote_views
        .iter()
        .filter(|(name, _)| *name != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
        .map(|(name, remote)| {
            let new = RemoteView {
                bookmarks: remote_refs(&remote.bookmarks)?,
                tags: remote_refs(&remote.tags)?,
            };
            Ok((name.clone(), new))
        })
        .collect::<Result<_>>()?;
    Ok(View {
        head_ids: view.head_ids.iter().map(map).collect::<Result<_>>()?,
        local_bookmarks: targets(&view.local_bookmarks)?,
        local_tags: targets(&view.local_tags)?,
        remote_views,
        git_refs: BTreeMap::new(),
        git_heads: BTreeMap::new(),
        wc_commit_ids: view
            .wc_commit_ids
            .iter()
            .map(|(name, id)| Ok((name.clone(), map(id)?)))
            .collect::<Result<_>>()?,
    })
}

/// `operation`'s commit predecessors with each commit id passed through `map`.
pub(super) fn map_predecessors(
    operation: &Operation,
    map: &impl Fn(&CommitId) -> Result<CommitId>,
) -> Result<Option<BTreeMap<CommitId, Vec<CommitId>>>> {
    let Some(predecessors) = &operation.commit_predecessors else {
        return Ok(None);
    };
    predecessors
        .iter()
        .map(|(new, old)| Ok((map(new)?, old.iter().map(map).collect::<Result<_>>()?)))
        .collect::<Result<_>>()
        .map(Some)
}

/// Writes the op store and op heads of the staging repository at `staging`, whose
/// `op_store` and `op_heads` directories are new.
pub(super) async fn rewrite(
    source: &Source,
    plan: &Plan,
    commit: &impl Fn(&CommitId) -> Result<CommitId>,
    staging: &Path,
    watch: &mut Watch<'_>,
) -> Result<Rewritten> {
    let op_store = staging.join("op_store/reef");
    std::fs::create_dir(&op_store).map_err(io_at(&op_store))?;
    let root_data = RootOperationData {
        root_commit_id: CommitId::from_bytes(ObjectId::ROOT_COMMIT.as_bytes()),
    };
    let op_store = SimpleOpStore::init(&op_store, root_data).map_err(MigrateError::load)?;
    let root = op_store.root_operation_id().clone();
    let mut rewritten = Rewritten::from([(root.clone(), root.clone())]);
    let new_id = |rewritten: &Rewritten, old: &OperationId| {
        rewritten.get(old).cloned().ok_or_else(|| {
            MigrateError::Differs(format!("operation {} came before a parent", old.hex()))
        })
    };

    watch.start(Step::Operations, plan.operations.len())?;
    for (old, operation) in &plan.operations {
        let view = source.op_store.read_view(&operation.view_id).await?;
        let view_id = op_store.write_view(&map_view(&view, commit)?).await?;
        let operation = Operation {
            view_id,
            parents: operation
                .parents
                .iter()
                .map(|parent| new_id(&rewritten, parent))
                .collect::<Result<_>>()?,
            metadata: operation.metadata.clone(),
            commit_predecessors: map_predecessors(operation, commit)?,
        };
        let new = op_store.write_operation(&operation).await?;
        rewritten.insert(old.clone(), new);
        hit(Point::OperationWritten);
        watch.tick(0)?;
    }

    let heads = staging.join("op_heads/reef");
    std::fs::create_dir(&heads).map_err(io_at(&heads))?;
    let heads = SimpleOpHeadsStore::init(&heads, &root).map_err(MigrateError::load)?;
    for (at, old) in source.op_heads.iter().enumerate() {
        let replaced: &[OperationId] = if at == 0 {
            std::slice::from_ref(&root)
        } else {
            &[]
        };
        heads
            .update_op_heads(replaced, &new_id(&rewritten, old)?)
            .await?;
    }
    Ok(rewritten)
}
