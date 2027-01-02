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

use super::{MigrateError, Result, git_command, io_at, jj_command, quoted};
use crate::jj::git_tip::reftable;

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
        // The swap renames the git repository there.
        let kept = workspace_root.join(".jj/repo.git-backend");
        let kept = std::fs::symlink_metadata(&kept).is_ok();
        if !std::fs::symlink_metadata(&repo_path).is_ok_and(|found| found.is_dir()) {
            let reason = if kept && std::fs::symlink_metadata(&repo_path).is_err() {
                "`.jj/repo` is missing and `.jj/repo.git-backend` holds the git-backed \
                 repository: rename it back to `.jj/repo`"
            } else {
                "`.jj/repo` is not a directory of its own: run this in the main workspace, and \
                 replace a symlinked `.jj/repo` with the directory it names"
            };
            return Err(unsupported(reason.to_owned()));
        }
        if kept {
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
        if reftable(&git) {
            // No command is offered: what jj has written beside such refs stops
            // `git refs migrate`.
            return Err(unsupported(
                "its git repository keeps refs as reftable, which Reef cannot read: keep \
                 it on git"
                    .to_owned(),
            ));
        }
        if git.is_shallow().map_err(MigrateError::git)? {
            return Err(MigrateError::Shallow {
                git: git_command(git.git_dir()),
            });
        }
        Ok(Self { repo_path, git })
    }
}

/// The source, opened for reading.
pub(super) struct Source {
    /// The main workspace's root.
    pub root: PathBuf,
    pub layout: Layout,
    pub hash: gix::hash::Kind,
    /// jj's git backend over the scratch repository.
    pub backend: GitBackend,
    /// The scratch repository, for raw objects.
    objects: gix::Repository,
    pub op_store: SimpleOpStore,
    pub op_heads: Vec<OperationId>,
    replaced: HashSet<gix::ObjectId>,
    /// `git` and `jj` naming the repository, to start the commands a message prints.
    git: String,
    pub jj: String,
    /// What to do about an object git does not have.
    missing: String,
}

/// An entry of a raw git tree, with its mode as the tree spells it.
pub(in crate::jj) struct RawEntry<'a> {
    pub mode: &'a [u8],
    pub name: &'a [u8],
    pub kind: EntryKind,
    pub id: gix::ObjectId,
}

/// The entries of the raw git tree `data`, in the order it holds them.
pub(in crate::jj) fn parse_tree(data: &[u8], id: gix::ObjectId) -> Result<Vec<RawEntry<'_>>> {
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
        workspace_root: &Path,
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
        let git = git_command(layout.git.git_dir());
        let jj = jj_command(workspace_root);
        let missing = missing_remedy(&layout.git, &git, &jj);
        Ok(Self {
            root: workspace_root.to_owned(),
            layout,
            hash,
            backend,
            objects,
            op_store,
            op_heads,
            replaced,
            git,
            jj,
            missing,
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
        let found = self
            .objects
            .try_find_object(id)
            .map_err(|_| self.corrupt(id))?;
        let Some(mut object) = found else {
            return Err(self.missing(kind, id, needed_by()));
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
            _ => Err(self.corrupt(id)),
        }
    }

    /// The size of the blob `id`, without reading it.
    pub(super) fn blob_size(
        &self,
        id: gix::ObjectId,
        needed_by: impl FnOnce() -> String,
    ) -> Result<u64> {
        self.check_replaced(id)?;
        let header = self.objects.try_find_header(id);
        match header.map_err(|_| self.corrupt(id))? {
            Some(header) if header.kind() == Kind::Blob => Ok(header.size()),
            Some(header) => Err(MigrateError::unrepresentable(
                format!("git object {id}"),
                format!("it is a {} where a blob is named", header.kind()),
            )),
            None => Err(self.missing(Kind::Blob, id, needed_by())),
        }
    }

    fn check_replaced(&self, id: gix::ObjectId) -> Result<()> {
        if self.replaced.contains(&id) {
            return Err(MigrateError::Replaced {
                id: id.to_string(),
                git: self.git.clone(),
            });
        }
        Ok(())
    }

    fn missing(&self, kind: Kind, id: gix::ObjectId, needed_by: String) -> MigrateError {
        MigrateError::Missing {
            object: format!("{kind} {id}"),
            needed_by,
            remedy: self.missing.clone(),
        }
    }

    fn corrupt(&self, id: gix::ObjectId) -> MigrateError {
        MigrateError::Corrupt {
            id: id.to_string(),
            git: self.git.clone(),
        }
    }
}

/// How to get an object the history names back, or to stop naming it.
fn missing_remedy(repo: &gix::Repository, git: &str, jj: &str) -> String {
    let mut fetch = Vec::new();
    let config = repo.config_snapshot();
    let remotes = config.plumbing().sections_by_name("remote");
    for section in remotes.into_iter().flatten() {
        let name = section.header().subsection_name();
        let filtered = section.value("partialclonefilter").is_some();
        if let Some(name) = name.filter(|_| filtered) {
            let name = quoted(&name.to_string()).into_owned();
            fetch.push(format!("`{git} fetch --refetch --no-filter -- {name}`"));
        }
    }
    let fetch = if fetch.is_empty() {
        "restore it".to_owned()
    } else {
        format!("fetch it with {}", fetch.join(" and "))
    };
    format!(
        "{fetch}, or, if only old operations name it, drop them and the undo history with \
         `{jj} op abandon ..@-`"
    )
}

/// The git refs of the annotated tags and of the notes: what a person has in git that the
/// migrated repository does not show.
pub(super) fn kept_in_git(git: &gix::Repository) -> Result<(Vec<String>, Vec<String>)> {
    let references = git.references().map_err(MigrateError::git)?;
    let mut tags = Vec::new();
    for reference in references
        .prefixed("refs/tags/")
        .map_err(MigrateError::git)?
    {
        // One that does not read is the survey's to report.
        let Ok(reference) = reference else {
            continue;
        };
        let annotated = reference.target().try_id().is_some_and(|id| {
            let header = git.try_find_header(id.to_owned());
            header
                .ok()
                .flatten()
                .is_some_and(|header| header.kind() == Kind::Tag)
        });
        if annotated {
            tags.push(reference.name().as_bstr().to_string());
        }
    }
    let mut notes = Vec::new();
    for reference in references
        .prefixed("refs/notes/")
        .map_err(MigrateError::git)?
    {
        // One that does not read holds no note.
        let Ok(reference) = reference else {
            continue;
        };
        notes.push(reference.name().as_bstr().to_string());
    }
    Ok((tags, notes))
}

/// Copies the bytes of the file `from` into the new file `to`, and nothing else of it:
/// `std::fs::copy` takes macOS file flags along, and a copy made immutable could not be
/// removed again.
pub(super) fn copy_contents(from: &Path, to: &Path) -> Result<()> {
    let mut source = std::fs::File::open(from).map_err(io_at(from))?;
    let mut copy = std::fs::File::create(to).map_err(io_at(to))?;
    std::io::copy(&mut source, &mut copy).map_err(io_at(to))?;
    Ok(())
}

/// Copies the files directly in `from` to `to`, leaving lock files behind.
fn copy_files(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from).map_err(io_at(from))? {
        let entry = entry.map_err(io_at(from))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_none_or(|extension| extension != "lock") {
            copy_contents(&path, &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}
