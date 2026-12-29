//! The read-back: the staging repository, opened afresh, compared with the source. Every
//! object is read through its own references, side by side with the git object it came
//! from, and git's id is recomputed from what was read.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{Backend as _, CommitId};
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OpStore as _;
use jj_lib::repo::RepoLoader;
use jj_lib::settings::UserSettings;
use jj_lib::workspace_store::WorkspaceStore as _;
use reef_objects::git::{BlobHasher, GitEntry, commit_id, tree_id};
use reef_objects::{EntryValue, GitMode, Object, ObjectId, decode};
use reef_pack::{MapKind, ObjectCache};

use super::convert::{Map, git_hash};
use super::operations::{Rewritten, map_predecessors, map_view};
use super::plan::{Plan, git_id, view_commits};
use super::source::{Source, parse_tree};
use super::{MigrateError, Result, Step, Watch, io_at};
use crate::jj::factories::{NoSources, store_factories};
use crate::jj::fence::ReefWorkspaceStore;
use crate::jj::git_check::commit_matches_origin;
use crate::jj::reef_backend::{ReefBackend, reef_commit_to_jj};

/// The git ids that will not resolve in the migrated repository.
#[derive(Default)]
pub(super) struct Unresolved {
    pub commits: BTreeSet<gix::ObjectId>,
    pub trees: BTreeSet<gix::ObjectId>,
}

/// A Reef object and the git object it must say the same as.
type Pair = (MapKind, ObjectId, gix::ObjectId);

enum Frame {
    Enter(Pair),
    /// All the pair names has been read.
    Leave(Pair),
}

struct Reader<'a> {
    source: &'a Source,
    cache: Arc<ObjectCache>,
    /// The predecessors each git commit kept.
    predecessors: HashMap<gix::ObjectId, &'a [gix::ObjectId]>,
    entered: HashSet<Pair>,
    /// Git's id recomputed for each Reef file, symlink and tree read.
    computed: HashMap<(MapKind, ObjectId), Vec<u8>>,
    /// Each file's content length.
    sizes: HashMap<ObjectId, u64>,
    unresolved: Unresolved,
}

fn differs(what: impl std::fmt::Display) -> MigrateError {
    MigrateError::Differs(what.to_string())
}

impl Reader<'_> {
    fn bytes(&self, id: ObjectId) -> Result<Arc<[u8]>> {
        if id == ObjectId::EMPTY_TREE {
            return Ok(Arc::from([4u8, 0]));
        }
        self.cache
            .get(&id)?
            .ok_or_else(|| differs(format_args!("object {} does not read back", id.hex())))
    }

    /// Reads `root` and everything it names that has not been read.
    async fn walk(&mut self, root: Pair, watch: &mut Watch<'_>) -> Result<()> {
        let mut stack = vec![Frame::Enter(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(pair) => {
                    if !self.entered.insert(pair) {
                        continue;
                    }
                    let (kind, reef, git) = pair;
                    match kind {
                        MapKind::Commit => self.enter_commit(reef, git, &mut stack).await?,
                        MapKind::Tree => self.enter_tree(reef, git, &mut stack)?,
                        MapKind::File => self.file(reef, git)?,
                        MapKind::Symlink => self.symlink(reef, git)?,
                    }
                    watch.tick(0)?;
                }
                Frame::Leave((MapKind::Tree, reef, git)) => self.leave_tree(reef, git)?,
                Frame::Leave((_, reef, git)) => self.leave_commit(reef, git)?,
            }
        }
        Ok(())
    }

    async fn enter_commit(
        &mut self,
        reef: ObjectId,
        git: gix::ObjectId,
        stack: &mut Vec<Frame>,
    ) -> Result<()> {
        let bytes = self.bytes(reef)?;
        let Ok(Object::Commit(stored)) = decode(&bytes) else {
            return Err(differs(format_args!("commit {git} is not a commit")));
        };
        let raw = self.source.read(git, Kind::Commit, String::new)?;
        let id = commit_id(git_hash(self.source.hash), stored.git_origin).map_err(differs)?;
        if stored.git_origin != raw || id != git.as_bytes() {
            return Err(differs(format_args!("commit {git} holds another origin")));
        }
        let source = self
            .source
            .backend
            .read_commit(&CommitId::from_bytes(git.as_bytes()))
            .await?;
        let staged = reef_commit_to_jj(&stored, &bytes).map_err(differs)?;
        if staged.change_id != source.change_id
            || staged.description != source.description
            || staged.author != source.author
            || staged.committer != source.committer
            || staged.conflict_labels != source.conflict_labels
        {
            return Err(differs(format_args!("commit {git} says something else")));
        }
        let kept = self.predecessors.get(&git).copied().unwrap_or_default();
        let trees: Vec<_> = source.root_tree.iter().collect();
        if stored.parents.len() != source.parents.len()
            || stored.predecessors.len() != kept.len()
            || stored.trees.len() != trees.len()
        {
            return Err(differs(format_args!("commit {git} has other references")));
        }
        stack.push(Frame::Leave((MapKind::Commit, reef, git)));
        for (reef, git_parent) in stored.parents.iter().zip(&source.parents) {
            let git_parent = git_id(git_parent.as_bytes())?;
            if git_parent.is_null() != (*reef == ObjectId::ROOT_COMMIT) {
                return Err(differs(format_args!("commit {git} has another parent")));
            }
            if !git_parent.is_null() {
                stack.push(Frame::Enter((MapKind::Commit, *reef, git_parent)));
            }
        }
        for (reef, git) in stored.predecessors.iter().zip(kept) {
            stack.push(Frame::Enter((MapKind::Commit, *reef, *git)));
        }
        for (reef, git) in stored.trees.iter().zip(trees) {
            stack.push(Frame::Enter((
                MapKind::Tree,
                *reef,
                git_id(git.as_bytes())?,
            )));
        }
        Ok(())
    }

    fn leave_commit(&mut self, reef: ObjectId, git: gix::ObjectId) -> Result<()> {
        let bytes = self.bytes(reef)?;
        let Ok(Object::Commit(stored)) = decode(&bytes) else {
            return Err(differs(format_args!("commit {git} is not a commit")));
        };
        let commit = reef_commit_to_jj(&stored, &bytes).map_err(differs)?;
        let origin = gix::objs::CommitRef::from_bytes(stored.git_origin, self.source.hash)
            .map_err(|_| differs(format_args!("commit {git} has an unreadable origin")))?;
        let parents: Vec<_> = origin.parents().collect();
        let pair = match stored.trees.as_slice() {
            [tree] => commit_matches_origin(
                stored.git_origin,
                self.source.hash,
                &commit,
                &parents,
                &self.computed[&(MapKind::Tree, *tree)],
            ),
            _ => false,
        };
        if !self.paired(MapKind::Commit, reef, git, pair)? {
            self.unresolved.commits.insert(git);
        }
        Ok(())
    }

    fn enter_tree(
        &mut self,
        reef: ObjectId,
        git: gix::ObjectId,
        stack: &mut Vec<Frame>,
    ) -> Result<()> {
        let bytes = self.bytes(reef)?;
        let Ok(Object::Tree(stored)) = decode(&bytes) else {
            return Err(differs(format_args!("tree {git} is not a tree")));
        };
        let data = self.source.read(git, Kind::Tree, String::new)?;
        let mut raw = parse_tree(&data, git)?;
        raw.sort_by_key(|entry| entry.name);
        if raw.len() != stored.entries.len() {
            return Err(differs(format_args!("tree {git} has other entries")));
        }
        stack.push(Frame::Leave((MapKind::Tree, reef, git)));
        for (entry, raw) in stored.entries.iter().zip(&raw) {
            let other = || {
                differs(format_args!(
                    "entry `{}` of tree {git} is another",
                    entry.name
                ))
            };
            // Without a `git_mode`, git's mode was the canonical one, or one no
            // `git_mode` may hold.
            let mode = match entry.git_mode {
                Some(mode) => mode.as_bytes() == raw.mode,
                None => {
                    entry.mode_bytes() == raw.mode || GitMode::new(&entry.value, raw.mode).is_err()
                }
            };
            if entry.name.as_bytes() != raw.name || !mode {
                return Err(other());
            }
            let child = match (&entry.value, raw.kind) {
                (EntryValue::Tree(id), EntryKind::Tree) => (MapKind::Tree, *id),
                (EntryValue::Symlink(id), EntryKind::Link) => (MapKind::Symlink, *id),
                (
                    EntryValue::File { id, executable, .. },
                    EntryKind::Blob | EntryKind::BlobExecutable,
                ) if *executable == (raw.kind == EntryKind::BlobExecutable) => (MapKind::File, *id),
                (EntryValue::GitSubmodule(id), EntryKind::Commit) if *id == raw.id.as_bytes() => {
                    continue;
                }
                _ => return Err(other()),
            };
            stack.push(Frame::Enter((child.0, child.1, raw.id)));
        }
        Ok(())
    }

    fn leave_tree(&mut self, reef: ObjectId, git: gix::ObjectId) -> Result<()> {
        let bytes = self.bytes(reef)?;
        let Ok(Object::Tree(stored)) = decode(&bytes) else {
            return Err(differs(format_args!("tree {git} is not a tree")));
        };
        let mut entries = Vec::with_capacity(stored.entries.len());
        for entry in &stored.entries {
            let id = match &entry.value {
                EntryValue::File { id, size, .. } => {
                    if self.sizes.get(id) != Some(size) {
                        return Err(differs(format_args!(
                            "tree {git} records another size for `{}`",
                            entry.name
                        )));
                    }
                    self.computed[&(MapKind::File, *id)].as_slice()
                }
                EntryValue::Symlink(id) => self.computed[&(MapKind::Symlink, *id)].as_slice(),
                EntryValue::Tree(id) => self.computed[&(MapKind::Tree, *id)].as_slice(),
                EntryValue::GitSubmodule(id) => *id,
            };
            entries.push(GitEntry {
                name: entry.name.as_bytes(),
                mode: entry.mode_bytes(),
                id,
            });
        }
        let id = tree_id(git_hash(self.source.hash), &entries).map_err(differs)?;
        let pair = id == git.as_bytes();
        self.computed.insert((MapKind::Tree, reef), id);
        if !self.paired(MapKind::Tree, reef, git, pair)? {
            self.unresolved.trees.insert(git);
        }
        Ok(())
    }

    fn file(&mut self, reef: ObjectId, git: gix::ObjectId) -> Result<()> {
        let unreadable = || differs(format_args!("file {git} is not a file"));
        let size = match decode(&self.bytes(reef)?) {
            Ok(Object::Blob(content)) => content.len() as u64,
            Ok(Object::ChunkList(list)) => list.total_size,
            _ => return Err(unreadable()),
        };
        let mut hasher = BlobHasher::new(git_hash(self.source.hash), size);
        let mut read = 0;
        let mut stack = vec![reef];
        while let Some(id) = stack.pop() {
            match decode(&self.bytes(id)?) {
                Ok(Object::Blob(content)) => {
                    read += content.len() as u64;
                    hasher.update(content);
                }
                Ok(Object::ChunkList(list)) => {
                    stack.extend(list.children.iter().rev().map(|(id, _)| *id));
                }
                _ => return Err(unreadable()),
            }
        }
        let id = hasher.finish("a file").map_err(differs)?;
        if read != size || id != git.as_bytes() {
            return Err(differs(format_args!("file {git} holds other bytes")));
        }
        self.sizes.insert(reef, size);
        self.leaf(MapKind::File, reef, git, id)
    }

    fn symlink(&mut self, reef: ObjectId, git: gix::ObjectId) -> Result<()> {
        let bytes = self.bytes(reef)?;
        let Ok(Object::Symlink(target)) = decode(&bytes) else {
            return Err(differs(format_args!("symlink {git} is not a symlink")));
        };
        let id = reef_objects::git::blob_id(git_hash(self.source.hash), target).map_err(differs)?;
        if id != git.as_bytes() {
            return Err(differs(format_args!("symlink {git} holds another target")));
        }
        self.leaf(MapKind::Symlink, reef, git, id)
    }

    fn leaf(
        &mut self,
        kind: MapKind,
        reef: ObjectId,
        git: gix::ObjectId,
        id: Vec<u8>,
    ) -> Result<()> {
        self.computed.insert((kind, reef), id);
        self.paired(kind, reef, git, true).map(drop)
    }

    /// Whether `git_map` pairs `git` with `reef`, which it must do exactly when `pair`.
    fn paired(
        &self,
        kind: MapKind,
        reef: ObjectId,
        git: gix::ObjectId,
        pair: bool,
    ) -> Result<bool> {
        let paired = self.cache.git_map().to_reef(kind, git.as_bytes())?;
        match (paired, pair) {
            (Some(found), true) if found == reef => Ok(true),
            (None, false) => Ok(false),
            _ => Err(differs(format_args!(
                "git object {git} is paired where it must not be, or not paired where it must"
            ))),
        }
    }
}

/// Compares the workspace map written into staging with the directories the source's
/// workspaces have. Its paths are relative, and the swap keeps its depth.
fn check_workspaces(plan: &Plan, staging: &Path) -> Result<()> {
    let map =
        ReefWorkspaceStore::load(&staging.join("workspace_store")).map_err(MigrateError::load)?;
    for (name, path) in &plan.workspaces {
        let wanted = std::fs::canonicalize(path).map_err(io_at(path))?;
        let found = map.get_workspace_path(name)?;
        if found.and_then(|found| std::fs::canonicalize(found).ok()) != Some(wanted) {
            return Err(differs(format_args!(
                "workspace `{}` is not recorded at {}",
                name.as_str(),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Opens the staging repository afresh and compares it with the source.
pub(super) async fn read_back(
    source: &Source,
    plan: &Plan,
    objects: &Map,
    rewritten: &Rewritten,
    staging: &Path,
    settings: &UserSettings,
    watch: &mut Watch<'_>,
) -> Result<Unresolved> {
    let factories = store_factories(Arc::new(NoSources));
    let loader = RepoLoader::init_from_file_system(settings, staging, &factories)
        .map_err(MigrateError::load)?;
    let backend = loader
        .store()
        .backend_impl::<ReefBackend>()
        .ok_or_else(|| differs("its backend is not Reef's"))?;
    let mut reader = Reader {
        source,
        cache: Arc::clone(backend.cache()),
        predecessors: plan
            .commits
            .iter()
            .map(|(id, kept)| (*id, kept.as_slice()))
            .collect(),
        entered: HashSet::new(),
        computed: HashMap::new(),
        sizes: HashMap::new(),
        unresolved: Unresolved::default(),
    };

    let mut commits = HashMap::from([(ObjectId::ROOT_COMMIT, gix::ObjectId::null(source.hash))]);
    for ((kind, git), done) in objects {
        if *kind == MapKind::Commit {
            commits.insert(done.reef, *git);
        }
    }
    // Each commit id of the staging repository, as the source spells it.
    let back = |id: &CommitId| {
        ObjectId::from_bytes(id.as_bytes())
            .ok()
            .and_then(|id| commits.get(&id))
            .map(|git| CommitId::from_bytes(git.as_bytes()))
            .ok_or_else(|| differs(format_args!("commit {} came from no commit", id.hex())))
    };
    let old_ops: HashMap<_, _> = rewritten.iter().map(|(old, new)| (new, old)).collect();

    let heads: HashSet<_> = loader
        .op_heads_store()
        .get_op_heads()
        .await?
        .into_iter()
        .collect();
    let wanted: HashSet<_> = source
        .op_heads
        .iter()
        .map(|old| rewritten[old].clone())
        .collect();
    if heads != wanted {
        return Err(differs("its operation heads are not the rewritten heads"));
    }

    check_workspaces(plan, staging)?;

    watch.start(Step::ReadBack, plan.operations.len() + plan.objects())?;
    for (old, operation) in &plan.operations {
        let at = || differs(format_args!("operation {:.12} is another", old.hex()));
        let staged = loader.op_store().read_operation(&rewritten[old]).await?;
        let parents: Option<Vec<_>> = staged
            .parents
            .iter()
            .map(|parent| old_ops.get(parent).map(|old| (*old).clone()))
            .collect();
        if staged.metadata != operation.metadata
            || parents.as_ref() != Some(&operation.parents)
            || map_predecessors(&staged, &back)? != operation.commit_predecessors
        {
            return Err(at());
        }
        let mut expected = source.op_store.read_view(&operation.view_id).await?;
        expected.git_refs.clear();
        expected.git_heads.clear();
        expected.remote_views.remove(REMOTE_NAME_FOR_LOCAL_GIT_REPO);
        let view = loader.op_store().read_view(&staged.view_id).await?;
        if map_view(&view, &back)? != expected {
            return Err(at());
        }
        let predecessors = staged
            .commit_predecessors
            .iter()
            .flatten()
            .flat_map(|(new, old)| std::iter::once(new).chain(old));
        for id in view_commits(&view).chain(predecessors) {
            let git = git_id(back(id)?.as_bytes())?;
            if !git.is_null() {
                let reef = ObjectId::from_bytes(id.as_bytes()).map_err(differs)?;
                reader.walk((MapKind::Commit, reef, git), watch).await?;
            }
        }
        watch.tick(0)?;
    }
    // What no view reaches: the trees only a working copy names.
    for ((kind, git), done) in objects {
        reader.walk((*kind, done.reef, *git), watch).await?;
    }

    // jj builds the index from what the operations name.
    for id in &heads {
        let operation = loader.load_operation(id).await?;
        loader
            .load_at(&operation)
            .await
            .map_err(MigrateError::load)?;
    }
    Ok(reader.unresolved)
}
