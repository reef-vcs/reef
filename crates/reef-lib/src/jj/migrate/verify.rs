//! The read-back: the staging repository, opened afresh, compared with the source. Every
//! object is read through its own references, side by side with the git object it came
//! from, and git's id is recomputed from what was read. What a commit's predecessors and a
//! working copy's trees must be is asked of the source again, not of the plan.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{Backend as _, ChangeId, CommitId};
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OpStore as _;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::{RepoLoader, StoreFactories};
use jj_lib::settings::UserSettings;
use jj_lib::workspace_store::WorkspaceStore as _;
use reef_objects::git::{BlobHasher, GitEntry, commit_id, tree_id};
use reef_objects::{EntryValue, GitMode, Object, ObjectId, decode};
use reef_pack::{Converted, MapKind, MigrationRecord, ObjectCache};

use super::convert::{Map, git_hash};
use super::operations::{Rewritten, map_predecessors, map_view};
use super::plan::{Plan, git_id, is_reefs_own, tree_state_trees, view_commits, workspaces};
use super::source::{RawEntry, Source, parse_tree};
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
    record: MigrationRecord,
    /// The commits and trees read, each of which has its row in the record.
    recorded: HashSet<(MapKind, gix::ObjectId)>,
    /// The commits git has whole: with all their ancestors.
    whole: HashSet<gix::ObjectId>,
    /// The change id each commit that is being read must have.
    change_ids: HashMap<gix::ObjectId, ChangeId>,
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

/// The type git gives a tree entry of the raw mode `mode`, as jj's reader takes it: of a
/// mode longer than six digits only the low sixteen bits count, and `040000` spelled with its
/// zero reads as `140000`.
fn raw_kind(mode: &[u8]) -> EntryKind {
    let value = mode.iter().fold(0u16, |value, digit| {
        (value << 3) | u16::from(digit.wrapping_sub(b'0') & 7)
    });
    match value & 0o170_000 {
        0o100_000 if value & 0o100 != 0 => EntryKind::BlobExecutable,
        0o100_000 => EntryKind::Blob,
        0o120_000 => EntryKind::Link,
        0o040_000 | 0o140_000 => EntryKind::Tree,
        _ => EntryKind::Commit,
    }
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

    /// The Reef object the record says the commit or tree `git` became.
    fn converted(&self, kind: MapKind, git: gix::ObjectId) -> Result<ObjectId> {
        let row = self.record.get(kind, git.as_bytes())?;
        row.map(|row| row.reef_id)
            .ok_or_else(|| differs(format_args!("git object {git} was not converted")))
    }

    /// The git id a staged commit's own origin hashes to.
    fn origin_id(&self, reef: ObjectId) -> Result<gix::ObjectId> {
        if reef == ObjectId::ROOT_COMMIT {
            return Ok(gix::ObjectId::null(self.source.hash));
        }
        let bytes = self.bytes(reef)?;
        let Ok(Object::Commit(stored)) = decode(&bytes) else {
            return Err(differs(format_args!("{} is not a commit", reef.hex())));
        };
        let id = commit_id(git_hash(self.source.hash), stored.git_origin).map_err(differs)?;
        git_id(&id)
    }

    /// Whether git has the commit `id` and all its ancestors.
    fn whole(&mut self, id: gix::ObjectId) -> Result<bool> {
        let mut stack = vec![id];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id.is_null() || self.whole.contains(&id) || !seen.insert(id) {
                continue;
            }
            let data = match self.source.read(id, Kind::Commit, String::new) {
                Err(MigrateError::Missing { .. }) => return Ok(false),
                data => data?,
            };
            let commit = gix::objs::CommitRef::from_bytes(&data, self.source.hash)
                .map_err(|_| differs(format_args!("git object {id} is not a commit")))?;
            stack.extend(commit.parents());
        }
        self.whole.extend(seen);
        Ok(true)
    }

    /// Whether the commit `from` names `to` through parents and predecessors, so that `to`
    /// cannot keep `from` without a cycle.
    async fn reaches(&mut self, from: gix::ObjectId, to: gix::ObjectId) -> Result<bool> {
        let mut stack = vec![from];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id == to {
                return Ok(true);
            }
            if id.is_null() || !seen.insert(id) || !self.whole(id)? {
                continue;
            }
            let id = CommitId::from_bytes(id.as_bytes());
            let commit = self.source.backend.read_commit(&id).await?;
            for id in commit.parents.iter().chain(&commit.predecessors) {
                stack.push(git_id(id.as_bytes())?);
            }
        }
        Ok(false)
    }

    /// Reads what no view reaches: the trees only a working copy names.
    async fn walk_working_copies(
        &mut self,
        workspaces: &[(WorkspaceNameBuf, PathBuf)],
        watch: &mut Watch<'_>,
    ) -> Result<()> {
        for (name, path) in workspaces {
            for tree in tree_state_trees(self.source, name, path)? {
                let reef = self.converted(MapKind::Tree, tree)?;
                self.walk((MapKind::Tree, reef, tree), watch).await?;
            }
        }
        Ok(())
    }

    /// The record holds a row for each commit and tree read, and no other.
    fn check_record_count(&self) -> Result<()> {
        let rows = self.record.count()?;
        if rows != self.recorded.len() as u64 {
            return Err(differs(format_args!(
                "the record has {rows} rows for {} commits and trees",
                self.recorded.len()
            )));
        }
        Ok(())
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
            || staged.secure_sig != source.secure_sig
        {
            return Err(differs(format_args!("commit {git} says something else")));
        }
        let trees: Vec<_> = source.root_tree.iter().collect();
        if stored.parents.len() != source.parents.len() || stored.trees.len() != trees.len() {
            return Err(differs(format_args!("commit {git} has other references")));
        }
        self.change_ids.insert(git, source.change_id);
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
        self.enter_predecessors(git, &stored.predecessors, &source.predecessors, stack)
            .await?;
        for (reef, git) in stored.trees.iter().zip(trees) {
            stack.push(Frame::Enter((
                MapKind::Tree,
                *reef,
                git_id(git.as_bytes())?,
            )));
        }
        Ok(())
    }

    /// Compares the predecessors `staged` with those the source gives the commit `git`: all
    /// of them in order, but for one git does not have whole, or one that would close a cycle.
    async fn enter_predecessors(
        &mut self,
        git: gix::ObjectId,
        staged: &[ObjectId],
        source: &[CommitId],
        stack: &mut Vec<Frame>,
    ) -> Result<()> {
        let mut kept = Vec::with_capacity(staged.len());
        for reef in staged {
            kept.push((self.origin_id(*reef)?, *reef));
        }
        let mut kept = kept.into_iter().peekable();
        for old in source {
            let old = git_id(old.as_bytes())?;
            if let Some((_, reef)) = kept.next_if(|(found, _)| *found == old) {
                if !old.is_null() {
                    stack.push(Frame::Enter((MapKind::Commit, reef, old)));
                }
            } else if !old.is_null() && self.whole(old)? {
                if !self.reaches(old, git).await? {
                    return Err(differs(format_args!("commit {git} lost a predecessor")));
                }
                // Left out to break a cycle, and converted all the same.
                let reef = self.converted(MapKind::Commit, old)?;
                stack.push(Frame::Enter((MapKind::Commit, reef, old)));
            }
        }
        if kept.next().is_some() {
            return Err(differs(format_args!("commit {git} gained a predecessor")));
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
        let change_id = self
            .change_ids
            .remove(&git)
            .ok_or_else(|| differs(format_args!("commit {git} was not entered")))?;
        let pair = if let [tree] = stored.trees.as_slice() {
            commit_matches_origin(
                stored.git_origin,
                self.source.hash,
                &commit,
                &change_id,
                &parents,
                &self.computed[&(MapKind::Tree, *tree)],
            )
        } else {
            // Git's tree for a conflict is jj's own, which is not converted.
            let tree = origin.tree();
            let git_map = self.cache.git_map();
            if git_map.to_reef(MapKind::Tree, tree.as_bytes())?.is_none() {
                self.unresolved.trees.insert(tree);
            }
            false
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
        // The converter read the tree with the same parser, so an entry it skips would be
        // missing on both sides: every byte must be some entry's.
        let id_len = self.source.hash.len_in_bytes();
        let entry_len = |entry: &RawEntry<'_>| entry.mode.len() + entry.name.len() + id_len + 2;
        if raw.iter().map(entry_len).sum::<usize>() != data.len() {
            return Err(differs(format_args!("tree {git} is not read whole")));
        }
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
            let kind = raw_kind(raw.mode);
            let child = match (&entry.value, kind) {
                (EntryValue::Tree(id), EntryKind::Tree) => (MapKind::Tree, *id),
                (EntryValue::Symlink(id), EntryKind::Link) => (MapKind::Symlink, *id),
                (
                    EntryValue::File { id, executable, .. },
                    EntryKind::Blob | EntryKind::BlobExecutable,
                ) if *executable == (kind == EntryKind::BlobExecutable) => (MapKind::File, *id),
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
        // The backend takes the sizes in new trees from here.
        if self.cache.file_size(&reef)? != Some(size) {
            return Err(differs(format_args!(
                "file {git} has another size recorded"
            )));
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
        &mut self,
        kind: MapKind,
        reef: ObjectId,
        git: gix::ObjectId,
        pair: bool,
    ) -> Result<bool> {
        if matches!(kind, MapKind::Commit | MapKind::Tree) {
            let wanted = Converted {
                kind,
                git_id: git.as_bytes().to_vec(),
                reef_id: reef,
                checked: pair,
            };
            if self.record.get(kind, git.as_bytes())? != Some(wanted) {
                return Err(differs(format_args!(
                    "the record of git object {git} is another"
                )));
            }
            self.recorded.insert((kind, git));
        }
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

/// The user's workspaces that the source's head views name, with their directories, each of
/// which the workspace map written into staging must give. The map's paths are relative, and
/// the swap keeps its depth.
async fn check_workspaces(
    source: &Source,
    staging: &Path,
) -> Result<Vec<(WorkspaceNameBuf, PathBuf)>> {
    let mut names = BTreeSet::new();
    for head in &source.op_heads {
        let operation = source.op_store.read_operation(head).await?;
        let view = source.op_store.read_view(&operation.view_id).await?;
        let users = view.wc_commit_ids.keys();
        names.extend(users.filter(|name| !is_reefs_own(name.as_str())).cloned());
    }
    let wanted = workspaces(&source.layout.repo_path, &source.jj, &source.root, names)?;
    let map =
        ReefWorkspaceStore::load(&staging.join("workspace_store")).map_err(MigrateError::load)?;
    for (name, path) in &wanted {
        let real = std::fs::canonicalize(path).map_err(io_at(path))?;
        let found = map.get_workspace_path(name)?;
        if found.and_then(|found| std::fs::canonicalize(found).ok()) != Some(real) {
            return Err(differs(format_args!(
                "workspace `{}` is not recorded at {}",
                name.as_str(),
                path.display()
            )));
        }
    }
    Ok(wanted)
}

/// The factories staging is read back with: its databases are not mapped.
fn staging_factories() -> StoreFactories {
    let mut factories = store_factories(Arc::new(NoSources));
    factories.add_backend(
        ReefBackend::NAME,
        Box::new(|_settings, store_path| Ok(Box::new(ReefBackend::load_unshared(store_path)?))),
    );
    factories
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
    let factories = staging_factories();
    let loader = RepoLoader::init_from_file_system(settings, staging, &factories)
        .map_err(MigrateError::load)?;
    let backend = loader
        .store()
        .backend_impl::<ReefBackend>()
        .ok_or_else(|| differs("its backend is not Reef's"))?;
    let mut reader = Reader {
        source,
        cache: Arc::clone(backend.cache()),
        record: MigrationRecord::open(&staging.join("store/reef"))?,
        recorded: HashSet::new(),
        whole: HashSet::new(),
        change_ids: HashMap::new(),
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

    let workspaces = check_workspaces(source, staging).await?;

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
    reader.walk_working_copies(&workspaces, watch).await?;
    reader.check_record_count()?;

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
