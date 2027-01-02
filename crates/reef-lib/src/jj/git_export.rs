//! git's bytes and id of a commit and its trees on a Reef-backend repository (R4.16, ADR
//! 0131): one git id for each commit, the same on every machine.
//!
//! A commit that came from git goes out as the bytes in its `git_origin`, or not at all. A
//! commit Reef wrote goes out as the bytes jj's git backend writes for it. Both depend on the
//! commit and on the repository's one git hash, which its store records. The bytes are for
//! ever: a change to them gives every commit Reef wrote a new id on every git host.
//!
//! `git_exports`, where [`Exporter`] remembers ids, is a cache. Deleting it changes no id.
//! The landing gate neither reads nor writes it: what the gate works out it keeps in memory
//! while the store is open. A restart empties it, and so does a garbage collection, which
//! opens the store again.

mod dir;
mod pack;
mod walk;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gix::bstr::ByteSlice as _;
use jj_lib::backend::{BackendError, ChangeId, CommitId, TreeId};
use jj_lib::git_backend::extract_change_id_from_commit;
use jj_lib::index::IndexError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_objects::git::{
    GitEntry, GitHash, TreeError, commit_id, origin_tree, tree_body as git_tree_body, tree_body_id,
};
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Person, decode};
use reef_pack::{CacheError, MapKind};

pub use self::dir::{
    DirExport, ExportDirError, ExportProgress, ExportRequest, ExportStep, LeftOut, Selection, Why,
    export_to_dir, find_originals, git_pushes, select_branches,
};
pub use self::walk::{Exported, GitObjectSink};
pub use super::git_check::OriginField;
use super::git_check::{EMPTY_STRING_PLACEHOLDER, gix_hash, origin_difference, other};
use super::git_tree::{file_id_of, symlink_id_of};
use super::reef_backend::ReefBackend;
use super::repo::CommitIdHex;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// The latest time zone git reads: 99 hours and 59 minutes, either side of UTC.
const MAX_ZONE_MINUTES: u32 = 99 * 60 + 59;

/// How many entries each map of [`GateMemory`] holds at most. A full one starts over, so
/// both stay under 55 MB for a repository.
const MAX_REMEMBERED: usize = 250_000;

/// How many computed ids are saved at a time: one transaction holds the index's write lock,
/// which other processes wait for.
const SAVE_EVERY: usize = 20_000;

/// What the landing gate worked out from objects' own bytes, kept on the backend while the
/// store is open: a restart empties it, and so does a garbage collection, which opens the
/// store again. An object never changes under its id, so no entry goes stale, and none is
/// read from disk.
#[derive(Debug, Default)]
pub(super) struct GateMemory {
    /// git's ids of trees and commits.
    ids: Mutex<Bounded<ObjectId, gix::ObjectId>>,
    /// Trees with no entry git cannot hold anywhere under them. The repository has one git
    /// hash, so a submodule found good stays good and the tree id is the whole key.
    clean: Mutex<Bounded<ObjectId, ()>>,
}

impl GateMemory {
    fn id(&self, object: ObjectId) -> Option<gix::ObjectId> {
        locked(&self.ids).0.get(&object).copied()
    }

    fn is_clean(&self, tree: ObjectId) -> bool {
        locked(&self.clean).0.contains_key(&tree)
    }
}

/// A map of at most [`MAX_REMEMBERED`] entries.
#[derive(Debug)]
struct Bounded<K, V>(HashMap<K, V>);

impl<K, V> Default for Bounded<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + Hash, V> Bounded<K, V> {
    /// Adds `entries`, the ones most wanted again last: those are kept when not all fit.
    fn add(&mut self, entries: Vec<(K, V)>) {
        if self.0.len() + entries.len() > MAX_REMEMBERED {
            self.0.clear();
        }
        let over = entries.len().saturating_sub(MAX_REMEMBERED);
        self.0.extend(entries.into_iter().skip(over));
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whose name, email or time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// The author.
    Author,
    /// The committer.
    Committer,
}

impl fmt::Display for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Who::Author => "author",
            Who::Committer => "committer",
        })
    }
}

/// What git cannot hold in an author or committer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonFault {
    /// `<`, `>`, a newline or a NUL in the name or email.
    Character(char),
    /// A time before 1970.
    BeforeEpoch,
    /// A time zone over 99:59.
    Zone,
}

impl fmt::Display for PersonFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PersonFault::Character(found) => write!(f, "name or email has {found:?} in it"),
            PersonFault::BeforeEpoch => f.write_str("time is before 1970"),
            PersonFault::Zone => f.write_str("time zone is over 99:59"),
        }
    }
}

/// What git reads a tree entry's name as, when it refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameFault {
    /// `.git`, on some file system git protects.
    DotGit,
    /// `.gitmodules`, on an entry that is not a regular file.
    GitModules,
    /// `.gitattributes`, on a directory or a submodule.
    GitAttributes,
}

impl fmt::Display for NameFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NameFault::DotGit => "is a name git reads as `.git`",
            NameFault::GitModules => "is not a regular file, and git reads it as `.gitmodules`",
            NameFault::GitAttributes => {
                "is a directory or a submodule, and git reads it as `.gitattributes`"
            }
        })
    }
}

/// How git names `hash` to a person.
fn hash_name(hash: GitHash) -> &'static str {
    match hash {
        GitHash::Sha1 => "SHA-1",
        GitHash::Sha256 => "SHA-256",
    }
}

/// Why git cannot hold a commit or a tree. What to do about it depends on who asks.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotExportable {
    /// The commit has conflicts.
    #[error("it has conflicts")]
    Conflicted,
    /// The commit names a git commit as its origin and does not say what that one says.
    #[error("it says it is git commit {git_id} and differs from it in its {field}")]
    OriginDiffers {
        /// The git commit it says it is.
        git_id: gix::ObjectId,
        /// The first thing that differs.
        field: OriginField,
    },
    /// git cannot hold the author or the committer.
    #[error("its {who} {why}")]
    Person {
        /// Which of the two.
        who: Who,
        /// What is wrong with it.
        why: PersonFault,
    },
    /// The description has a NUL.
    #[error("its description has a NUL byte")]
    NulInMessage,
    /// The commit's origin is from a git repository of the other hash.
    #[error("it is a git commit of another hash, and this repository's git ids are {}", hash_name(*.repository))]
    OtherHash {
        /// The repository's.
        repository: GitHash,
    },
    /// git refuses a tree entry's name.
    #[error("{path:?} {why}")]
    Name {
        /// The path, from the root of the tree that was asked about.
        path: String,
        /// What git reads it as.
        why: NameFault,
        /// Whether the entry is a submodule, which a workspace cannot rename or remove.
        submodule: bool,
    },
    /// A submodule's id is not a commit id of the repository's git hash.
    #[error("the submodule {path:?} names no commit of this repository's git hash")]
    SubmoduleHash {
        /// The path, from the root of the tree that was asked about.
        path: String,
    },
    /// The commit's origin names a tree that git would not give its files, and no git
    /// repository at hand holds that tree as the commit's files say.
    #[error(
        "it says it is git commit {git_id}, whose tree its files do not give at {paths:?}: git \
         stored a tree there in an order or with a mode Reef cannot write, which only the git \
         repository this was migrated from still holds, or the commit is not what it says"
    )]
    TreeDiffers {
        /// The git commit it says it is.
        git_id: gix::ObjectId,
        /// The directory that differs, `.` for the root. Where it cannot be told which,
        /// the directories the commit changes, of which one does.
        paths: Vec<String>,
    },
    /// git's encoding or hash failed.
    #[error("git cannot encode it: {0}")]
    Git(#[from] TreeError),
}

impl NotExportable {
    /// The same refusal with its path under the directory `dir`, which is empty or ends in `/`.
    fn under(mut self, dir: &str) -> Self {
        if let NotExportable::Name { path, .. } | NotExportable::SubmoduleHash { path } = &mut self
        {
            path.insert_str(0, dir);
        }
        self
    }
}

/// Why a git id could not be computed, or why a commit has none.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExportError {
    /// git cannot hold the commit.
    #[error("commit {commit} cannot be written to git: {why}")]
    Refused {
        /// The commit git cannot hold: the one asked about, or an ancestor of it.
        commit: CommitIdHex,
        /// Why.
        why: NotExportable,
    },
    /// The store failed.
    #[error("read the repository")]
    Backend(#[from] BackendError),
    /// The object index failed.
    #[error("read the object index")]
    Cache(#[from] CacheError),
    /// jj's index failed.
    #[error("read the index")]
    Index(#[from] IndexError),
    /// What was written to did not take an object.
    #[error("write a git object")]
    Write(#[from] std::io::Error),
}

/// A hash collision, or an id of no git hash's length.
impl From<TreeError> for ExportError {
    fn from(error: TreeError) -> Self {
        ExportError::Backend(other(error))
    }
}

impl Classify for ExportError {
    fn kind(&self) -> ErrorKind {
        match self {
            ExportError::Refused { .. } => ErrorKind::Conflict,
            other => classify_by_source(other),
        }
    }
}

/// The git bytes of `commit` under `hash`: the body of the git commit object, without git's
/// `commit <len>` header. `parents` and `tree` are git's ids of its own parents, the root
/// commit left out, and of its tree.
///
/// A commit with an origin keeps it only when the origin says what the commit says: the same
/// tree, parents, author, committer, message and signature. The change id is not compared,
/// since only the machine that migrated knows what jj recorded.
pub fn commit_body<'a>(
    hash: GitHash,
    commit: &Commit<'a>,
    parents: &[gix::ObjectId],
    tree: &gix::ObjectId,
) -> Result<Cow<'a, [u8]>, NotExportable> {
    if commit.trees.len() != 1 {
        return Err(NotExportable::Conflicted);
    }
    if commit.git_origin.is_empty() {
        check_fields(commit)?;
        return Ok(Cow::Owned(fields_body(commit, parents, tree)));
    }
    if origin_hash(commit).is_some_and(|origin| origin != hash) {
        return Err(NotExportable::OtherHash { repository: hash });
    }
    match differing_field(hash, commit, parents, tree) {
        None => Ok(Cow::Borrowed(commit.git_origin)),
        Some(field) => Err(NotExportable::OriginDiffers {
            git_id: object_id(&commit_id(hash, commit.git_origin)?)?,
            field,
        }),
    }
}

/// The git bytes of a tree under `hash`, each entry with git's id of what it holds.
pub fn tree_body(
    hash: GitHash,
    entries: &[(Entry<'_>, gix::ObjectId)],
) -> Result<Vec<u8>, TreeError> {
    let entries: Vec<GitEntry<'_>> = entries
        .iter()
        .map(|(entry, id)| GitEntry {
            name: entry.name.as_bytes(),
            mode: entry.mode_bytes(),
            id: id.as_bytes(),
        })
        .collect();
    git_tree_body(hash, &entries)
}

/// Computes git's ids of one repository's commits, and remembers them. It reads objects from
/// the cache, and through the source on a lazy clone.
pub struct Exporter<'a> {
    repo: &'a ReadonlyRepo,
    backend: &'a ReefBackend,
    hash: GitHash,
    /// Whether this is the landing gate's, which remembers in [`GateMemory`] and not in
    /// `git_exports`.
    gate: bool,
    known: HashMap<(MapKind, ObjectId), gix::ObjectId>,
    /// What was computed and is not saved yet.
    computed: Vec<(MapKind, ObjectId, gix::ObjectId)>,
    /// Set once a save failed, after which nothing more is saved.
    unsaved: bool,
    /// Git repositories that may still hold an old tree this rule cannot write.
    originals: Vec<gix::Repository>,
    /// Reef trees checked against the git tree of that id ([`walk`]).
    verified: HashSet<(ObjectId, gix::ObjectId)>,
    /// Commits [`Exporter::write`] asks the landing gate's questions of, whatever their
    /// origin says: those that have not landed.
    unlanded: HashSet<CommitId>,
}

impl fmt::Debug for Exporter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exporter")
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}

impl<'a> Exporter<'a> {
    /// An exporter of `repo`'s commits as git objects of the hash its store records. `None`
    /// for a git-backed repository, whose commits are git's own.
    pub fn new(repo: &'a ReadonlyRepo) -> Option<Self> {
        let backend = repo.store().backend_impl::<ReefBackend>()?;
        Some(Self {
            repo,
            backend,
            hash: backend.git_hash(),
            gate: false,
            known: HashMap::new(),
            computed: Vec::new(),
            unsaved: false,
            originals: Vec::new(),
            verified: HashSet::new(),
            unlanded: HashSet::new(),
        })
    }

    /// Has [`Exporter::write`] refuse a commit of `unlanded` for what the landing gate
    /// refuses in a commit's names, paths and fields. History that came from git otherwise
    /// goes out as it is, and work that has not landed is no history ([ADR 0131]).
    ///
    /// [ADR 0131]: https://github.com/reef-vcs/reef/blob/main/docs/adr/0131-one-git-id-for-each-commit.md
    pub(crate) fn hold_to_the_gate(&mut self, unlanded: HashSet<CommitId>) {
        self.unlanded = unlanded;
    }

    /// git's id of `commit`. A parent with an origin has the id of that origin; a parent Reef
    /// wrote has its id by the same rule, worked out first, back to the nearest one known.
    pub async fn id(&mut self, commit: &CommitId) -> Result<gix::ObjectId, ExportError> {
        let found = self.commit(reef_id(commit.as_bytes())?).await;
        // Also after a refusal: what was computed on the way is right.
        self.save();
        found
    }

    /// The commits of ours whose git bytes are `body`, with the tree `tree` and the parents
    /// `parents`: what a fetch asks before it makes a new commit. Several are found when
    /// commits differ only in what git does not hold, such as milliseconds, or for a commit
    /// with an origin its change id.
    ///
    /// The first is the commit this machine paired with the body's id, when there is one.
    /// Any other may be one a peer wrote to look the same, with a change id of its
    /// choosing: a caller takes the one the bookmark points to, else one the destination
    /// reaches, else the first.
    pub async fn recognize(
        &mut self,
        body: &[u8],
        tree: &TreeId,
        parents: &[CommitId],
    ) -> Result<Vec<CommitId>, ExportError> {
        let git = object_id(&commit_id(self.hash, body)?)?;
        let tree = reef_id(tree.as_bytes())?;
        let parents = parents
            .iter()
            .map(|id| reef_id(id.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let parents = without_root(&parents);

        // Claims of a commit not yet flushed are not visible. Neither a claim nor a change id
        // is believed: each candidate's own bytes are computed below.
        let cache = self.backend.cache();
        cache.flush()?;
        let paired = cache.git_map().to_reef(MapKind::Commit, git.as_bytes())?;
        let mut candidates: Vec<ObjectId> = paired.into_iter().collect();
        candidates.extend(cache.git_map().claims(MapKind::Commit, git.as_bytes())?);
        if let Ok(parsed) = gix::objs::CommitRef::from_bytes(body, gix_hash(self.hash))
            && let Some(change) = extract_change_id_from_commit(&parsed)
            && let Some(targets) = self.repo.resolve_change_id(&change).await?
        {
            for (id, _) in targets.targets {
                candidates.push(reef_id(id.as_bytes())?);
            }
        }

        // The candidates on that tree and those parents. Most new commits have none, and
        // then no id is worked out.
        let mut seen = HashSet::new();
        let mut likely = Vec::new();
        for id in candidates {
            if !seen.insert(id) {
                continue;
            }
            let Some(bytes) = self.backend.cache().get(&id)? else {
                continue;
            };
            if let Ok(Object::Commit(commit)) = decode(&bytes)
                && commit.trees == [tree]
                && without_root(&commit.parents) == parents
            {
                likely.push((id, bytes));
            }
        }
        if likely.is_empty() {
            return Ok(Vec::new());
        }
        let mut parent_ids = Vec::with_capacity(parents.len());
        for parent in &parents {
            match self.commit(*parent).await {
                Ok(id) => parent_ids.push(id),
                Err(ExportError::Refused { .. }) => return Ok(Vec::new()),
                Err(error) => return Err(error),
            }
        }
        let tree_id = self.tree(tree).await?;

        let mut found = Vec::new();
        for (id, bytes) in likely {
            let commit = as_commit(id, &bytes)?;
            // From the candidate itself, whatever a row says of it.
            if commit_body(self.hash, &commit, &parent_ids, &tree_id).is_ok_and(|own| *own == *body)
            {
                found.push(CommitId::from_bytes(id.as_bytes()));
            }
        }
        self.save();
        Ok(found)
    }

    /// git's id of the commit `want`, without recursion: histories are long.
    async fn commit(&mut self, want: ObjectId) -> Result<gix::ObjectId, ExportError> {
        let mut pending = vec![want];
        while let Some(&id) = pending.last() {
            if self.recalled(MapKind::Commit, id)?.is_some() {
                pending.pop();
                continue;
            }
            let bytes = self.backend.object(id, "commit").await?;
            let commit = as_commit(id, &bytes)?;
            let [tree] = commit.trees.as_slice() else {
                return Err(refused(id, NotExportable::Conflicted));
            };
            let waiting = pending.len();
            let mut parents = Vec::new();
            for parent in without_root(&commit.parents) {
                match self.parent(parent).await? {
                    Some(git) => parents.push(git),
                    None => pending.push(parent),
                }
            }
            if pending.len() > waiting {
                continue;
            }
            // What the gate asked of this commit when it landed, asked again of one that
            // has not: history goes out as it is.
            if !self.gate && commit.git_origin.is_empty() {
                check_brought(self.backend, id, *tree, &commit.parents).await?;
            }
            let tree = self.tree(*tree).await?;
            let body =
                commit_body(self.hash, &commit, &parents, &tree).map_err(|why| refused(id, why))?;
            let git = object_id(&commit_id(self.hash, &body)?)?;
            self.remember(MapKind::Commit, id, git);
            pending.pop();
        }
        self.known(MapKind::Commit, want)
    }

    /// git's id of a parent, when it is known without working out its own parents': that of
    /// its origin, or one computed before.
    async fn parent(&mut self, id: ObjectId) -> Result<Option<gix::ObjectId>, ExportError> {
        if let Some(git) = self.recalled(MapKind::Commit, id)? {
            return Ok(Some(git));
        }
        let bytes = self.backend.object(id, "commit").await?;
        let commit = as_commit(id, &bytes)?;
        if commit.git_origin.is_empty() {
            return Ok(None);
        }
        let git = object_id(&commit_id(self.hash, commit.git_origin)?)?;
        if origin_hash(&commit).is_some_and(|hash| hash != self.hash) {
            return Err(refused(
                id,
                NotExportable::OtherHash {
                    repository: self.hash,
                },
            ));
        }
        Ok(Some(git))
    }

    /// git's id of the tree `root`, whatever is in it: [`check_brought`] says what may not
    /// land.
    async fn tree(&mut self, root: ObjectId) -> Result<gix::ObjectId, ExportError> {
        let mut pending = vec![root];
        while let Some(&id) = pending.last() {
            if self.recalled(MapKind::Tree, id)?.is_some() {
                pending.pop();
                continue;
            }
            let bytes = tree_bytes(self.backend, id).await?;
            let entries = entries(id, bytes.as_deref())?;
            let waiting = pending.len();
            for entry in &entries {
                if let EntryValue::Tree(below) = entry.value
                    && self.recalled(MapKind::Tree, below)?.is_none()
                {
                    pending.push(below);
                }
            }
            if pending.len() > waiting {
                continue;
            }
            let mut named = Vec::with_capacity(entries.len());
            for entry in entries {
                let git = match entry.value {
                    EntryValue::Tree(below) => self.known(MapKind::Tree, below)?,
                    EntryValue::File { id, .. } => self.leaf(MapKind::File, id).await?,
                    EntryValue::Symlink(id) => self.leaf(MapKind::Symlink, id).await?,
                    EntryValue::GitSubmodule(commit) => object_id(commit)?,
                };
                named.push((entry, git));
            }
            let body = tree_body(self.hash, &named)?;
            let git = object_id(&tree_body_id(self.hash, &body)?)?;
            self.remember(MapKind::Tree, id, git);
            pending.pop();
        }
        self.known(MapKind::Tree, root)
    }

    /// git's id of the file or symlink `id`. `git_map` may answer: each of its file and
    /// symlink rows is a hash this machine took of that object's own content, so it is what
    /// hashing it again gives. Its tree rows are not read, as the migrator records them
    /// without asking whether a git host would accept the names in the tree.
    async fn leaf(&mut self, kind: MapKind, id: ObjectId) -> Result<gix::ObjectId, ExportError> {
        if let Some(git) = self.known.get(&(kind, id)) {
            return Ok(*git);
        }
        let paired = self.backend.cache().git_map().to_git(kind, &id)?;
        if let Some(git) = paired.iter().find(|git| git.len() == self.hash.id_len()) {
            let git = object_id(git)?;
            self.known.insert((kind, id), git);
            return Ok(git);
        }
        if let Some(git) = self.recalled(kind, id)? {
            return Ok(git);
        }
        let git = if kind == MapKind::File {
            file_id_of(self.backend, id, self.hash).await?
        } else {
            symlink_id_of(self.backend, id, self.hash).await?
        };
        let git = git.ok_or_else(|| {
            BackendError::Other(format!("object {} cannot be hashed for git", id.hex()).into())
        })?;
        let git = object_id(&git)?;
        self.remember(kind, id, git);
        Ok(git)
    }

    /// The id of `id` computed before, here or by an earlier run.
    fn recalled(
        &mut self,
        kind: MapKind,
        id: ObjectId,
    ) -> Result<Option<gix::ObjectId>, ExportError> {
        if let Some(git) = self.known.get(&(kind, id)) {
            return Ok(Some(*git));
        }
        let found = if self.gate {
            self.backend.gate().id(id)
        } else {
            let stored = self.backend.cache().exported(kind, &id)?;
            let stored = stored.filter(|git| git.len() == self.hash.id_len());
            stored.map(|git| object_id(&git)).transpose()?
        };
        if let Some(git) = found {
            self.known.insert((kind, id), git);
        }
        Ok(found)
    }

    /// The id of an object the walk has done.
    fn known(&self, kind: MapKind, id: ObjectId) -> Result<gix::ObjectId, ExportError> {
        let found = self.known.get(&(kind, id)).copied();
        found.ok_or_else(|| {
            BackendError::Other(format!("the walk did not reach object {}", id.hex()).into()).into()
        })
    }

    fn remember(&mut self, kind: MapKind, id: ObjectId, git: gix::ObjectId) {
        self.known.insert((kind, id), git);
        self.computed.push((kind, id, git));
        // The gate keeps the last ids of a walk when not all fit, so it adds them at once.
        if !self.gate && self.computed.len() >= SAVE_EVERY {
            self.save();
        }
    }

    /// Saves what was computed: to `git_exports` in one transaction, or for the gate the
    /// trees and commits to [`GateMemory`].
    ///
    /// `git_exports` only saves time, so a save that fails ends nothing: this run then keeps
    /// its ids to itself, and the next computes them again.
    fn save(&mut self) {
        let computed = std::mem::take(&mut self.computed);
        if self.gate {
            let ids = computed
                .into_iter()
                .filter(|(kind, ..)| matches!(kind, MapKind::Tree | MapKind::Commit))
                .map(|(_, id, git)| (id, git))
                .collect();
            locked(&self.backend.gate().ids).add(ids);
        } else if !self.unsaved {
            let rows: Vec<_> = computed
                .into_iter()
                .map(|(kind, id, git)| (kind, id, git.as_bytes().to_vec()))
                .collect();
            if let Err(error) = self.backend.cache().remember_exports(&rows) {
                tracing::warn!(error = %error, "git ids are not being saved");
                self.unsaved = true;
            }
        }
    }
}

/// The landing gate: refuses `commit` of a Reef-backend repository when git cannot hold it,
/// so that landed history can always leave. It reads objects, and no id from `git_exports`.
///
/// Names and submodules cost what the change does ([`check_brought`]). For a commit with an
/// origin it also takes git's id of every tree and file, so the first judgement costs what
/// the number of files in the snapshot costs. Later ones find the trees in [`GateMemory`].
pub(crate) async fn check_landable(
    repo: &ReadonlyRepo,
    commit: &CommitId,
) -> Result<(), ExportError> {
    let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
        return Ok(());
    };
    let id = reef_id(commit.as_bytes())?;
    let bytes = backend.object(id, "commit").await?;
    let found = as_commit(id, &bytes)?;
    let [tree] = found.trees.as_slice() else {
        return Err(refused(id, NotExportable::Conflicted));
    };
    // Of every commit: an origin can match its commit and still hold what no git host takes,
    // since a peer writes both.
    check_fields(&found).map_err(|why| refused(id, why))?;
    check_brought(backend, id, *tree, &found.parents).await?;
    if !found.git_origin.is_empty()
        && let Some(mut exporter) = Exporter::new(repo)
    {
        exporter.gate = true;
        exporter.id(commit).await?;
    }
    Ok(())
}

/// Refuses `commit` for an entry of its tree `root` that it brings in and git cannot hold:
/// one that no parent has, the same, at the same path. What a parent has is history, which
/// the host has or refuses for itself, so no later commit is held to it. A subtree a parent
/// has at its path is skipped whole. It hashes nothing, so a lazy clone downloads no file
/// for it.
async fn check_brought(
    backend: &ReefBackend,
    commit: ObjectId,
    root: ObjectId,
    parents: &[ObjectId],
) -> Result<(), ExportError> {
    let mut before = Vec::new();
    for parent in without_root(parents) {
        let bytes = backend.object(parent, "commit").await?;
        before.extend(as_commit(parent, &bytes)?.trees);
    }
    // Each tree with the parents' trees at its path.
    let mut pending = vec![(root, before, String::new())];
    let mut seen = HashSet::new();
    // The trees walked that no parent has a directory for: every entry under them is asked.
    let mut clean = Vec::new();
    while let Some((id, before, dir)) = pending.pop() {
        if before.contains(&id) || backend.gate().is_clean(id) || !seen.insert((id, before.clone()))
        {
            continue;
        }
        if before.is_empty() {
            clean.push(id);
        }
        let bytes = tree_bytes(backend, id).await?;
        let mut old_bytes = Vec::with_capacity(before.len());
        for tree in before {
            old_bytes.push((tree, tree_bytes(backend, tree).await?));
        }
        let old = old_bytes
            .iter()
            .map(|(tree, bytes)| entries(*tree, bytes.as_deref()))
            .collect::<Result<Vec<_>, _>>()?;
        for entry in entries(id, bytes.as_deref())? {
            // The parents' entries of this name: a tree's entries are in name order.
            let there = old.iter().filter_map(|old| {
                let at = old.binary_search_by(|other| other.name.cmp(entry.name));
                at.ok().map(|at| &old[at].value)
            });
            if there.clone().any(|value| *value == entry.value) {
                continue;
            }
            check_entry(backend.git_hash(), &entry)
                .map_err(|why| refused(commit, why.under(&dir)))?;
            if let EntryValue::Tree(below) = entry.value {
                let before = there
                    .filter_map(|value| match value {
                        EntryValue::Tree(tree) => Some(*tree),
                        _ => None,
                    })
                    .collect();
                pending.push((below, before, format!("{dir}{}/", entry.name)));
            }
        }
    }
    let clean = clean.into_iter().rev().map(|tree| (tree, ())).collect();
    locked(&backend.gate().clean).add(clean);
    Ok(())
}

/// The hash of the git repository a commit's origin is from.
fn origin_hash(commit: &Commit<'_>) -> Option<GitHash> {
    let length = origin_tree(commit.git_origin).ok()?.len();
    [GitHash::Sha1, GitHash::Sha256]
        .into_iter()
        .find(|hash| hash.id_len() == length)
}

/// The first thing `commit`'s origin says otherwise than the commit does.
fn differing_field(
    hash: GitHash,
    commit: &Commit<'_>,
    parents: &[gix::ObjectId],
    tree: &gix::ObjectId,
) -> Option<OriginField> {
    let Ok(origin) = gix::objs::CommitRef::from_bytes(commit.git_origin, gix_hash(hash)) else {
        return Some(OriginField::Headers);
    };
    // A conflict's `tree` is what git shows, so a commit with one tree could otherwise be
    // passed off under the conflict's id.
    if origin.extra_headers().find("jj:trees").is_some() {
        return Some(OriginField::Conflict);
    }
    // The signature in a commit's own field is Reef's, which git's bytes do not carry.
    if !commit.signature.is_empty() {
        return Some(OriginField::Signature);
    }
    origin_difference(
        &origin,
        &commit.author,
        &commit.committer,
        commit.description,
        parents,
        tree.as_bytes(),
    )
}

/// Refuses the names, emails, times and message of `commit` that git cannot hold.
fn check_fields(commit: &Commit<'_>) -> Result<(), NotExportable> {
    for (who, person) in [
        (Who::Author, &commit.author),
        (Who::Committer, &commit.committer),
    ] {
        let why = person
            .name
            .chars()
            .chain(person.email.chars())
            .find(|found| matches!(found, '<' | '>' | '\n' | '\0'))
            .map(PersonFault::Character)
            .or_else(|| (person.millis < 0).then_some(PersonFault::BeforeEpoch))
            .or_else(|| {
                (person.tz_minutes.unsigned_abs() > MAX_ZONE_MINUTES).then_some(PersonFault::Zone)
            });
        if let Some(why) = why {
            return Err(NotExportable::Person { who, why });
        }
    }
    if commit.description.contains('\0') {
        return Err(NotExportable::NulInMessage);
    }
    Ok(())
}

/// The bytes jj 0.47's git backend writes for a commit with these fields, its change-id header
/// on.
fn fields_body(commit: &Commit<'_>, parents: &[gix::ObjectId], tree: &gix::ObjectId) -> Vec<u8> {
    let mut head = format!("tree {tree}\n");
    for parent in parents {
        let _ = writeln!(head, "parent {parent}");
    }
    let _ = writeln!(head, "author {}", person_line(&commit.author));
    let _ = writeln!(head, "committer {}", person_line(&commit.committer));
    let change = ChangeId::new(commit.change_id.to_vec()).reverse_hex();
    let _ = write!(head, "change-id {change}\n\n");
    let mut body = head.into_bytes();
    body.extend_from_slice(commit.description.as_bytes());
    body
}

/// An author or committer as git writes one: whole seconds, rounded down.
fn person_line(person: &Person<'_>) -> String {
    // git has no empty name or email, and jj writes this for one.
    let or_empty = |text: &'_ str| {
        if text.is_empty() {
            EMPTY_STRING_PLACEHOLDER.to_owned()
        } else {
            text.to_owned()
        }
    };
    let sign = if person.tz_minutes < 0 { '-' } else { '+' };
    let zone = person.tz_minutes.unsigned_abs();
    format!(
        "{} <{}> {} {sign}{:02}{:02}",
        or_empty(person.name),
        or_empty(person.email),
        person.millis.div_euclid(1000),
        zone / 60,
        zone % 60,
    )
}

/// Refuses an entry a git host refuses as new: a name it reads as its own, or a submodule
/// that names no commit of `hash`.
pub fn check_entry(hash: GitHash, entry: &Entry<'_>) -> Result<(), NotExportable> {
    check_name(entry)?;
    match entry.value {
        EntryValue::GitSubmodule(target) => check_submodule(hash, entry.name, target),
        _ => Ok(()),
    }
}

/// Refuses a name that git, or a file system it protects, reads as `.git`, and one it reads
/// as `.gitmodules` or `.gitattributes` on an entry that may not carry it: what `git fsck`
/// refuses.
fn check_name(entry: &Entry<'_>) -> Result<(), NotExportable> {
    use gix::validate::path::component::{Error, Mode, Options};
    let file = matches!(entry.value, EntryValue::File { .. });
    let directory = matches!(
        entry.value,
        EntryValue::Tree(_) | EntryValue::GitSubmodule(_)
    );
    // gix-validate asks of `.gitmodules` for a symlink, and git wants a file.
    let mode = (!file).then_some(Mode::Symlink);
    let name = entry.name.as_bytes();
    // NTFS reads `\` as a separator: git looks at the whole name for both file systems, and
    // at each part after a `\` for NTFS.
    let whole = std::iter::once((name, true));
    let parts = name.split(|byte| *byte == b'\\').map(|part| (part, false));
    let why = whole.chain(parts).find_map(|(part, protect_hfs)| {
        let options = Options {
            protect_windows: false,
            protect_hfs,
            protect_ntfs: true,
        };
        match gix::validate::path::component(part.as_bstr(), mode, options) {
            Err(Error::DotGitDir) => Some(NameFault::DotGit),
            Err(Error::SymlinkedGitModules) => Some(NameFault::GitModules),
            _ => None,
        }
    });
    // git asks this of the whole name only.
    let why = why.or_else(|| {
        (directory && reads_as_gitattributes(entry.name)).then_some(NameFault::GitAttributes)
    });
    match why {
        Some(why) => Err(NotExportable::Name {
            path: entry.name.to_owned(),
            why,
            submodule: matches!(entry.value, EntryValue::GitSubmodule(_)),
        }),
        None => Ok(()),
    }
}

/// Whether git reads `name` as `.gitattributes` on HFS+ or NTFS, as its `path.c` does.
/// gix-validate answers this for `.git` and `.gitmodules` only.
fn reads_as_gitattributes(name: &str) -> bool {
    // HFS+ ignores these code points and the case.
    let seen: String = name
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
            )
        })
        .collect();
    if seen.eq_ignore_ascii_case(".gitattributes") {
        return true;
    }
    // NTFS drops trailing dots and spaces, reads a stream name after `:`, and gives a long
    // name a short one: `gitatt~1` to `~4`, then a hashed prefix.
    let name = name.as_bytes();
    let done = |from: usize| {
        let rest = name.get(from..).unwrap_or_default().iter();
        rest.take_while(|byte| **byte != b':')
            .all(|byte| matches!(byte, b'.' | b' '))
    };
    let starts = |prefix: &[u8]| {
        name.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    if starts(b".gitattributes") {
        return done(14);
    }
    if starts(b"gitatt~") && matches!(name.get(7), Some(b'1'..=b'4')) {
        return done(8);
    }
    let Some(short) = name.get(..8) else {
        return false;
    };
    let Some(tilde) = short.iter().position(|byte| *byte == b'~') else {
        return false;
    };
    tilde <= 6
        && short[..tilde].eq_ignore_ascii_case(&b"gi7d29"[..tilde])
        && matches!(short.get(tilde + 1), Some(b'1'..=b'9'))
        && short[tilde + 2..].iter().all(u8::is_ascii_digit)
        && done(8)
}

/// Refuses a submodule id that is no commit id of `hash`: another length, or git's null id.
fn check_submodule(hash: GitHash, name: &str, target: &[u8]) -> Result<(), NotExportable> {
    if target.len() == hash.id_len() && target.iter().any(|byte| *byte != 0) {
        return Ok(());
    }
    Err(NotExportable::SubmoduleHash {
        path: name.to_owned(),
    })
}

fn refused(commit: ObjectId, why: NotExportable) -> ExportError {
    ExportError::Refused {
        commit: CommitIdHex::of(&CommitId::from_bytes(commit.as_bytes())),
        why,
    }
}

fn reef_id(bytes: &[u8]) -> Result<ObjectId, BackendError> {
    ObjectId::from_bytes(bytes).map_err(other)
}

fn object_id(bytes: &[u8]) -> Result<gix::ObjectId, TreeError> {
    gix::ObjectId::try_from(bytes).map_err(|_| TreeError::BadId(reef_objects::git::hex(bytes)))
}

/// A commit's parents as git's commit has them: git has no root commit.
fn without_root(parents: &[ObjectId]) -> Vec<ObjectId> {
    let real = parents.iter().filter(|id| **id != ObjectId::ROOT_COMMIT);
    real.copied().collect()
}

fn as_commit(id: ObjectId, bytes: &[u8]) -> Result<Commit<'_>, BackendError> {
    match decode(bytes) {
        Ok(Object::Commit(commit)) => Ok(commit),
        _ => Err(BackendError::Other(
            format!("object {} is not a commit", id.hex()).into(),
        )),
    }
}

/// The encoding of the tree `id`; `None` for the empty tree, which is not stored.
async fn tree_bytes(
    backend: &ReefBackend,
    id: ObjectId,
) -> Result<Option<std::sync::Arc<[u8]>>, BackendError> {
    if id == ObjectId::EMPTY_TREE {
        return Ok(None);
    }
    backend.object(id, "tree").await.map(Some)
}

fn entries(id: ObjectId, bytes: Option<&[u8]>) -> Result<Vec<Entry<'_>>, BackendError> {
    match bytes.map(decode) {
        None => Ok(Vec::new()),
        Some(Ok(Object::Tree(tree))) => Ok(tree.entries),
        Some(_) => Err(BackendError::Other(
            format!("object {} is not a tree", id.hex()).into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jj::Repo;
    use crate::jj::settings::{Identity, user_settings};

    /// A long export holds the index's write lock for a part of its ids at a time, and one
    /// that is stopped has saved the parts before.
    #[tokio::test]
    async fn ids_are_saved_a_part_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let settings = user_settings(&Identity {
            name: "Reef Test".into(),
            email: "reef-test@example.com".into(),
        })
        .unwrap();
        let repo = Repo::init_reef(dir.path(), &settings).await.unwrap();
        let head = repo.readonly();
        let mut exporter = Exporter::new(&head).unwrap();
        let ids: Vec<ObjectId> = (0..20_000u32)
            .map(|n| ObjectId::of(&n.to_le_bytes()))
            .collect();
        for &id in &ids {
            exporter.remember(MapKind::File, id, gix::ObjectId::from([1; 20]));
        }
        let cache = exporter.backend.cache();
        assert!(cache.exported(MapKind::File, &ids[0]).unwrap().is_some());
    }

    /// A save that fails is not tried again: each try can wait as long as the lock is held.
    #[tokio::test]
    async fn a_save_that_fails_is_not_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let settings = user_settings(&Identity {
            name: "Reef Test".into(),
            email: "reef-test@example.com".into(),
        })
        .unwrap();
        let repo = Repo::init_reef(dir.path(), &settings).await.unwrap();
        let head = repo.readonly();
        let mut exporter = Exporter::new(&head).unwrap();
        let ids: Vec<ObjectId> = (0..40_000u32)
            .map(|n| ObjectId::of(&n.to_le_bytes()))
            .collect();
        let index = dir.path().join(".jj/repo/store/reef/index.sqlite3");
        let other = rusqlite::Connection::open(index).unwrap();
        let cache = exporter.backend.cache().clone();
        cache
            .set_busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();

        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (first, second) = ids.split_at(20_000);
        for &id in first {
            exporter.remember(MapKind::File, id, gix::ObjectId::from([1; 20]));
        }
        other.execute_batch("ROLLBACK").unwrap();
        for &id in second {
            exporter.remember(MapKind::File, id, gix::ObjectId::from([1; 20]));
        }
        assert!(
            cache
                .exported(MapKind::File, &ids[39_999])
                .unwrap()
                .is_none()
        );
    }
}
