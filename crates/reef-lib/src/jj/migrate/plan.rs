//! Everything the operation log reaches, found before anything is converted: the operations,
//! the commits, trees, files and symlinks, each after what it names, and every refusal that
//! can be told from the source alone.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{Backend as _, CommitId};
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStore as _, Operation, OperationId, View};
use jj_lib::protos::local_working_copy::TreeState;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::workspace::{DefaultWorkspaceLoaderFactory, WorkspaceLoaderFactory as _};
use jj_lib::workspace_store::WorkspaceStore as _;
use prost::Message as _;

use super::source::{Source, parse_tree};
use super::{MigrateError, Result, Watch, io_at, quoted};
use crate::jj::gc::{names_workspace, same_repository};
use crate::jj::workspace::REEF_WORKSPACE_PREFIX;

/// The longest symlink target a Reef symlink object holds (ADR 0128 decision 2).
const MAX_SYMLINK: u64 = 65_535;

/// What a migration converts, each list in an order that puts an object after all it names.
#[derive(Default)]
pub(super) struct Plan {
    /// Every operation but the root, parents first.
    pub operations: Vec<(OperationId, Operation)>,
    /// The user's workspaces that the head views name, with their directories.
    pub workspaces: Vec<(WorkspaceNameBuf, PathBuf)>,
    /// Reef's own workspaces that the head views name, which are left out.
    pub reef_workspaces: BTreeSet<String>,
    pub files: Vec<gix::ObjectId>,
    pub symlinks: Vec<gix::ObjectId>,
    pub trees: Vec<gix::ObjectId>,
    /// Each commit with the predecessors it keeps.
    pub commits: Vec<(gix::ObjectId, Vec<gix::ObjectId>)>,
}

impl Plan {
    pub(super) fn objects(&self) -> usize {
        self.files.len() + self.symlinks.len() + self.trees.len() + self.commits.len()
    }
}

/// What a commit names.
struct Found {
    parents: Vec<gix::ObjectId>,
    predecessors: Vec<gix::ObjectId>,
    trees: Vec<gix::ObjectId>,
}

/// Whether `name` is one Reef gives its own workspaces: `reef-` and the 16 hex digits of a
/// workspace id (ADR 0014). A user's workspace may start the same way.
pub(super) fn is_reefs_own(name: &str) -> bool {
    name.strip_prefix(REEF_WORKSPACE_PREFIX).is_some_and(|id| {
        id.len() == 16
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The git id of jj's commit or tree id in a git-backed repository.
pub(super) fn git_id(id: &[u8]) -> Result<gix::ObjectId> {
    gix::ObjectId::try_from(id).map_err(|_| {
        MigrateError::unrepresentable("an id the repository holds", "it is not a git object id")
    })
}

/// Every commit `view` names that the migrated view keeps: all but `git_refs`, `git_heads`
/// and the `git` remote's refs, which describe the git repository left behind.
pub(super) fn view_commits(view: &View) -> impl Iterator<Item = &CommitId> {
    let local = view
        .local_bookmarks
        .values()
        .chain(view.local_tags.values());
    let remote = view
        .remote_views
        .iter()
        .filter(|(name, _)| *name != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
        .flat_map(|(_, remote)| remote.bookmarks.values().chain(remote.tags.values()))
        .map(|remote_ref| &remote_ref.target);
    view.head_ids
        .iter()
        .chain(
            local
                .chain(remote)
                .flat_map(|target| target.iter().flatten()),
        )
        .chain(view.wc_commit_ids.values())
}

impl Plan {
    pub(super) async fn new(
        source: &Source,
        workspace_root: &Path,
        watch: &Watch<'_>,
    ) -> Result<Self> {
        let mut plan = Self {
            operations: operations(source).await?,
            ..Self::default()
        };
        let mut found = BTreeMap::new();
        let mut workspace_names = BTreeSet::new();
        for (id, operation) in &plan.operations {
            watch.check_cancel()?;
            let view = source.op_store.read_view(&operation.view_id).await?;
            let named_by = format!(" (named by operation {:.12})", id.hex());
            let predecessors = operation
                .commit_predecessors
                .iter()
                .flatten()
                .flat_map(|(new, old)| std::iter::once(new).chain(old));
            for commit in view_commits(&view).chain(predecessors) {
                add_commit(source, &mut found, git_id(commit.as_bytes())?, &named_by).await?;
            }
            if source.op_heads.contains(id) {
                for name in view.wc_commit_ids.keys() {
                    if is_reefs_own(name.as_str()) {
                        plan.reef_workspaces.insert(name.as_str().to_owned());
                    } else {
                        workspace_names.insert(name.clone());
                    }
                }
            }
        }
        // A predecessor git no longer has, with everything below it, is left out.
        let mut predecessors: VecDeque<gix::ObjectId> = found
            .values()
            .flat_map(|commit: &Found| commit.predecessors.iter().copied())
            .collect();
        while let Some(id) = predecessors.pop_front() {
            watch.check_cancel()?;
            if id.is_null() || found.contains_key(&id) {
                continue;
            }
            match add_commit(source, &mut found, id, "").await {
                Ok(added) => {
                    for id in added {
                        predecessors.extend(found[&id].predecessors.iter().copied());
                    }
                }
                Err(MigrateError::Missing { .. }) => {
                    tracing::info!(commit_id = %id, "omitting a predecessor git no longer has");
                }
                Err(error) => return Err(error),
            }
        }

        let mut seen = Seen::default();
        for (name, path) in workspaces(
            &source.layout.repo_path,
            &source.jj,
            workspace_root,
            workspace_names,
        )? {
            for tree in tree_state_trees(source, &name, &path)? {
                let needed_by = format!(" (checked out in workspace `{}`)", name.as_str());
                seen.walk(source, &mut plan, tree, &needed_by, watch)?;
            }
            plan.workspaces.push((name, path));
        }
        plan.commits = parents_first(&found);
        let commits: Vec<_> = plan.commits.iter().map(|(id, _)| *id).collect();
        for id in commits {
            for tree in &found[&id].trees {
                let needed_by = format!(" of commit {id}");
                seen.walk(source, &mut plan, *tree, &needed_by, watch)?;
            }
        }
        Ok(plan)
    }
}

/// Every operation reachable from the op heads but the root, parents first.
async fn operations(source: &Source) -> Result<Vec<(OperationId, Operation)>> {
    let mut operations = Vec::new();
    let mut seen = HashSet::from([source.op_store.root_operation_id().clone()]);
    let mut stack: Vec<(OperationId, Option<Operation>)> = source
        .op_heads
        .iter()
        .map(|id| (id.clone(), None))
        .collect();
    while let Some((id, expanded)) = stack.pop() {
        if let Some(operation) = expanded {
            operations.push((id, operation));
            continue;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let operation = source.op_store.read_operation(&id).await?;
        let parents = operation.parents.clone();
        stack.push((id, Some(operation)));
        stack.extend(parents.into_iter().map(|id| (id, None)));
    }
    Ok(operations)
}

/// Adds `root` and every ancestor `found` lacks, and returns their ids. Adds nothing
/// unless git has them all.
async fn add_commit(
    source: &Source,
    found: &mut BTreeMap<gix::ObjectId, Found>,
    root: gix::ObjectId,
    needed_by: &str,
) -> Result<Vec<gix::ObjectId>> {
    let mut new = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![(root, needed_by.to_owned())];
    while let Some((id, needed_by)) = stack.pop() {
        if id.is_null() || found.contains_key(&id) || !seen.insert(id) {
            continue;
        }
        let data = source.read(id, Kind::Commit, || needed_by)?;
        let commit = gix::objs::CommitRef::from_bytes(&data, source.hash).map_err(|_| {
            MigrateError::unrepresentable(format!("commit {id}"), "it is not a git commit")
        })?;
        let parents: Vec<gix::ObjectId> = commit.parents().collect();
        for parent in &parents {
            stack.push((*parent, format!(" (a parent of commit {id})")));
        }
        new.push((id, parents));
    }
    let ids = new.iter().map(|(id, _)| *id).collect();
    // The newest first: jj's read imports a commit it has no extras row for and all its
    // ancestors in one write.
    for (id, parents) in new {
        let commit = source
            .backend
            .read_commit(&CommitId::from_bytes(id.as_bytes()))
            .await?;
        let predecessors = commit
            .predecessors
            .iter()
            .map(|id| git_id(id.as_bytes()))
            .collect::<Result<_>>()?;
        let trees = commit
            .root_tree
            .iter()
            .map(|id| git_id(id.as_bytes()))
            .collect::<Result<_>>()?;
        found.insert(
            id,
            Found {
                parents,
                predecessors,
                trees,
            },
        );
    }
    Ok(ids)
}

/// Every commit after its parents and after the predecessors it keeps. A predecessor that
/// would close a cycle is omitted.
fn parents_first(
    found: &BTreeMap<gix::ObjectId, Found>,
) -> Vec<(gix::ObjectId, Vec<gix::ObjectId>)> {
    let mut waiting: BTreeMap<gix::ObjectId, (usize, usize)> = BTreeMap::new();
    let mut children: BTreeMap<gix::ObjectId, Vec<(gix::ObjectId, bool)>> = BTreeMap::new();
    for (id, commit) in found {
        let count = waiting.entry(*id).or_default();
        for parent in commit.parents.iter().filter(|id| found.contains_key(*id)) {
            count.0 += 1;
            children.entry(*parent).or_default().push((*id, true));
        }
        for predecessor in commit
            .predecessors
            .iter()
            .filter(|id| found.contains_key(*id))
        {
            count.1 += 1;
            children.entry(*predecessor).or_default().push((*id, false));
        }
    }
    let mut ready: BTreeSet<gix::ObjectId> = waiting
        .iter()
        .filter(|(_, count)| **count == (0, 0))
        .map(|(id, _)| *id)
        .collect();
    let mut ordered = Vec::with_capacity(found.len());
    let mut emitted = HashSet::new();
    while ordered.len() < found.len() {
        let id = ready.pop_first().or_else(|| {
            // Parents cannot form a cycle, so some commit waits only for predecessors.
            waiting
                .iter()
                .find(|(id, count)| count.0 == 0 && !emitted.contains(*id))
                .map(|(id, _)| *id)
        });
        let Some(id) = id else { break };
        let kept = found[&id]
            .predecessors
            .iter()
            .filter(|id| emitted.contains(*id))
            .copied()
            .collect();
        ordered.push((id, kept));
        emitted.insert(id);
        for (child, is_parent) in children.get(&id).into_iter().flatten() {
            if emitted.contains(child) {
                continue;
            }
            let count = waiting.entry(*child).or_default();
            if *is_parent {
                count.0 -= 1;
            } else {
                count.1 -= 1;
            }
            if *count == (0, 0) {
                ready.insert(*child);
            }
        }
    }
    ordered
}

#[derive(Default)]
struct Seen {
    trees: HashSet<gix::ObjectId>,
    files: HashSet<gix::ObjectId>,
    symlinks: HashSet<gix::ObjectId>,
}

impl Seen {
    /// Adds the tree `root` and all below it, checking what only the path can name.
    fn walk(
        &mut self,
        source: &Source,
        plan: &mut Plan,
        root: gix::ObjectId,
        of: &str,
        watch: &Watch<'_>,
    ) -> Result<()> {
        let mut stack = vec![(root, String::new(), false)];
        while let Some((id, path, expanded)) = stack.pop() {
            if expanded {
                plan.trees.push(id);
                continue;
            }
            if !self.trees.insert(id) {
                continue;
            }
            watch.check_cancel()?;
            let at = |path: &str| format!(" (at `{path}` in the tree{of})");
            let data = source.read(id, Kind::Tree, || at(&path))?;
            let entries = parse_tree(&data, id)?;
            stack.push((id, path.clone(), true));
            let mut names = HashSet::new();
            for entry in entries {
                let refuse = |reason: &str| {
                    let name = String::from_utf8_lossy(entry.name);
                    MigrateError::unrepresentable(
                        format!("tree {id}{}", at(&path)),
                        format!("its entry `{name}` {reason}"),
                    )
                };
                let name = std::str::from_utf8(entry.name).map_err(|_| refuse("is not UTF-8"))?;
                if matches!(name, "" | "." | "..") || name.contains('/') {
                    return Err(refuse("is a name Reef does not allow"));
                }
                if !names.insert(name) {
                    return Err(refuse("appears twice"));
                }
                let path = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}/{name}")
                };
                match entry.kind {
                    EntryKind::Tree => stack.push((entry.id, path, false)),
                    EntryKind::Blob | EntryKind::BlobExecutable => {
                        if self.files.insert(entry.id) {
                            source.blob_size(entry.id, || at(&path))?;
                            plan.files.push(entry.id);
                        }
                    }
                    EntryKind::Link => {
                        if self.symlinks.insert(entry.id) {
                            let size = source.blob_size(entry.id, || at(&path))?;
                            let refused = |reason: &str| {
                                MigrateError::unrepresentable(
                                    format!("symlink `{path}`{of}"),
                                    reason,
                                )
                            };
                            if size > MAX_SYMLINK {
                                return Err(refused("its target is over 65,535 bytes"));
                            }
                            let target = source.read(entry.id, Kind::Blob, || at(&path))?;
                            std::str::from_utf8(&target)
                                .map_err(|_| refused("its target is not UTF-8"))?;
                            plan.symlinks.push(entry.id);
                        }
                    }
                    EntryKind::Commit => {}
                }
            }
        }
        Ok(())
    }
}

/// The name of the workspace whose `checkout` file is at `checkout`.
pub(super) fn checked_out(checkout: &Path) -> Result<WorkspaceNameBuf> {
    let bytes = std::fs::read(checkout).map_err(io_at(checkout))?;
    let checkout = jj_lib::protos::local_working_copy::Checkout::decode(&*bytes)
        .map_err(MigrateError::load)?;
    Ok(checkout.workspace_name.into())
}

/// Where each of the workspaces `names` is checked out. `jj` names the repository at
/// `repo_path`, to start a command an error prints. A directory that is recorded for a
/// workspace and is not it is refused: nothing there is read or locked.
pub(super) fn workspaces(
    repo_path: &Path,
    jj: &str,
    workspace_root: &Path,
    names: BTreeSet<WorkspaceNameBuf>,
) -> Result<Vec<(WorkspaceNameBuf, PathBuf)>> {
    let dir = repo_path.join("workspace_store");
    // Loading a store with no map would write one.
    let store = dir
        .join("index")
        .is_file()
        .then(|| SimpleWorkspaceStore::load(&dir))
        .transpose()
        .map_err(MigrateError::load)?;
    let here = checked_out(&workspace_root.join(".jj/working_copy/checkout"))?;
    names
        .into_iter()
        .map(|name| {
            // The workspace this is run in is here, whatever the map says: a copied or
            // moved repository's map may still name where it was.
            let path = if name == here {
                Some(workspace_root.to_owned())
            } else {
                match &store {
                    Some(store) => store.get_workspace_path(&name)?,
                    None => None,
                }
            };
            let refused = |reason: String, path: Option<&Path>| MigrateError::Workspace {
                name: name.as_str().to_owned(),
                reason,
                forget: forget_command(jj, name.as_str(), path),
            };
            let Some(path) = path else {
                return Err(refused("has no recorded directory".to_owned(), None));
            };
            if let Some(reason) = foreign(&path, repo_path, name.as_str())? {
                return Err(refused(reason, Some(&path)));
            }
            Ok((name, path))
        })
        .collect()
}

/// Why the workspace in `path` is not `name` of the repository at `repo_path`, if it is one.
/// A directory with no `.jj` is left for the read of its working copy to report.
fn foreign(path: &Path, repo_path: &Path, name: &str) -> Result<Option<String>> {
    if !path.join(".jj").is_dir() {
        return Ok(None);
    }
    let ours = DefaultWorkspaceLoaderFactory
        .create(path)
        .is_ok_and(|loader| same_repository(loader.repo_path(), repo_path));
    if !ours {
        return Ok(Some(format!(
            "is recorded at {}, whose `.jj/repo` does not name this repository",
            path.display()
        )));
    }
    let checkout = path.join(".jj/working_copy/checkout");
    if !checkout.is_file() {
        return Ok(None);
    }
    let recorded = checked_out(&checkout)?;
    Ok((!names_workspace(recorded.as_str(), name)).then(|| {
        format!(
            "is recorded at {}, which is now workspace `{}`",
            path.display(),
            recorded.as_str()
        )
    }))
}

/// The command that forgets workspace `name`, recorded at `path`, and changes nothing
/// there. `jj workspace forget` deletes a `.git` file in the recorded directory, whatever
/// repository it belongs to, and then prunes git's worktrees, so one there is moved aside
/// meanwhile.
fn forget_command(jj: &str, name: &str, path: Option<&Path>) -> String {
    let forget = format!("{jj} workspace forget -- {}", quoted(name));
    let Some(link) = path.map(|path| path.join(".git")) else {
        return forget;
    };
    let aside = link.with_file_name(".git.reef-aside");
    // A run of this command that stopped halfway leaves the file aside.
    if !link.is_file() && (link.exists() || !aside.is_file()) {
        return forget;
    }
    let link = quoted(&link.to_string_lossy()).into_owned();
    let aside = quoted(&aside.to_string_lossy()).into_owned();
    format!(
        "[ -e {aside} ] && [ ! -e {link} ] || mv {link} {aside} && \
         {{ {forget}; mv {aside} {link}; }}"
    )
}

/// The trees the working copy of the workspace at `path` was last written from, which a
/// snapshot may have written without a commit.
pub(super) fn tree_state_trees(
    source: &Source,
    name: &WorkspaceNameBuf,
    path: &Path,
) -> Result<Vec<gix::ObjectId>> {
    let state = path.join(".jj/working_copy/tree_state");
    let bytes = std::fs::read(&state).map_err(|error| MigrateError::Workspace {
        name: name.as_str().to_owned(),
        reason: format!("cannot be read at {}: {error}", state.display()),
        forget: forget_command(&source.jj, name.as_str(), Some(path)),
    })?;
    let state = TreeState::decode(&*bytes).map_err(MigrateError::load)?;
    #[allow(
        deprecated,
        reason = "jj still reads a working copy written with the field"
    )]
    let ids = if state.tree_ids.is_empty() {
        vec![state.legacy_tree_id]
    } else {
        state.tree_ids
    };
    ids.iter()
        .filter(|id| !id.is_empty())
        .map(|id| git_id(id))
        .collect()
}
