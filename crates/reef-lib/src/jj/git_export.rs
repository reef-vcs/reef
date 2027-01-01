//! git's bytes and id of a commit and its trees on a Reef-backend repository (R4.16, ADR
//! 0131): one git id for each commit, the same on every machine.
//!
//! A commit that came from git goes out as the bytes in its `git_origin`, or not at all. A
//! commit Reef wrote goes out as the bytes jj's git backend writes for it. Both depend on the
//! commit alone. The bytes are for ever: a change to them gives every commit Reef wrote a new
//! id on every git host.
//!
//! `git_exports`, where [`Exporter`] remembers ids, is a cache. Deleting it changes no id,
//! and the landing gate never reads it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{self, Write as _};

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

pub use super::git_check::OriginField;
use super::git_check::{EMPTY_STRING_PLACEHOLDER, gix_hash, origin_difference, other};
use super::git_tree::{file_id_of, symlink_id_of};
use super::reef_backend::ReefBackend;
use super::repo::CommitIdHex;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// The latest time zone git reads: 99 hours and 59 minutes, either side of UTC.
const MAX_ZONE_MINUTES: u32 = 99 * 60 + 59;

/// The git bytes of one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitBody<'a> {
    /// The body of the git commit object, without git's `commit <len>` header.
    pub bytes: Cow<'a, [u8]>,
    /// Where they are from.
    pub from: BodyFrom,
}

/// Where a commit's git bytes are from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyFrom {
    /// The git commit it came from, unchanged.
    Origin,
    /// Its fields, as jj's git backend writes them.
    Fields,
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
    /// `.gitmodules`, on an entry that is a symlink.
    SymlinkedGitModules,
}

impl fmt::Display for NameFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NameFault::DotGit => "is a name git reads as `.git`; rename or remove it",
            NameFault::SymlinkedGitModules => {
                "is a symlink git reads as `.gitmodules`; make it a regular file or remove it"
            }
        })
    }
}

/// Why git cannot hold a commit or a tree, and what to do about it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotExportable {
    /// The commit has conflicts.
    #[error("it has conflicts; resolve them")]
    Conflicted,
    /// The commit names a git commit as its origin and does not say what that one says.
    #[error(
        "it says it is git commit {git_id} and differs from it in its {field}; describe the change \
         again, so that Reef writes it as a new commit"
    )]
    OriginDiffers {
        /// The git commit it says it is.
        git_id: gix::ObjectId,
        /// The first thing that differs.
        field: OriginField,
    },
    /// git cannot hold the author or the committer.
    #[error("its {who} {why}; make the change again with a name, email and clock git can write")]
    Person {
        /// Which of the two.
        who: Who,
        /// What is wrong with it.
        why: PersonFault,
    },
    /// The description has a NUL.
    #[error("its description has a NUL byte; describe the change without it")]
    NulInMessage,
    /// git refuses a tree entry's name.
    #[error("{path:?} {why}")]
    Name {
        /// The path, from the root of the tree that was asked about.
        path: String,
        /// What git reads it as.
        why: NameFault,
    },
    /// A submodule's id is not a commit id of the repository's git hash.
    #[error(
        "the submodule {path:?} names no commit of this repository's git hash; point it at one or \
         remove it"
    )]
    SubmoduleHash {
        /// The path, from the root of the tree that was asked about.
        path: String,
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

/// The git bytes of `commit` under `hash`. `parents` and `tree` are git's ids of its own
/// parents, the root commit left out, and of its tree.
///
/// A commit with an origin keeps it only when the origin says what the commit says: the same
/// tree, parents, author, committer, message and signature. The change id is not compared,
/// since only the machine that migrated knows what jj recorded.
pub fn commit_body<'a>(
    hash: GitHash,
    commit: &Commit<'a>,
    parents: &[gix::ObjectId],
    tree: &gix::ObjectId,
) -> Result<GitBody<'a>, NotExportable> {
    if commit.trees.len() != 1 {
        return Err(NotExportable::Conflicted);
    }
    if commit.git_origin.is_empty() {
        check_fields(commit)?;
        return Ok(GitBody {
            bytes: Cow::Owned(fields_body(commit, parents, tree)),
            from: BodyFrom::Fields,
        });
    }
    match differing_field(hash, commit, parents, tree) {
        None => Ok(GitBody {
            bytes: Cow::Borrowed(commit.git_origin),
            from: BodyFrom::Origin,
        }),
        Some(field) => Err(NotExportable::OriginDiffers {
            git_id: object_id(&commit_id(hash, commit.git_origin)?)?,
            field,
        }),
    }
}

/// The git bytes of a tree under `hash`, each entry with git's id of what it holds. Refused
/// when a git host would refuse an entry.
pub fn tree_body(
    hash: GitHash,
    entries: &[(Entry<'_>, gix::ObjectId)],
) -> Result<Vec<u8>, NotExportable> {
    for (entry, id) in entries {
        check_name(entry)?;
        if matches!(entry.value, EntryValue::GitSubmodule(_)) {
            check_submodule(hash, entry.name, id.as_bytes())?;
        }
    }
    let entries: Vec<GitEntry<'_>> = entries
        .iter()
        .map(|(entry, id)| GitEntry {
            name: entry.name.as_bytes(),
            mode: entry.mode_bytes(),
            id: id.as_bytes(),
        })
        .collect();
    Ok(git_tree_body(hash, &entries)?)
}

/// Computes git's ids of one repository's commits, and remembers them. It reads objects from
/// the cache, and through the source on a lazy clone.
pub struct Exporter<'a> {
    repo: &'a ReadonlyRepo,
    backend: &'a ReefBackend,
    hash: GitHash,
    /// Whether `git_exports` is read. The landing gate does not.
    recall: bool,
    known: HashMap<(MapKind, ObjectId), gix::ObjectId>,
    /// What was computed and is not in `git_exports` yet.
    computed: Vec<(MapKind, ObjectId, Vec<u8>)>,
}

impl fmt::Debug for Exporter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exporter")
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}

impl<'a> Exporter<'a> {
    /// An exporter of `repo`'s commits as git objects of `hash`: the hash of the origins in
    /// their history, SHA-1 when there are none. `None` for a git-backed repository, whose
    /// commits are git's own.
    pub fn new(repo: &'a ReadonlyRepo, hash: GitHash) -> Option<Self> {
        Some(Self {
            repo,
            backend: repo.store().backend_impl::<ReefBackend>()?,
            hash,
            recall: true,
            known: HashMap::new(),
            computed: Vec::new(),
        })
    }

    /// git's id of `commit`. A parent with an origin has the id of that origin; a parent Reef
    /// wrote has its id by the same rule, worked out first, back to the nearest one known.
    pub async fn id(&mut self, commit: &CommitId) -> Result<gix::ObjectId, ExportError> {
        let found = self.commit(reef_id(commit.as_bytes())?).await?;
        self.save()?;
        Ok(found)
    }

    /// The commits of ours whose git bytes are `body`, with the tree `tree` and the parents
    /// `parents`: what a fetch asks before it makes a new commit. Several are found when
    /// commits differ only in what git does not hold, such as milliseconds.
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
        let mut candidates = cache.git_map().claims(MapKind::Commit, git.as_bytes())?;
        candidates.extend(cache.git_map().to_reef(MapKind::Commit, git.as_bytes())?);
        if let Ok(parsed) = gix::objs::CommitRef::from_bytes(body, gix_hash(self.hash))
            && let Some(change) = extract_change_id_from_commit(&parsed)
            && let Some(targets) = self.repo.resolve_change_id(&change).await?
        {
            for (id, _) in targets.targets {
                candidates.push(reef_id(id.as_bytes())?);
            }
        }

        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for id in candidates {
            if !seen.insert(id) {
                continue;
            }
            let Some(bytes) = self.backend.cache().get(&id)? else {
                continue;
            };
            let Ok(Object::Commit(commit)) = decode(&bytes) else {
                continue;
            };
            if commit.trees != [tree] || without_root(&commit.parents) != parents {
                continue;
            }
            match self.commit(id).await {
                Ok(own) if own == git => found.push(CommitId::from_bytes(id.as_bytes())),
                Ok(_) | Err(ExportError::Refused { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.save()?;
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
            let tree = self.tree(*tree).await?.map_err(|why| refused(id, why))?;
            let body =
                commit_body(self.hash, &commit, &parents, &tree).map_err(|why| refused(id, why))?;
            let git = object_id(&commit_id(self.hash, &body.bytes)?)?;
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
        if origin_hash(&commit) != Some(self.hash) {
            return Err(refused(
                id,
                NotExportable::OriginDiffers {
                    git_id: git,
                    field: OriginField::Tree,
                },
            ));
        }
        Ok(Some(git))
    }

    /// git's id of the tree `root`, or why git cannot hold it.
    async fn tree(
        &mut self,
        root: ObjectId,
    ) -> Result<Result<gix::ObjectId, NotExportable>, ExportError> {
        let mut pending = vec![(root, String::new())];
        while let Some((id, dir)) = pending.last().cloned() {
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
                    pending.push((below, format!("{dir}{}/", entry.name)));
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
            let body = match tree_body(self.hash, &named) {
                Ok(body) => body,
                Err(why) => return Ok(Err(why.under(&dir))),
            };
            let git = object_id(&tree_body_id(self.hash, &body)?)?;
            self.remember(MapKind::Tree, id, git);
            pending.pop();
        }
        Ok(Ok(self.known(MapKind::Tree, root)?))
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
        if !self.recall {
            return Ok(None);
        }
        let Some(git) = self.backend.cache().exported(kind, &id)? else {
            return Ok(None);
        };
        if git.len() != self.hash.id_len() {
            return Ok(None);
        }
        let git = object_id(&git)?;
        self.known.insert((kind, id), git);
        Ok(Some(git))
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
        self.computed.push((kind, id, git.as_bytes().to_vec()));
    }

    /// Writes what was computed to `git_exports`, in one transaction.
    fn save(&mut self) -> Result<(), ExportError> {
        self.backend.cache().remember_exports(&self.computed)?;
        self.computed.clear();
        Ok(())
    }
}

/// The landing gate: refuses `commit` of a Reef-backend repository when git cannot hold it,
/// so that landed history can always leave. It reads objects, and no id from `git_exports`.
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
    if found.git_origin.is_empty() {
        return check_tree(backend, id, *tree, &found.parents).await;
    }
    // Comparing with an origin takes git's ids of the parents and the tree.
    let hash = history_hash(backend, &found.parents)
        .await?
        .or_else(|| origin_hash(&found))
        .unwrap_or(GitHash::Sha1);
    if let Some(mut exporter) = Exporter::new(repo, hash) {
        exporter.recall = false;
        exporter.id(commit).await?;
    }
    Ok(())
}

/// Refuses the tree `root` of `commit` for a name or submodule git cannot hold. It hashes
/// nothing, so a lazy clone downloads no file for it.
async fn check_tree(
    backend: &ReefBackend,
    commit: ObjectId,
    root: ObjectId,
    parents: &[ObjectId],
) -> Result<(), ExportError> {
    let mut hash = None;
    let mut pending = vec![(root, String::new())];
    let mut seen = HashSet::new();
    while let Some((id, dir)) = pending.pop() {
        if backend.is_exportable_tree(&id) || !seen.insert(id) {
            continue;
        }
        let bytes = tree_bytes(backend, id).await?;
        for entry in entries(id, bytes.as_deref())? {
            check_name(&entry).map_err(|why| refused(commit, why.under(&dir)))?;
            match entry.value {
                EntryValue::Tree(below) => {
                    pending.push((below, format!("{dir}{}/", entry.name)));
                }
                EntryValue::GitSubmodule(target) => {
                    let hash = match hash {
                        Some(hash) => hash,
                        None => *hash.insert(
                            history_hash(backend, parents)
                                .await?
                                .unwrap_or(GitHash::Sha1),
                        ),
                    };
                    check_submodule(hash, entry.name, target)
                        .map_err(|why| refused(commit, why.under(&dir)))?;
                }
                EntryValue::File { .. } | EntryValue::Symlink(_) => {}
            }
        }
    }
    backend.add_exportable_trees(seen);
    Ok(())
}

/// The hash of the first origin met going back from `heads`, nearest first and parents in
/// order, so that every machine meets the same one.
async fn history_hash(
    backend: &ReefBackend,
    heads: &[ObjectId],
) -> Result<Option<GitHash>, ExportError> {
    let mut queue: VecDeque<ObjectId> = heads.iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(id) = queue.pop_front() {
        if id == ObjectId::ROOT_COMMIT || !seen.insert(id) {
            continue;
        }
        let bytes = backend.object(id, "commit").await?;
        let commit = as_commit(id, &bytes)?;
        if let Some(hash) = origin_hash(&commit) {
            return Ok(Some(hash));
        }
        queue.extend(commit.parents);
    }
    Ok(None)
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
    if origin_hash(commit) != Some(hash) {
        return Some(OriginField::Tree);
    }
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

/// Refuses a name that git, or a file system it protects, reads as `.git`, and a symlink it
/// reads as `.gitmodules`: what `git fsck` refuses.
fn check_name(entry: &Entry<'_>) -> Result<(), NotExportable> {
    use gix::validate::path::component::{Error, Mode, Options};
    let mode = matches!(entry.value, EntryValue::Symlink(_)).then_some(Mode::Symlink);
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
            Err(Error::SymlinkedGitModules) => Some(NameFault::SymlinkedGitModules),
            _ => None,
        }
    });
    match why {
        Some(why) => Err(NotExportable::Name {
            path: entry.name.to_owned(),
            why,
        }),
        None => Ok(()),
    }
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
