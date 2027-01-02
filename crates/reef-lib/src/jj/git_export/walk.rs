//! What [`Exporter::write`] sends out: the commits of a range, parents first, each with the
//! trees and files that none of its parents holds at the same path under the same git id.
//!
//! A git tree is a Reef tree and git's id of it. The id is what the rule gives the Reef
//! tree's content, except for an old git tree that the rule cannot rewrite (its entries in
//! another order, or a mode of another type than jj read). Such a tree has the id the
//! commit's origin names, and its bytes come from the git repository that still holds them,
//! which are taken only when they hash to that id and convert to the Reef tree.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::{self, Read as _};

use futures::{AsyncRead, AsyncReadExt as _, TryStreamExt as _};
use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{Backend as _, BackendError, CommitId, FileId};
use jj_lib::git_backend::{extract_change_id_from_commit, synthetic_change_id_from_git_commit_id};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::ResolvedRevsetExpression;
use reef_objects::git::{commit_id, origin_tree};
use reef_objects::{EntryValue, GitMode, Object, ObjectId, decode};
use reef_pack::MapKind;

use super::{
    ExportError, Exporter, NotExportable, as_commit, check_brought, check_fields, commit_body,
    entries, object_id, reef_id, refused, tree_body, tree_bytes, without_root,
};
use crate::jj::git_check::{gix_hash, other};
use crate::jj::migrate::parse_git_tree;

/// A file under this size is read to see whether it is a Git LFS pointer.
const LFS_POINTER_MAX: u64 = 1024;
const LFS_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/";

/// Takes the git objects of an export, one at a time.
pub trait GitObjectSink {
    /// Takes the object `id`, whose body is the `size` bytes of `body`. `base`, when given,
    /// is an object of the same kind that was put before and that this one likely resembles:
    /// the last version of its path. A sink may write a delta against it, or ignore it.
    fn put(
        &mut self,
        kind: Kind,
        id: gix::ObjectId,
        size: u64,
        body: &mut dyn io::Read,
        base: Option<gix::ObjectId>,
    ) -> io::Result<()>;
}

/// What [`Exporter::write`] wrote.
#[derive(Debug, Default)]
pub struct Exported {
    /// git's id of each head asked for, in the order asked.
    pub heads: Vec<gix::ObjectId>,
    /// How many commits were written.
    pub commits: u64,
    /// How many trees were written.
    pub trees: u64,
    /// How many files and symlink targets were written.
    pub blobs: u64,
    /// How many of the files are Git LFS pointers: the content they stand for is not in the
    /// repository.
    pub lfs_pointers: u64,
    /// How many of the commits show another change id in git than here, as whoever imports
    /// them sees the one their git bytes give ([ADR 0130]).
    ///
    /// [ADR 0130]: https://github.com/reef-vcs/reef/blob/main/docs/adr/0130-change-ids-on-git-import.md
    pub changed_change_ids: u64,
}

/// A tree as git holds it.
#[derive(Clone, Copy, Debug)]
struct GitTree {
    reef: ObjectId,
    git: gix::ObjectId,
}

struct Child {
    name: String,
    git: gix::ObjectId,
    value: Value,
}

enum Value {
    Tree(ObjectId),
    File(ObjectId),
    Symlink(ObjectId),
    Submodule,
}

/// Why an origin's tree could not be taken from the repositories that may hold it.
enum Unverified {
    /// None holds a tree it names.
    Missing,
    /// The tree they hold at this path is not the Reef tree.
    Differs(String),
}

struct Walk<'a> {
    out: &'a mut dyn GitObjectSink,
    written: HashSet<gix::ObjectId>,
    /// The last object written at each path, by a hash of the path: a collision costs a
    /// worse delta.
    last: HashMap<u64, gix::ObjectId>,
    exported: Exported,
}

impl Walk<'_> {
    fn put(
        &mut self,
        kind: Kind,
        id: gix::ObjectId,
        size: u64,
        body: &mut dyn io::Read,
        path: Option<&str>,
    ) -> io::Result<()> {
        if !self.written.insert(id) {
            return Ok(());
        }
        let slot = path.map(|path| {
            let mut hasher = DefaultHasher::new();
            (kind == Kind::Tree, path).hash(&mut hasher);
            hasher.finish()
        });
        let base = slot.and_then(|slot| self.last.insert(slot, id));
        self.out.put(kind, id, size, body, base)?;
        match kind {
            Kind::Commit => self.exported.commits += 1,
            Kind::Tree => self.exported.trees += 1,
            Kind::Blob => self.exported.blobs += 1,
            Kind::Tag => {}
        }
        Ok(())
    }
}

/// An [`AsyncRead`] over the local store as an [`io::Read`], which notes that it failed: a
/// sink gives the failure back as its own.
struct Blocking<R> {
    reader: R,
    failed: bool,
}

impl<R: AsyncRead + Unpin> io::Read for Blocking<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = pollster::block_on(self.reader.read(buf));
        self.failed |= read.is_err();
        read
    }
}

/// A file of the store that could not be read.
fn unread(id: ObjectId, source: io::Error) -> ExportError {
    BackendError::ReadObject {
        object_type: "file".to_owned(),
        hash: id.hex(),
        source: Box::new(source),
    }
    .into()
}

impl Exporter<'_> {
    /// Writes to `out` what `heads` reach and `have` does not, commits parents first, and
    /// returns each head's id. A commit of `have`, and all it reaches, is taken to be where
    /// `out` leads already.
    ///
    /// Nothing is written of a commit git cannot hold, but what came before it has been.
    pub async fn write(
        &mut self,
        heads: &[CommitId],
        have: &[CommitId],
        out: &mut dyn GitObjectSink,
    ) -> Result<Exported, ExportError> {
        let mut walk = Walk {
            out,
            written: HashSet::new(),
            last: HashMap::new(),
            exported: Exported::default(),
        };
        let done = self.write_range(heads, have, &mut walk).await;
        // Also after a refusal: what was computed on the way is right.
        self.save();
        done?;
        Ok(walk.exported)
    }

    async fn write_range(
        &mut self,
        heads: &[CommitId],
        have: &[CommitId],
        walk: &mut Walk<'_>,
    ) -> Result<(), ExportError> {
        let range = ResolvedRevsetExpression::commits(have.to_vec())
            .range(&ResolvedRevsetExpression::commits(heads.to_vec()));
        let revset = range.evaluate(self.repo).map_err(other)?;
        // Children first, as jj gives them.
        let range: Vec<CommitId> = revset.stream().try_collect().await.map_err(other)?;
        for id in range.iter().rev() {
            let id = reef_id(id.as_bytes())?;
            if id != ObjectId::ROOT_COMMIT {
                self.write_commit(id, walk).await?;
            }
        }
        for head in heads {
            let git = self.commit_git_id(reef_id(head.as_bytes())?).await?;
            walk.exported.heads.push(git);
        }
        Ok(())
    }

    async fn commit_git_id(&mut self, id: ObjectId) -> Result<gix::ObjectId, ExportError> {
        match self.parent(id).await? {
            Some(git) => Ok(git),
            None => self.commit(id).await,
        }
    }

    async fn write_commit(&mut self, id: ObjectId, walk: &mut Walk<'_>) -> Result<(), ExportError> {
        let bytes = self.backend.object(id, "commit").await?;
        let commit = as_commit(id, &bytes)?;
        let [reef] = commit.trees.as_slice() else {
            return Err(refused(id, NotExportable::Conflicted));
        };
        let mut parents = Vec::new();
        let mut before = Vec::new();
        let mut parent_trees = Vec::new();
        for parent in without_root(&commit.parents) {
            parents.push(self.commit_git_id(parent).await?);
            let bytes = self.backend.object(parent, "commit").await?;
            let parent = as_commit(parent, &bytes)?;
            parent_trees.extend_from_slice(&parent.trees);
            // A parent whose tree cannot be taken is one of `have`: more is written.
            if let [reef] = parent.trees.as_slice()
                && let Ok(tree) = self.git_tree(*reef, parent.git_origin).await?
            {
                before.push(tree);
            }
        }
        let unlanded = self.unlanded.contains(&CommitId::from_bytes(id.as_bytes()));
        if unlanded {
            check_fields(&commit).map_err(|why| refused(id, why))?;
        }
        if unlanded || commit.git_origin.is_empty() {
            check_brought(self.backend, id, *reef, &commit.parents).await?;
        }
        let tree = match self.git_tree(*reef, commit.git_origin).await? {
            Ok(tree) => tree,
            Err(unverified) => {
                let paths = match unverified {
                    Unverified::Differs(path) => vec![path],
                    Unverified::Missing => self.changed_directories(*reef, parent_trees).await?,
                };
                let git_id = object_id(&commit_id(self.hash, commit.git_origin)?)?;
                return Err(refused(id, NotExportable::TreeDiffers { git_id, paths }));
            }
        };
        let body =
            commit_body(self.hash, &commit, &parents, &tree.git).map_err(|why| refused(id, why))?;
        let git = object_id(&commit_id(self.hash, &body)?)?;
        self.write_tree(tree, before, walk).await?;
        // A commit Reef wrote goes out with its own change id.
        if !commit.git_origin.is_empty() {
            let origin = gix::objs::CommitRef::from_bytes(commit.git_origin, gix_hash(self.hash))
                .map_err(other)?;
            let seen = extract_change_id_from_commit(&origin).unwrap_or_else(|| {
                synthetic_change_id_from_git_commit_id(&CommitId::from_bytes(git.as_bytes()))
            });
            if seen.as_bytes() != commit.change_id {
                walk.exported.changed_change_ids += 1;
            }
        }
        walk.put(Kind::Commit, git, body.len() as u64, &mut &*body, None)?;
        self.remember(MapKind::Commit, id, git);
        Ok(())
    }

    /// The Reef tree `reef` of a commit with the origin `origin`, as git holds it.
    async fn git_tree(
        &mut self,
        reef: ObjectId,
        origin: &[u8],
    ) -> Result<Result<GitTree, Unverified>, ExportError> {
        let mut git = self.tree(reef).await?;
        if !origin.is_empty()
            && let Ok(named) = origin_tree(origin)
            && named.len() == self.hash.id_len()
        {
            let named = object_id(&named)?;
            if named != git {
                if let Err(unverified) = self.verify(reef, named).await? {
                    return Ok(Err(unverified));
                }
                git = named;
            }
        }
        Ok(Ok(GitTree { reef, git }))
    }

    /// Adds a git repository that may still hold an old tree the rule cannot write, such
    /// as the one the repository was migrated from. Nothing is taken from it on its word.
    pub fn add_originals(&mut self, repository: gix::Repository) {
        self.originals.push(repository);
    }

    /// The bytes of the git tree `git` from a repository that holds it, if they hash to it.
    fn original(&self, git: gix::ObjectId) -> Option<Vec<u8>> {
        self.originals.iter().find_map(|repo| {
            let found = repo.try_find_object(git).ok()??;
            let hashed = gix::objs::compute_hash(git.kind(), Kind::Tree, &found.data);
            (found.kind == Kind::Tree && hashed.is_ok_and(|id| id == git))
                .then(|| found.data.clone())
        })
    }

    /// Whether the git tree `git`, as a repository holds it, converts to the Reef tree
    /// `reef`: the same names, modes and types, and under each the same content.
    async fn verify(
        &mut self,
        reef: ObjectId,
        git: gix::ObjectId,
    ) -> Result<Result<(), Unverified>, ExportError> {
        let mut pending = vec![(reef, git, String::new())];
        let mut seen = HashSet::new();
        while let Some((reef, git, dir)) = pending.pop() {
            if self.verified.contains(&(reef, git))
                || !seen.insert((reef, git))
                || self.tree(reef).await? == git
            {
                continue;
            }
            let Some(raw) = self.original(git) else {
                return Ok(Err(Unverified::Missing));
            };
            let differs = |name: &str| {
                let path = format!("{dir}{name}");
                let path = path.trim_end_matches('/');
                Ok(Err(Unverified::Differs(if path.is_empty() {
                    ".".to_owned()
                } else {
                    path.to_owned()
                })))
            };
            let Ok(mut raw) = parse_git_tree(&raw, git) else {
                return differs("");
            };
            raw.sort_by_key(|entry| entry.name);
            let bytes = tree_bytes(self.backend, reef).await?;
            let entries = entries(reef, bytes.as_deref())?;
            if raw.len() != entries.len() {
                return differs("");
            }
            for (raw, entry) in raw.iter().zip(&entries) {
                let mode = GitMode::new(&entry.value, raw.mode).ok();
                if raw.name != entry.name.as_bytes() || mode != entry.git_mode {
                    return differs(entry.name);
                }
                let same = match (&entry.value, raw.kind) {
                    (EntryValue::Tree(below), EntryKind::Tree) => {
                        pending.push((*below, raw.id, format!("{dir}{}/", entry.name)));
                        true
                    }
                    (
                        EntryValue::File { id, executable, .. },
                        EntryKind::Blob | EntryKind::BlobExecutable,
                    ) => {
                        *executable == (raw.kind == EntryKind::BlobExecutable)
                            && self.leaf(MapKind::File, *id).await? == raw.id
                    }
                    (EntryValue::Symlink(id), EntryKind::Link) => {
                        self.leaf(MapKind::Symlink, *id).await? == raw.id
                    }
                    (EntryValue::GitSubmodule(id), EntryKind::Commit) => *id == raw.id.as_bytes(),
                    _ => false,
                };
                if !same {
                    return differs(entry.name);
                }
            }
        }
        self.verified.extend(seen);
        Ok(Ok(()))
    }

    /// The directories of the tree `root` that no tree of `parents` has the same at their
    /// path.
    async fn changed_directories(
        &mut self,
        root: ObjectId,
        parents: Vec<ObjectId>,
    ) -> Result<Vec<String>, ExportError> {
        const MOST: usize = 8;
        let mut pending = vec![(root, parents, String::new())];
        let mut changed = Vec::new();
        while let Some((id, before, dir)) = pending.pop() {
            if before.contains(&id) {
                continue;
            }
            if changed.len() == MOST {
                break;
            }
            changed.push(if dir.is_empty() {
                ".".to_owned()
            } else {
                dir.trim_end_matches('/').to_owned()
            });
            let bytes = tree_bytes(self.backend, id).await?;
            let mut old = Vec::new();
            for tree in before {
                old.push((tree, tree_bytes(self.backend, tree).await?));
            }
            for entry in entries(id, bytes.as_deref())? {
                let EntryValue::Tree(below) = entry.value else {
                    continue;
                };
                let mut before = Vec::new();
                for (tree, bytes) in &old {
                    let old = entries(*tree, bytes.as_deref())?;
                    if let Ok(at) = old.binary_search_by(|other| other.name.cmp(entry.name))
                        && let EntryValue::Tree(tree) = old[at].value
                    {
                        before.push(tree);
                    }
                }
                pending.push((below, before, format!("{dir}{}/", entry.name)));
            }
        }
        Ok(changed)
    }

    /// The bytes git holds for `node`, and its entries in name order.
    async fn children(&mut self, node: GitTree) -> Result<(Vec<u8>, Vec<Child>), ExportError> {
        let raw = if self.tree(node.reef).await? == node.git {
            None
        } else {
            let found = self.original(node.git);
            Some(found.ok_or_else(|| {
                BackendError::Other(format!("git tree {} is gone", node.git).into())
            })?)
        };
        let named: HashMap<&[u8], gix::ObjectId> = match &raw {
            Some(raw) => parse_git_tree(raw, node.git)
                .map_err(other)?
                .into_iter()
                .map(|entry| (entry.name, entry.id))
                .collect(),
            None => HashMap::new(),
        };
        let bytes = tree_bytes(self.backend, node.reef).await?;
        let entries = entries(node.reef, bytes.as_deref())?;
        let mut children = Vec::with_capacity(entries.len());
        for entry in &entries {
            let (value, computed) = match entry.value {
                EntryValue::Tree(id) => (Value::Tree(id), self.tree(id).await?),
                EntryValue::File { id, .. } => {
                    (Value::File(id), self.leaf(MapKind::File, id).await?)
                }
                EntryValue::Symlink(id) => {
                    (Value::Symlink(id), self.leaf(MapKind::Symlink, id).await?)
                }
                EntryValue::GitSubmodule(id) => (Value::Submodule, object_id(id)?),
            };
            let git = named
                .get(entry.name.as_bytes())
                .copied()
                .unwrap_or(computed);
            children.push(Child {
                name: entry.name.to_owned(),
                git,
                value,
            });
        }
        drop(named);
        let body = if let Some(raw) = raw {
            raw
        } else {
            let named: Vec<_> = entries
                .iter()
                .cloned()
                .zip(children.iter().map(|child| child.git))
                .collect();
            tree_body(self.hash, &named)?
        };
        Ok((body, children))
    }

    /// Writes what `root` holds that none of `before`, the parents' trees, holds at the same
    /// path under the same git id.
    async fn write_tree(
        &mut self,
        root: GitTree,
        before: Vec<GitTree>,
        walk: &mut Walk<'_>,
    ) -> Result<(), ExportError> {
        let mut pending = vec![(root, before, String::new())];
        while let Some((node, before, dir)) = pending.pop() {
            if walk.written.contains(&node.git) || before.iter().any(|old| old.git == node.git) {
                continue;
            }
            let (body, children) = self.children(node).await?;
            let mut old = Vec::with_capacity(before.len());
            for tree in before {
                old.push(self.children(tree).await?.1);
            }
            for child in children {
                let there: Vec<&Child> = old
                    .iter()
                    .filter_map(|old| {
                        let at = old.binary_search_by(|other| other.name.cmp(&child.name));
                        at.ok().map(|at| &old[at])
                    })
                    .collect();
                // A parent's submodule names the id and does not hold the object.
                let held = |old: &&Child| !matches!(old.value, Value::Submodule);
                if there
                    .iter()
                    .copied()
                    .filter(held)
                    .any(|old| old.git == child.git)
                {
                    continue;
                }
                let path = format!("{dir}{}", child.name);
                match child.value {
                    Value::Tree(reef) => {
                        let before = there
                            .iter()
                            .filter_map(|old| match old.value {
                                Value::Tree(reef) => Some(GitTree { reef, git: old.git }),
                                _ => None,
                            })
                            .collect();
                        let below = GitTree {
                            reef,
                            git: child.git,
                        };
                        pending.push((below, before, format!("{path}/")));
                    }
                    Value::File(id) => self.write_file(id, child.git, &path, walk).await?,
                    Value::Symlink(id) => {
                        let bytes = self.backend.object(id, "symlink").await?;
                        let Ok(Object::Symlink(target)) = decode(&bytes) else {
                            let what = format!("object {} is not a symlink", id.hex());
                            return Err(BackendError::Other(what.into()).into());
                        };
                        let size = target.len() as u64;
                        walk.put(Kind::Blob, child.git, size, &mut &*target, Some(&path))?;
                    }
                    Value::Submodule => {}
                }
            }
            let path = Some(dir.as_str());
            walk.put(Kind::Tree, node.git, body.len() as u64, &mut &*body, path)?;
        }
        Ok(())
    }

    async fn write_file(
        &mut self,
        id: ObjectId,
        git: gix::ObjectId,
        path: &str,
        walk: &mut Walk<'_>,
    ) -> Result<(), ExportError> {
        if walk.written.contains(&git) {
            return Ok(());
        }
        let file = FileId::from_bytes(id.as_bytes());
        let size = self.backend.file_size_for(&file).await?;
        let mut body = Blocking {
            reader: self.backend.read_file(RepoPath::root(), &file).await?,
            failed: false,
        };
        if size < LFS_POINTER_MAX {
            let mut content = Vec::new();
            body.read_to_end(&mut content)
                .map_err(|error| unread(id, error))?;
            if content.starts_with(LFS_POINTER) {
                walk.exported.lfs_pointers += 1;
            }
            walk.put(Kind::Blob, git, size, &mut &*content, Some(path))?;
        } else {
            walk.put(Kind::Blob, git, size, &mut body, Some(path))
                .map_err(|error| {
                    if body.failed {
                        unread(id, error)
                    } else {
                        error.into()
                    }
                })?;
        }
        Ok(())
    }
}
