//! Step 1 of ADR 0128 decision 14: every planned object, written to the staging store after
//! all it names.

use std::collections::{BTreeSet, HashMap};

use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{Backend as _, CommitId, TreeId};
use jj_lib::object_id::ObjectId as _;
use reef_objects::git::{GitEntry, GitHash, tree_id};
use reef_objects::{Entry, EntryValue, FileWriter, GitMode, MAX_OBJECT, Object, ObjectId};
use reef_pack::{CacheError, Converted, MapKind, MigrationRecord, ObjectCache};

use super::plan::{Plan, git_id};
use super::source::{Source, parse_tree};
use super::{CommitShape, MigrateError, Point, Result, Step, Watch, hit};
use crate::jj::git_check::commit_matches_origin;
use crate::jj::reef_backend::{encoded_tree_len, jj_commit_to_encoding};
use crate::jj::repo::CommitIdHex;

/// One flush and one record transaction cover this many objects, or this many bytes of git
/// objects and one object more, whichever comes first. So no more is ever held unflushed.
/// The cache also flushes by itself, at 8 MiB of records.
const BATCH: usize = 16_384;
const BATCH_BYTES: usize = 64 << 20;

/// What one git object became.
pub(super) struct Done {
    pub reef: ObjectId,
    /// Git's id for the Reef object and all below it: the source's id when the two are a
    /// pair, and otherwise another id, or none for a commit.
    pub git: Vec<u8>,
    size: u64,
}

/// The converted objects by kind and git id: one git blob may be a file and a symlink.
pub(super) type Map = HashMap<(MapKind, gix::ObjectId), Done>;

#[derive(Default)]
pub(super) struct Objects {
    pub map: Map,
    pub conflicted: BTreeSet<gix::ObjectId>,
    pub merges_and_conflicts: Vec<CommitShape>,
    pub lfs_pointers: u64,
}

impl Objects {
    fn done(&self, kind: MapKind, id: gix::ObjectId) -> Result<&Done> {
        self.map.get(&(kind, id)).ok_or_else(|| {
            MigrateError::Differs(format!("git object {id} was met before what it names"))
        })
    }

    /// The Reef commit for jj's commit id in the source, the root commit's included.
    pub(super) fn commit(&self, id: &CommitId) -> Result<CommitId> {
        let id = git_id(id.as_bytes())?;
        let reef = if id.is_null() {
            ObjectId::ROOT_COMMIT
        } else {
            self.done(MapKind::Commit, id)?.reef
        };
        Ok(CommitId::from_bytes(reef.as_bytes()))
    }
}

struct Writer<'a> {
    cache: &'a ObjectCache,
    record: MigrationRecord,
    objects: Objects,
    rows: Vec<Converted>,
    /// Objects converted since the last save.
    pending: usize,
    bytes: usize,
}

/// Writes `encoding`. The empty tree is never stored.
fn put(cache: &ObjectCache, id: ObjectId, encoding: &[u8]) -> Result<(), CacheError> {
    if id != ObjectId::EMPTY_TREE {
        cache.insert_local(encoding, false)?;
    }
    Ok(())
}

impl Writer<'_> {
    fn write(&self, object: &Object<'_>) -> Result<ObjectId> {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        let id = ObjectId::of(&encoding);
        put(self.cache, id, &encoding)?;
        Ok(id)
    }

    /// Pairs the object when git's id came out the same, and notes it for the record.
    fn finish(&mut self, kind: MapKind, id: gix::ObjectId, done: Done, bytes: usize) -> Result<()> {
        let checked = done.git == id.as_bytes();
        if checked {
            // Each git object is converted once into a new store, so its pairing is the first.
            self.cache
                .git_map()
                .record_checked(kind, id.as_bytes(), &done.reef)?;
        }
        // A blob's pair is always checked, so `git_map` alone translates it.
        if matches!(kind, MapKind::Commit | MapKind::Tree) {
            self.rows.push(Converted {
                kind,
                git_id: id.as_bytes().to_vec(),
                reef_id: done.reef,
                checked,
            });
        }
        self.objects.map.insert((kind, id), done);
        self.pending += 1;
        self.bytes += bytes;
        if self.pending >= BATCH || self.bytes >= BATCH_BYTES {
            self.save()?;
        }
        Ok(())
    }

    /// Makes the batch's objects durable, then records them.
    fn save(&mut self) -> Result<()> {
        self.cache.flush()?;
        hit(Point::ObjectsFlushed);
        self.record.put(&self.rows)?;
        hit(Point::BatchRecorded);
        self.rows.clear();
        self.pending = 0;
        self.bytes = 0;
        Ok(())
    }

    fn file(&mut self, source: &Source, id: gix::ObjectId) -> Result<usize> {
        let data = source.read(id, Kind::Blob, || " (a file)".to_owned())?;
        if data.len() < 1024 && data.starts_with(b"version https://git-lfs.github.com/spec/") {
            self.objects.lfs_pointers += 1;
        }
        let cache = self.cache;
        let mut writer = FileWriter::new(|id, encoding: &[u8]| put(cache, id, encoding));
        writer.write(&data)?;
        let (reef, size) = writer.finish()?;
        cache.set_file_size(&reef, size)?;
        let done = Done {
            reef,
            git: id.as_bytes().to_vec(),
            size,
        };
        self.finish(MapKind::File, id, done, data.len())?;
        Ok(data.len())
    }

    fn symlink(&mut self, source: &Source, id: gix::ObjectId) -> Result<usize> {
        let data = source.read(id, Kind::Blob, || " (a symlink)".to_owned())?;
        let done = Done {
            reef: self.write(&Object::Symlink(&data))?,
            git: id.as_bytes().to_vec(),
            size: 0,
        };
        self.finish(MapKind::Symlink, id, done, data.len())?;
        Ok(data.len())
    }

    fn tree(&mut self, source: &Source, id: gix::ObjectId) -> Result<usize> {
        let data = source.read(id, Kind::Tree, String::new)?;
        let mut raw = parse_tree(&data, id)?;
        // Reef's order is by name; git sorts a directory as if it ended in `/`.
        raw.sort_by_key(|entry| entry.name);
        let mut entries = Vec::with_capacity(raw.len());
        let mut children = Vec::with_capacity(raw.len());
        for entry in &raw {
            let name = std::str::from_utf8(entry.name).map_err(|_| {
                MigrateError::unrepresentable(format!("tree {id}"), "a name in it is not UTF-8")
            })?;
            let (value, git) = match entry.kind {
                EntryKind::Tree => {
                    let child = self.objects.done(MapKind::Tree, entry.id)?;
                    (EntryValue::Tree(child.reef), child.git.clone())
                }
                EntryKind::Blob | EntryKind::BlobExecutable => {
                    let child = self.objects.done(MapKind::File, entry.id)?;
                    let value = EntryValue::File {
                        id: child.reef,
                        executable: entry.kind == EntryKind::BlobExecutable,
                        size: child.size,
                    };
                    (value, child.git.clone())
                }
                EntryKind::Link => {
                    let child = self.objects.done(MapKind::Symlink, entry.id)?;
                    (EntryValue::Symlink(child.reef), child.git.clone())
                }
                EntryKind::Commit => {
                    let value = EntryValue::GitSubmodule(entry.id.as_bytes());
                    (value, entry.id.as_bytes().to_vec())
                }
            };
            // Refused for the canonical spelling, and for a mode of another type than jj
            // read, which leaves the tree unpaired.
            let git_mode = GitMode::new(&value, entry.mode).ok();
            entries.push(Entry {
                name,
                value,
                git_mode,
            });
            children.push(git);
        }
        let length = encoded_tree_len(&entries);
        if length > MAX_OBJECT {
            return Err(MigrateError::unrepresentable(
                format!("tree {id}"),
                format!("it takes {length} bytes, over the 16 MiB limit"),
            ));
        }
        let git_entries: Vec<GitEntry<'_>> = entries
            .iter()
            .zip(&children)
            .map(|(entry, git)| GitEntry {
                name: entry.name.as_bytes(),
                mode: entry.mode_bytes(),
                id: git,
            })
            .collect();
        let git = tree_id(git_hash(source.hash), &git_entries).map_err(|error| {
            MigrateError::unrepresentable(format!("tree {id}"), error.to_string())
        })?;
        let done = Done {
            reef: self.write(&Object::Tree(reef_objects::Tree { entries }))?,
            git,
            size: 0,
        };
        self.finish(MapKind::Tree, id, done, data.len())?;
        Ok(data.len())
    }

    async fn commit(
        &mut self,
        source: &Source,
        id: gix::ObjectId,
        predecessors: &[gix::ObjectId],
    ) -> Result<usize> {
        let origin = source.read(id, Kind::Commit, String::new)?;
        let mut commit = source
            .backend
            .read_commit(&CommitId::from_bytes(id.as_bytes()))
            .await?;
        // jj's id for the git commit: the one it has recorded, else ADR 0130's.
        let change_id = commit.change_id.clone();
        let parents = commit
            .parents
            .iter()
            .map(|id| git_id(id.as_bytes()))
            .collect::<Result<Vec<_>>>()?;
        commit.parents = commit
            .parents
            .iter()
            .map(|id| self.objects.commit(id))
            .collect::<Result<_>>()?;
        commit.predecessors = predecessors
            .iter()
            .map(|id| self.objects.commit(&CommitId::from_bytes(id.as_bytes())))
            .collect::<Result<_>>()?;
        let mut git_tree = Vec::new();
        commit.root_tree = commit.root_tree.try_map(|term| {
            let done = self.objects.done(MapKind::Tree, git_id(term.as_bytes())?)?;
            git_tree.clone_from(&done.git);
            Ok::<_, MigrateError>(TreeId::from_bytes(done.reef.as_bytes()))
        })?;
        let encoding = jj_commit_to_encoding(&commit, &[], &origin).map_err(|error| {
            MigrateError::unrepresentable(format!("commit {id}"), error.to_string())
        })?;
        let reef = ObjectId::of(&encoding);
        put(self.cache, reef, &encoding)?;
        let conflicted = !commit.root_tree.is_resolved();
        if conflicted {
            self.objects.conflicted.insert(id);
        }
        let (parent_count, tree_count) = (commit.parents.len(), commit.root_tree.iter().len());
        if parent_count > 1 || tree_count > 1 {
            self.objects.merges_and_conflicts.push(CommitShape {
                id: CommitIdHex::of(&CommitId::from_bytes(id.as_bytes())),
                parents: parent_count,
                trees: tree_count,
            });
        }
        let parents: Vec<gix::ObjectId> = parents.into_iter().filter(|id| !id.is_null()).collect();
        let pair = !conflicted
            && commit_matches_origin(
                &origin,
                source.hash,
                &commit,
                &change_id,
                &parents,
                &git_tree,
            );
        let done = Done {
            reef,
            git: if pair {
                id.as_bytes().to_vec()
            } else {
                Vec::new()
            },
            size: 0,
        };
        self.finish(MapKind::Commit, id, done, origin.len())?;
        Ok(origin.len())
    }
}

pub(super) fn git_hash(kind: gix::hash::Kind) -> GitHash {
    if kind == gix::hash::Kind::Sha1 {
        GitHash::Sha1
    } else {
        GitHash::Sha256
    }
}

/// Converts every object of `plan` into `cache` and records each in `record`.
pub(super) async fn convert(
    source: &Source,
    plan: &Plan,
    cache: &ObjectCache,
    record: MigrationRecord,
    watch: &mut Watch<'_>,
) -> Result<Objects> {
    let mut writer = Writer {
        cache,
        record,
        objects: Objects::default(),
        rows: Vec::new(),
        pending: 0,
        bytes: 0,
    };
    watch.start(Step::Objects, plan.objects())?;
    for id in &plan.files {
        let bytes = writer.file(source, *id)?;
        watch.tick(bytes)?;
    }
    for id in &plan.symlinks {
        let bytes = writer.symlink(source, *id)?;
        watch.tick(bytes)?;
    }
    for id in &plan.trees {
        let bytes = writer.tree(source, *id)?;
        watch.tick(bytes)?;
    }
    for (id, predecessors) in &plan.commits {
        let bytes = writer.commit(source, *id, predecessors).await?;
        watch.tick(bytes)?;
    }
    writer.save()?;
    Ok(writer.objects)
}
