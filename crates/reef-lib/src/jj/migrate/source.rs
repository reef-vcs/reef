//! The git-backed repository as migration reads it. Nothing here writes to it. jj's git
//! backend writes as it reads (a ref and an extras row for a commit it has no row for), so
//! it is given a scratch repository inside staging that borrows the source's git objects and
//! holds a copy of the extras.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gix::objs::Kind;
use gix::objs::tree::EntryKind;
use jj_lib::backend::CommitId;
use jj_lib::git_backend::GitBackend;
use jj_lib::op_heads_store::OpHeadsStore as _;
use jj_lib::op_store::{OperationId, RootOperationData};
use jj_lib::settings::UserSettings;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;

use super::{MigrateError, Result, io_at};

/// Where the source keeps its parts, after checking that it is one migration can read.
pub(super) struct Layout {
    pub repo_path: PathBuf,
    pub git: gix::Repository,
}

impl Layout {
    pub(super) fn read(workspace_root: &Path) -> Result<Self> {
        let repo_path = workspace_root.join(".jj/repo");
        let unsupported = |reason: String| MigrateError::Unsupported {
            path: workspace_root.to_owned(),
            reason,
        };
        if !std::fs::symlink_metadata(&repo_path).is_ok_and(|found| found.is_dir()) {
            return Err(unsupported(
                "`.jj/repo` is not a directory of its own: run this in the main workspace, and \
                 replace a symlinked `.jj/repo` with the directory it names"
                    .to_owned(),
            ));
        }
        // The swap renames the git repository there.
        let kept = workspace_root.join(".jj/repo.git-backend");
        if std::fs::symlink_metadata(&kept).is_ok() {
            return Err(unsupported(
                "`.jj/repo.git-backend` is left from a restore or an unfinished migration: \
                 move it away"
                    .to_owned(),
            ));
        }
        for (file, wanted) in [
            ("store/type", GitBackend::NAME),
            ("op_store/type", SimpleOpStore::NAME),
            ("op_heads/type", SimpleOpHeadsStore::NAME),
        ] {
            let path = repo_path.join(file);
            let found = std::fs::read_to_string(&path).map_err(io_at(&path))?;
            if found != wanted {
                return Err(unsupported(format!(
                    "its {file} is `{found}`, not `{wanted}`"
                )));
            }
        }
        let store = repo_path.join("store");
        let target = store.join("git_target");
        let target = std::fs::read_to_string(&target).map_err(io_at(&target))?;
        let git_dir = store.join(&target);
        let git_dir = git_dir.canonicalize().map_err(io_at(&git_dir))?;
        let options = gix::open::Options::default().open_path_as_is(true);
        let git = gix::open_opts(&git_dir, options).map_err(MigrateError::git)?;
        if git.is_shallow().map_err(MigrateError::git)? {
            return Err(MigrateError::Shallow);
        }
        Ok(Self { repo_path, git })
    }
}

/// The source, opened for reading.
pub(super) struct Source {
    pub layout: Layout,
    pub hash: gix::hash::Kind,
    /// jj's git backend over the scratch repository.
    pub backend: GitBackend,
    /// The scratch repository, for raw objects.
    objects: gix::Repository,
    pub op_store: SimpleOpStore,
    pub op_heads: Vec<OperationId>,
    replaced: HashSet<gix::ObjectId>,
}

/// An entry of a raw git tree, with its mode as the tree spells it.
pub(super) struct RawEntry<'a> {
    pub mode: &'a [u8],
    pub name: &'a [u8],
    pub kind: EntryKind,
    pub id: gix::ObjectId,
}

/// The entries of the raw git tree `data`, in the order it holds them.
pub(super) fn parse_tree(data: &[u8], id: gix::ObjectId) -> Result<Vec<RawEntry<'_>>> {
    let malformed = || MigrateError::unrepresentable(format!("tree {id}"), "it is not a git tree");
    let mut entries = Vec::new();
    let mut rest = data;
    // gitoxide gives the type jj reads; only the raw bytes keep a mode's spelling.
    for parsed in gix::objs::TreeRefIter::from_bytes(data, id.kind()) {
        let parsed = parsed.map_err(|_| malformed())?;
        let space = rest
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(malformed)?;
        let mode = &rest[..space];
        let name_end = space + 1 + parsed.filename.len();
        let name = rest.get(space + 1..name_end).ok_or_else(malformed)?;
        rest = rest
            .get(name_end + 1 + id.kind().len_in_bytes()..)
            .ok_or_else(malformed)?;
        entries.push(RawEntry {
            mode,
            name,
            kind: parsed.mode.kind(),
            id: parsed.oid.to_owned(),
        });
    }
    Ok(entries)
}

impl Source {
    /// Opens the source through a scratch repository it creates at `scratch`.
    pub(super) async fn open(
        layout: Layout,
        scratch: &Path,
        settings: &UserSettings,
    ) -> Result<Self> {
        let hash = layout.git.object_hash();
        let git_dir = scratch.join("git");
        gix::ThreadSafeRepository::init_opts(
            &git_dir,
            gix::create::Kind::Bare,
            gix::create::Options {
                object_hash: Some(hash),
                ..Default::default()
            },
            gix::open::Options::default(),
        )
        .map_err(MigrateError::git)?;
        let objects = layout.git.objects.store_ref().path().to_owned();
        let objects = objects.canonicalize().map_err(io_at(&objects))?;
        let alternates = git_dir.join("objects/info/alternates");
        let mut line = objects.into_os_string().into_encoded_bytes();
        line.push(b'\n');
        std::fs::write(&alternates, line).map_err(io_at(&alternates))?;

        let store = scratch.join("store");
        let extra = layout.repo_path.join("store/extra");
        std::fs::create_dir_all(store.join("extra/heads")).map_err(io_at(&store))?;
        // Heads first: a table is written before the head that names it.
        copy_files(&extra.join("heads"), &store.join("extra/heads"))?;
        copy_files(&extra, &store.join("extra"))?;
        for (file, contents) in [("type", GitBackend::NAME), ("git_target", "../git")] {
            let path = store.join(file);
            std::fs::write(&path, contents).map_err(io_at(&path))?;
        }
        let git_settings = settings.git_backend_settings()?;
        let backend = GitBackend::load(&git_settings, &store).map_err(MigrateError::load)?;
        let mut objects = backend.git_repo();
        objects.object_cache_size_if_unset(64 << 20);

        let mut replaced = HashSet::new();
        let references = layout.git.references().map_err(MigrateError::git)?;
        for reference in references
            .prefixed("refs/replace/")
            .map_err(MigrateError::git)?
        {
            let reference = reference.map_err(MigrateError::git)?;
            let name = reference.name().as_bstr();
            if let Some(id) = name
                .strip_prefix(b"refs/replace/")
                .and_then(|hex| gix::ObjectId::from_hex(hex).ok())
            {
                replaced.insert(id);
            }
        }

        let op_store = SimpleOpStore::load(
            &layout.repo_path.join("op_store"),
            RootOperationData {
                root_commit_id: CommitId::from_bytes(gix::ObjectId::null(hash).as_bytes()),
            },
        );
        let op_heads = SimpleOpHeadsStore::load(&layout.repo_path.join("op_heads"))
            .get_op_heads()
            .await?;
        Ok(Self {
            layout,
            hash,
            backend,
            objects,
            op_store,
            op_heads,
            replaced,
        })
    }

    /// The bytes of the git object `id` of `kind`, checked to hash to `id`. `needed_by`
    /// says what names it, for the error when it is missing.
    pub(super) fn read(
        &self,
        id: gix::ObjectId,
        kind: Kind,
        needed_by: impl FnOnce() -> String,
    ) -> Result<Vec<u8>> {
        self.check_replaced(id)?;
        if kind == Kind::Tree && id == gix::ObjectId::empty_tree(self.hash) {
            return Ok(Vec::new());
        }
        let found = self.objects.try_find_object(id).map_err(|_| corrupt(id))?;
        let Some(mut object) = found else {
            return Err(missing(kind, id, needed_by()));
        };
        if object.kind != kind {
            return Err(MigrateError::unrepresentable(
                format!("git object {id}"),
                format!("it is a {} where a {kind} is named", object.kind),
            ));
        }
        let data = std::mem::take(&mut object.data);
        match gix::objs::compute_hash(self.hash, kind, &data) {
            Ok(found) if found == id => Ok(data),
            _ => Err(corrupt(id)),
        }
    }

    /// The size of the blob `id`, without reading it.
    pub(super) fn blob_size(
        &self,
        id: gix::ObjectId,
        needed_by: impl FnOnce() -> String,
    ) -> Result<u64> {
        self.check_replaced(id)?;
        match self.objects.try_find_header(id).map_err(|_| corrupt(id))? {
            Some(header) if header.kind() == Kind::Blob => Ok(header.size()),
            Some(header) => Err(MigrateError::unrepresentable(
                format!("git object {id}"),
                format!("it is a {} where a blob is named", header.kind()),
            )),
            None => Err(missing(Kind::Blob, id, needed_by())),
        }
    }

    fn check_replaced(&self, id: gix::ObjectId) -> Result<()> {
        if self.replaced.contains(&id) {
            return Err(MigrateError::Replaced { id: id.to_string() });
        }
        Ok(())
    }
}

fn missing(kind: Kind, id: gix::ObjectId, needed_by: String) -> MigrateError {
    MigrateError::Missing {
        object: format!("{kind} {id}"),
        needed_by,
    }
}

fn corrupt(id: gix::ObjectId) -> MigrateError {
    MigrateError::Corrupt { id: id.to_string() }
}

/// Copies the files directly in `from` to `to`, leaving lock files behind.
fn copy_files(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from).map_err(io_at(from))? {
        let entry = entry.map_err(io_at(from))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_none_or(|extension| extension != "lock") {
            std::fs::copy(&path, to.join(entry.file_name())).map_err(io_at(&path))?;
        }
    }
    Ok(())
}
