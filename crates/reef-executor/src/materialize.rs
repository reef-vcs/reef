//! Getting a job's tree (ADR 0060 decision 4): `FileService` at the job's
//! commit, through a content-addressed blob cache, into a private
//! directory, checked three times.
//!
//! Protocol 1 jobs (and `gitTree` jobs) check with git object ids:
//!
//! 1. **The listing** (`ListFiles`, recursive) must hash, as git hashes
//!    trees, to the job's `tree_id`.
//! 2. **Each blob** read (`ReadFile`) must hash, as a git blob, to the id
//!    the listing names, before it enters the cache.
//! 3. **The disk**, laid out, must hash to `tree_id` again
//!    (`[materialize] verify = "disk"`, the default).
//!
//! Protocol 2 jobs on a Reef-backend repository (`JobSpec.tree_digest` is
//! `reefTree`, ADR 0128 decision 16) check with `reef_objects` instead:
//! each file's id and size is recomputed from its bytes with the Reef
//! chunker, each symlink's id from its target, every tree is re-encoded from
//! its entries, sizes and git modes, and the root tree id must equal
//! `JobSpec.tree_id`.
//! A job whose `tree_digest` this executor does not know is refused, never
//! assumed to be git.
//!
//! Nothing is written through a link: every directory on the way is one
//! this walk created, and every file is created with `O_EXCL` and
//! `O_NOFOLLOW`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use reef_api::v1::{self, EntryType};
use reef_client::{Client, ClientError};

use reef_objects::chunk::FileWriter;
use reef_objects::git::{self, BlobHasher, GitHash, Mode, ObjectId, TreeBuilder};
use reef_objects::{Entry as ReefTreeEntry, EntryValue, Kind as ReefKind, Object as ReefObject};
use reef_objects::{GitMode, ObjectId as ReefObjectId, Tree as ReefTree};

use crate::config::Verify;

/// Blobs read at once.
const CONCURRENT_READS: usize = 8;

/// The largest `reef-checks.toml` read.
const MAX_CHECKS_FILE: u64 = 1 << 20;

/// The API revision from which `ListFiles` takes `include_directories`.
const GIT_MODE_REVISION: u32 = 82;

/// Why a tree could not be materialized. Each names its step, which
/// `CompleteJob(FAILED)`'s message carries.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MaterializeError {
    /// The job names a tree with no commit.
    #[error(
        "this job names a tree with no commit; submit it with a revision (`reef job submit -r`), which an executor can read"
    )]
    NoCommit,
    /// The listing is not the job's tree.
    #[error("listing: {0}")]
    Listing(String),
    /// A blob is not what the listing names.
    #[error("blob: {0}")]
    Blob(String),
    /// What was laid out is not the job's tree.
    #[error("disk check: {0}")]
    Disk(String),
    /// The daemon refused a read.
    #[error("reading the tree: {0}")]
    Daemon(#[from] ClientError),
    /// The job's directory or the cache could not be written.
    #[error("laying out the tree: {0}")]
    Io(#[from] std::io::Error),
}

/// The executor's verified blobs: `<dir>/<2 hex>/<38 hex>`, shared by
/// every job and repository, bounded by `[materialize] cache_size`.
#[derive(Debug)]
pub struct BlobCache {
    dir: PathBuf,
    bound: u64,
    /// Jobs read under the read lock; eviction takes the write lock, so a
    /// blob a job is about to copy is never removed under it.
    lock: tokio::sync::RwLock<()>,
}

impl BlobCache {
    /// The cache in `dir`, created if missing.
    pub fn new(dir: PathBuf, bound: u64) -> std::io::Result<BlobCache> {
        std::fs::create_dir_all(dir.join("tmp"))?;
        Ok(BlobCache {
            dir,
            bound,
            lock: tokio::sync::RwLock::new(()),
        })
    }

    fn path(&self, id: &ObjectId) -> PathBuf {
        self.path_hex(&git::hex(id))
    }

    fn path_hex(&self, hex: &str) -> PathBuf {
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    /// Removes the least recently used blobs until the cache is under its
    /// bound. Returns the bytes removed.
    pub async fn evict(&self) -> std::io::Result<u64> {
        let _guard = self.lock.write().await;
        let dir = self.dir.clone();
        let bound = self.bound;
        tokio::task::spawn_blocking(move || evict_in(&dir, bound))
            .await
            .map_err(std::io::Error::other)?
    }
}

fn evict_in(dir: &Path, bound: u64) -> std::io::Result<u64> {
    let mut blobs = Vec::new();
    let mut total = 0u64;
    for shard in std::fs::read_dir(dir)? {
        let shard = shard?;
        if shard.file_name() == "tmp" || !shard.file_type()?.is_dir() {
            continue;
        }
        for blob in std::fs::read_dir(shard.path())? {
            let blob = blob?;
            let meta = blob.metadata()?;
            total += meta.len();
            blobs.push((meta.modified()?, meta.len(), blob.path()));
        }
    }
    let mut removed = 0;
    if total <= bound {
        return Ok(0);
    }
    blobs.sort();
    for (_, size, path) in blobs {
        if total <= bound {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= size;
            removed += size;
        }
    }
    Ok(removed)
}

/// A materialized tree.
#[derive(Debug, Clone)]
pub struct Tree {
    /// The directory it is laid out in.
    pub dir: PathBuf,
    /// Entries laid out.
    pub entries: usize,
    /// Bytes of its blobs.
    pub bytes: u64,
    /// Blobs read from the daemon (the rest came from the cache).
    pub fetched: usize,
    /// Bytes read from the daemon.
    pub fetched_bytes: u64,
    /// Which checks ran.
    pub verify: Verify,
    /// The tree's `reef-checks.toml`, if it has one as a regular file.
    pub checks_file: Option<Vec<u8>>,
}

struct Entry {
    path: String,
    mode: Mode,
    id: ObjectId,
}

/// Reads the job's tree into `into` (which must not exist), checked.
/// `progress` is called with blobs done and the total to fetch. The job's
/// `tree_digest` selects the checks; an unknown key is refused.
pub async fn materialize(
    client: &Client,
    repo: &str,
    spec: &v1::JobSpec,
    into: &Path,
    cache: &BlobCache,
    verify: Verify,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<Tree, MaterializeError> {
    match spec.tree_digest.as_str() {
        // An empty key is a job from a daemon before the field: protocol 1
        // jobs were always git trees.
        "" | "gitTree" => materialize_git(client, repo, spec, into, cache, verify, progress).await,
        "reefTree" => materialize_reef(client, repo, spec, into, cache, verify, progress).await,
        other => Err(MaterializeError::Listing(format!(
            "the job's tree_digest {other:?} is not one this executor can verify (gitTree or reefTree)"
        ))),
    }
}

/// [`materialize`] for a git-tree job.
#[allow(clippy::too_many_lines)]
async fn materialize_git(
    client: &Client,
    repo: &str,
    spec: &v1::JobSpec,
    into: &Path,
    cache: &BlobCache,
    verify: Verify,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<Tree, MaterializeError> {
    if spec.commit_id.is_empty() {
        return Err(MaterializeError::NoCommit);
    }
    // 1. The listing, checked against the tree id.
    let listing = client
        .list_files(v1::ListFilesRequest {
            repo: repo.to_owned(),
            revision: spec.commit_id.clone(),
            recursive: true,
            skip_snapshot: true,
            ..v1::ListFilesRequest::default()
        })
        .await?;
    if !listing.commit_id.is_empty() && listing.commit_id != spec.commit_id {
        return Err(MaterializeError::Listing(format!(
            "the daemon listed commit {}, not the job's {}",
            listing.commit_id, spec.commit_id
        )));
    }
    let mut entries = Vec::with_capacity(listing.entries.len());
    let mut builder = TreeBuilder::new(GitHash::Sha1);
    for entry in listing.entries {
        let mode = match entry.r#type() {
            EntryType::File => Mode::File,
            EntryType::Executable => Mode::Executable,
            EntryType::Symlink => Mode::Symlink,
            EntryType::Submodule => Mode::Submodule,
            EntryType::Directory => continue,
            EntryType::Conflict => {
                return Err(MaterializeError::Listing(format!(
                    "{} is conflicted; a conflicted tree has no git tree id to check",
                    entry.path
                )));
            }
            EntryType::Unspecified => {
                return Err(MaterializeError::Listing(format!(
                    "{} has no entry type",
                    entry.path
                )));
            }
        };
        let id = git::parse_hex(&entry.file_id)
            .map_err(|error| MaterializeError::Listing(format!("{}: {error}", entry.path)))?;
        builder
            .add(&entry.path, mode, id.clone())
            .map_err(|error| MaterializeError::Listing(error.to_string()))?;
        entries.push(Entry {
            path: entry.path,
            mode,
            id,
        });
    }
    let listed = builder
        .finish()
        .map_err(|error| MaterializeError::Listing(error.to_string()))?;
    if git::hex(&listed) != spec.tree_id {
        return Err(MaterializeError::Listing(format!(
            "the entries hash to tree {}, not the job's {}",
            git::hex(&listed),
            spec.tree_id
        )));
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    let _guard = cache.lock.read().await;
    // 2. Each blob not in the cache, checked before it enters.
    let mut wanted: BTreeMap<ObjectId, String> = BTreeMap::new();
    for entry in &entries {
        if entry.mode != Mode::Submodule && !cache.path(&entry.id).exists() {
            wanted
                .entry(entry.id.clone())
                .or_insert_with(|| entry.path.clone());
        }
    }
    let total = wanted.len() as u64;
    progress(0, total);
    let mut fetched_bytes = 0u64;
    let mut done = 0u64;
    let commit = spec.commit_id.as_str();
    let fetches: Vec<_> = wanted
        .iter()
        .map(|(id, path)| fetch(client, repo, commit, path, id.clone(), cache))
        .collect();
    let mut reads = futures::stream::iter(fetches).buffer_unordered(CONCURRENT_READS);
    while let Some(read) = reads.next().await {
        fetched_bytes += read?;
        done += 1;
        progress(done, total);
    }
    drop(reads);

    // 3. The layout, then the disk check.
    let into = into.to_owned();
    let dir = into.clone();
    let blob_paths: Vec<(String, Mode, ObjectId, PathBuf)> = entries
        .iter()
        .map(|e| (e.path.clone(), e.mode, e.id.clone(), cache.path(&e.id)))
        .collect();
    let tree_id = spec.tree_id.clone();
    let (bytes, checks_file) =
        tokio::task::spawn_blocking(move || -> Result<_, MaterializeError> {
            let laid = lay_out(&dir, &blob_paths)?;
            if verify == Verify::Disk {
                let submodules: Vec<(String, ObjectId)> = blob_paths
                    .iter()
                    .filter(|(_, mode, _, _)| *mode == Mode::Submodule)
                    .map(|(path, _, id, _)| (path.clone(), id.clone()))
                    .collect();
                let disk = git::disk_tree_id(GitHash::Sha1, &dir, &submodules)?
                    .map_err(|error| MaterializeError::Disk(error.to_string()))?;
                if git::hex(&disk) != tree_id {
                    return Err(MaterializeError::Disk(format!(
                        "the laid-out directory hashes to tree {}, not the job's {tree_id}",
                        git::hex(&disk)
                    )));
                }
            }
            Ok(laid)
        })
        .await
        .map_err(|error| MaterializeError::Io(std::io::Error::other(error)))??;
    Ok(Tree {
        dir: into,
        entries: entries.len(),
        bytes,
        fetched: wanted.len(),
        fetched_bytes,
        verify,
        checks_file,
    })
}

/// Reads one blob into the cache; the bytes read.
async fn fetch(
    client: &Client,
    repo: &str,
    commit: &str,
    path: &str,
    id: ObjectId,
    cache: &BlobCache,
) -> Result<u64, MaterializeError> {
    let hex = git::hex(&id);
    let mut file = tempfile::NamedTempFile::new_in(cache.dir.join("tmp"))?;
    let mut hasher: Option<BlobHasher> = None;
    let mut offset = 0u64;
    let mut size = 0u64;
    loop {
        let read = client
            .read_file(v1::ReadFileRequest {
                repo: repo.to_owned(),
                revision: commit.to_owned(),
                path: path.to_owned(),
                skip_snapshot: true,
                offset,
                ..v1::ReadFileRequest::default()
            })
            .await?;
        if read.commit_id != commit {
            return Err(MaterializeError::Blob(format!(
                "{path}: the daemon read commit {}, not {commit}",
                read.commit_id
            )));
        }
        if let Some(entry) = &read.entry
            && !entry.file_id.is_empty()
            && entry.file_id != hex
        {
            return Err(MaterializeError::Blob(format!(
                "{path}: the daemon read blob {}, not the listed {hex}",
                entry.file_id
            )));
        }
        let hasher = hasher.get_or_insert_with(|| {
            size = read.size;
            BlobHasher::new(GitHash::Sha1, read.size)
        });
        hasher.update(&read.content);
        file.write_all(&read.content)?;
        offset += read.content.len() as u64;
        if offset >= size || read.content.is_empty() {
            break;
        }
    }
    if offset != size {
        return Err(MaterializeError::Blob(format!(
            "{path}: read {offset} bytes of {size}"
        )));
    }
    let got = hasher
        .unwrap_or_else(|| BlobHasher::new(GitHash::Sha1, 0))
        .finish(path)
        .map_err(|error| MaterializeError::Blob(error.to_string()))?;
    if got != id {
        return Err(MaterializeError::Blob(format!(
            "{path}: the bytes read hash to {}, not the listed {hex}",
            git::hex(&got)
        )));
    }
    let target = cache.path(&id);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    file.flush()?;
    file.persist(&target).map_err(|error| error.error)?;
    Ok(size)
}

/// Lays the entries out under `dir` from the cache. Returns the blobs'
/// bytes and the tree's `reef-checks.toml`.
fn lay_out(
    dir: &Path,
    entries: &[(String, Mode, ObjectId, PathBuf)],
) -> Result<(u64, Option<Vec<u8>>), MaterializeError> {
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    let mut made: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut bytes = 0u64;
    let mut checks_file = None;
    let now = std::time::SystemTime::now();
    for (path, mode, _, blob) in entries {
        // Parents: created here, so none is a link.
        let components: Vec<&str> = path.split('/').collect();
        let mut parent = String::new();
        for component in &components[..components.len() - 1] {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            if made.insert(parent.clone()) {
                std::fs::DirBuilder::new()
                    .mode(0o755)
                    .create(dir.join(&parent))?;
            }
        }
        let target = dir.join(path);
        match mode {
            Mode::Submodule => {
                std::fs::DirBuilder::new().mode(0o755).create(&target)?;
                made.insert(path.clone());
            }
            Mode::Symlink => {
                let link = std::fs::read(blob)?;
                bytes += link.len() as u64;
                std::os::unix::fs::symlink(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&link),
                    &target,
                )?;
                touch(blob, now);
            }
            Mode::File | Mode::Executable => {
                let permissions = if *mode == Mode::Executable {
                    0o755
                } else {
                    0o644
                };
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(permissions)
                    .open(&target)?;
                let mut source = std::fs::File::open(blob)?;
                bytes += std::io::copy(&mut source, &mut out)?;
                out.set_permissions(std::fs::Permissions::from_mode(permissions))?;
                touch(blob, now);
                if path == crate::CHECKS_FILE && out.metadata()?.len() <= MAX_CHECKS_FILE {
                    checks_file = Some(std::fs::read(&target)?);
                }
            }
        }
    }
    Ok((bytes, checks_file))
}

/// Marks a cache file used, for eviction.
fn touch(path: &Path, now: std::time::SystemTime) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(now);
    }
}

/// A Reef tree entry's value, as [`materialize_reef`] verifies it.
#[derive(Clone, Debug)]
enum ReefValue {
    /// A regular or executable file: its content id and verified size.
    File {
        id: ReefObjectId,
        executable: bool,
        size: u64,
    },
    /// A symlink: its symlink-object id.
    Symlink(ReefObjectId),
    /// A git submodule: the commit id bytes jj holds.
    Submodule(Vec<u8>),
    /// A directory. A listing from a daemon before [`GIT_MODE_REVISION`]
    /// holds none; its directories are only in the paths.
    Directory,
}

/// One entry of a Reef tree, before or after it is laid out.
#[derive(Clone, Debug)]
struct ReefEntry {
    path: String,
    value: ReefValue,
    /// The mode the Reef tree holds, when not the usual spelling; empty
    /// otherwise. The daemon's word until [`reef_tree_id`] checks it.
    git_mode: String,
}

/// The bytes of a Reef symlink object.
fn reef_symlink_id(target: &[u8]) -> ReefObjectId {
    let mut encoding = Vec::with_capacity(1 + target.len());
    encoding.push(ReefKind::Symlink.byte());
    encoding.extend_from_slice(target);
    ReefObjectId::of(&encoding)
}

/// Decodes lowercase hex.
fn decode_lower_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let nibble = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
        out.push((nibble(pair[0]) << 4) | nibble(pair[1]));
    }
    Some(out)
}

/// A 64-hex Reef object id.
fn parse_reef_id(text: &str, path: &str) -> Result<ReefObjectId, MaterializeError> {
    let bytes = decode_lower_hex(text).filter(|bytes| bytes.len() == 32);
    let Some(bytes) = bytes else {
        return Err(MaterializeError::Listing(format!(
            "{path}: {text:?} is not a 64-hex Reef object id"
        )));
    };
    ReefObjectId::from_bytes(&bytes)
        .map_err(|error| MaterializeError::Listing(format!("{path}: {error}")))
}

/// A submodule's commit id: 40 or 64 lowercase hex, decoded.
fn parse_submodule_id(text: &str, path: &str) -> Result<Vec<u8>, MaterializeError> {
    let bytes = decode_lower_hex(text).filter(|bytes| bytes.len() == 20 || bytes.len() == 32);
    bytes.ok_or_else(|| {
        MaterializeError::Listing(format!(
            "{path}: submodule id {text:?} is not 40 or 64 lowercase hex digits"
        ))
    })
}

/// Refuses any Reef listing path whose components `reef_objects::git::components`
/// refuses: empty, `.`, `..`, `.git` in any case, or NUL. Called before the
/// cache or job directory is touched.
fn check_reef_paths(entries: &[ReefEntry]) -> Result<(), MaterializeError> {
    for entry in entries {
        git::components(&entry.path)
            .map_err(|error| MaterializeError::Listing(format!("{}: {error}", entry.path)))?;
    }
    Ok(())
}

/// A directory tree node, for re-encoding a Reef tree from its listing.
enum ReefNode {
    Leaf(usize),
    /// A directory's children, and its own listing entry if it has one.
    Dir(BTreeMap<String, ReefNode>, Option<usize>),
}

/// The root tree id of `entries`, encoded as Reef trees (ADR 0128
/// decision 2): every directory's entries in strict byte order of name. A
/// `git_mode` the decoder would refuse for its entry is an error.
fn reef_tree_id(entries: &[ReefEntry]) -> Result<ReefObjectId, String> {
    fn encode(
        map: &BTreeMap<String, ReefNode>,
        entries: &[ReefEntry],
    ) -> Result<ReefObjectId, String> {
        let mut tree_entries = Vec::with_capacity(map.len());
        for (name, node) in map {
            let (value, listed) = match node {
                ReefNode::Leaf(index) => {
                    let value = match &entries[*index].value {
                        ReefValue::File {
                            id,
                            executable,
                            size,
                        } => EntryValue::File {
                            id: *id,
                            executable: *executable,
                            size: *size,
                        },
                        ReefValue::Symlink(id) => EntryValue::Symlink(*id),
                        ReefValue::Submodule(bytes) => EntryValue::GitSubmodule(bytes.as_slice()),
                        ReefValue::Directory => EntryValue::Tree(ReefObjectId::EMPTY_TREE),
                    };
                    (value, Some(*index))
                }
                ReefNode::Dir(children, listed) => {
                    (EntryValue::Tree(encode(children, entries)?), *listed)
                }
            };
            let git_mode = listed
                .map(|index| &entries[index])
                .filter(|entry| !entry.git_mode.is_empty())
                .map(|entry| {
                    GitMode::new(&value, entry.git_mode.as_bytes()).map_err(|error| {
                        format!("{}: git_mode {:?}: {error}", entry.path, entry.git_mode)
                    })
                })
                .transpose()?;
            tree_entries.push(ReefTreeEntry {
                name: name.as_str(),
                value,
                git_mode,
            });
        }
        let mut encoding = Vec::new();
        ReefObject::Tree(ReefTree {
            entries: tree_entries,
        })
        .encode(&mut encoding);
        Ok(ReefObjectId::of(&encoding))
    }

    let mut root: BTreeMap<String, ReefNode> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let clash = || {
            format!(
                "{}: a path component is both a file and a directory",
                entry.path
            )
        };
        let parts: Vec<&str> = entry.path.split('/').collect();
        let mut dir = &mut root;
        for part in &parts[..parts.len() - 1] {
            let node = dir
                .entry((*part).to_owned())
                .or_insert_with(|| ReefNode::Dir(BTreeMap::new(), None));
            let ReefNode::Dir(children, _) = node else {
                return Err(clash());
            };
            dir = children;
        }
        let name = parts[parts.len() - 1].to_owned();
        let duplicate = if matches!(entry.value, ReefValue::Directory) {
            let node = dir
                .entry(name)
                .or_insert_with(|| ReefNode::Dir(BTreeMap::new(), None));
            let ReefNode::Dir(_, listed) = node else {
                return Err(clash());
            };
            listed.replace(index).is_some()
        } else {
            dir.insert(name, ReefNode::Leaf(index)).is_some()
        };
        if duplicate {
            return Err(format!("{}: duplicate entry path", entry.path));
        }
    }
    encode(&root, entries)
}

/// What a listing that does not hash to its tree may mean: a daemon that
/// ignored `include_directories` sent no git modes.
async fn older_daemon(client: &Client) -> Option<String> {
    let status = client.daemon_status(true).await.ok()?;
    (status.api_revision < GIT_MODE_REVISION).then(|| {
        format!(
            "; the daemon's API revision is {}, and a tree with unusual git file modes needs {GIT_MODE_REVISION}: upgrade the daemon",
            status.api_revision
        )
    })
}

/// [`materialize`] for a Reef-tree job (protocol 2): verifies each file's
/// id and size with the Reef chunker, each symlink's id from its target,
/// and the tree against `JobSpec.tree_id` with `reef_objects`.
#[allow(clippy::too_many_lines)]
async fn materialize_reef(
    client: &Client,
    repo: &str,
    spec: &v1::JobSpec,
    into: &Path,
    cache: &BlobCache,
    verify: Verify,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<Tree, MaterializeError> {
    if spec.commit_id.is_empty() {
        return Err(MaterializeError::NoCommit);
    }
    let listing = client
        .list_files(v1::ListFilesRequest {
            repo: repo.to_owned(),
            revision: spec.commit_id.clone(),
            recursive: true,
            include_directories: true,
            skip_snapshot: true,
            ..v1::ListFilesRequest::default()
        })
        .await?;
    if !listing.commit_id.is_empty() && listing.commit_id != spec.commit_id {
        return Err(MaterializeError::Listing(format!(
            "the daemon listed commit {}, not the job's {}",
            listing.commit_id, spec.commit_id
        )));
    }
    let mut entries = Vec::with_capacity(listing.entries.len());
    for entry in listing.entries {
        let value = match entry.r#type() {
            EntryType::File => ReefValue::File {
                id: parse_reef_id(&entry.file_id, &entry.path)?,
                executable: false,
                size: 0,
            },
            EntryType::Executable => ReefValue::File {
                id: parse_reef_id(&entry.file_id, &entry.path)?,
                executable: true,
                size: 0,
            },
            EntryType::Symlink => ReefValue::Symlink(parse_reef_id(&entry.file_id, &entry.path)?),
            EntryType::Submodule => {
                ReefValue::Submodule(parse_submodule_id(&entry.file_id, &entry.path)?)
            }
            EntryType::Directory => ReefValue::Directory,
            EntryType::Conflict => {
                return Err(MaterializeError::Listing(format!(
                    "{} is conflicted; a conflicted tree has no single Reef tree id to check",
                    entry.path
                )));
            }
            EntryType::Unspecified => {
                return Err(MaterializeError::Listing(format!(
                    "{} has no entry type",
                    entry.path
                )));
            }
        };
        entries.push(ReefEntry {
            path: entry.path,
            value,
            git_mode: entry.git_mode,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    check_reef_paths(&entries)?;

    let _guard = cache.lock.read().await;
    // Cached files are re-hashed for their size and id; the rest are
    // fetched and verified before they enter the cache.
    let mut sizes: BTreeMap<ReefObjectId, u64> = BTreeMap::new();
    let mut wanted: BTreeMap<ReefObjectId, (String, bool)> = BTreeMap::new();
    for entry in &entries {
        match &entry.value {
            ReefValue::File { id, .. } => {
                let path = cache.path_hex(&id.hex());
                if path.exists() {
                    let (got, size) = reef_objects::chunk::file_id(std::fs::File::open(&path)?)?;
                    if got != *id {
                        return Err(MaterializeError::Blob(format!(
                            "{}: the cached bytes hash to {}, not the listed {}",
                            entry.path,
                            got.hex(),
                            id.hex()
                        )));
                    }
                    sizes.insert(*id, size);
                } else {
                    wanted
                        .entry(*id)
                        .or_insert_with(|| (entry.path.clone(), false));
                }
            }
            ReefValue::Symlink(id) => {
                let path = cache.path_hex(&id.hex());
                if path.exists() {
                    let bytes = std::fs::read(&path)?;
                    let got = reef_symlink_id(&bytes);
                    if got != *id {
                        return Err(MaterializeError::Blob(format!(
                            "{}: the cached symlink bytes hash to {}, not the listed {}",
                            entry.path,
                            got.hex(),
                            id.hex()
                        )));
                    }
                } else {
                    wanted
                        .entry(*id)
                        .or_insert_with(|| (entry.path.clone(), true));
                }
            }
            ReefValue::Submodule(_) | ReefValue::Directory => {}
        }
    }
    let total = u64::try_from(wanted.len()).unwrap_or(u64::MAX);
    progress(0, total);
    let mut fetched_bytes = 0u64;
    let mut done = 0u64;
    let commit = spec.commit_id.as_str();
    let fetches: Vec<_> = wanted
        .iter()
        .map(|(id, (path, symlink))| fetch_reef(client, repo, commit, path, *id, *symlink, cache))
        .collect();
    let mut reads = futures::stream::iter(fetches).buffer_unordered(CONCURRENT_READS);
    while let Some(read) = reads.next().await {
        let (id, size, symlink) = read?;
        fetched_bytes += size;
        done += 1;
        progress(done, total);
        if !symlink {
            sizes.insert(id, size);
        }
    }
    drop(reads);

    for entry in &mut entries {
        if let ReefValue::File { id, size, .. } = &mut entry.value {
            *size = sizes.get(id).copied().ok_or_else(|| {
                MaterializeError::Listing(format!("{}: no verified size", entry.path))
            })?;
        }
    }
    let root = reef_tree_id(&entries).map_err(MaterializeError::Listing)?;
    if root.hex() != spec.tree_id {
        return Err(MaterializeError::Listing(format!(
            "the entries hash to tree {}, not the job's {}{}",
            root.hex(),
            spec.tree_id,
            older_daemon(client).await.unwrap_or_default()
        )));
    }

    let into = into.to_owned();
    let dir = into.clone();
    let layout_entries: Vec<(ReefEntry, Option<PathBuf>)> = entries
        .iter()
        .map(|entry| {
            let blob = match &entry.value {
                ReefValue::File { id, .. } | ReefValue::Symlink(id) => {
                    Some(cache.path_hex(&id.hex()))
                }
                ReefValue::Submodule(_) | ReefValue::Directory => None,
            };
            (entry.clone(), blob)
        })
        .collect();
    let tree_id = spec.tree_id.clone();
    let (bytes, checks_file) =
        tokio::task::spawn_blocking(move || -> Result<_, MaterializeError> {
            let laid = lay_out_reef(&dir, &layout_entries)?;
            if verify == Verify::Disk {
                verify_reef_disk(&dir, &layout_entries, &tree_id)?;
            }
            Ok(laid)
        })
        .await
        .map_err(|error| MaterializeError::Io(std::io::Error::other(error)))??;
    Ok(Tree {
        dir: into,
        entries: entries
            .iter()
            .filter(|entry| !matches!(entry.value, ReefValue::Directory))
            .count(),
        bytes,
        fetched: wanted.len(),
        fetched_bytes,
        verify,
        checks_file,
    })
}

/// Reads one Reef file or symlink into the cache, checking its id and size
/// with `reef_objects`. Returns the id, the verified size and whether it is
/// a symlink.
async fn fetch_reef(
    client: &Client,
    repo: &str,
    commit: &str,
    path: &str,
    id: ReefObjectId,
    symlink: bool,
    cache: &BlobCache,
) -> Result<(ReefObjectId, u64, bool), MaterializeError> {
    let hex = id.hex();
    let mut file = tempfile::NamedTempFile::new_in(cache.dir.join("tmp"))?;
    let mut writer = FileWriter::<_, std::io::Error>::new(|_id, _encoding| Ok(()));
    let mut link_bytes = Vec::new();
    let mut offset = 0u64;
    let mut size = 0u64;
    loop {
        let read = client
            .read_file(v1::ReadFileRequest {
                repo: repo.to_owned(),
                revision: commit.to_owned(),
                path: path.to_owned(),
                skip_snapshot: true,
                offset,
                ..v1::ReadFileRequest::default()
            })
            .await?;
        if read.commit_id != commit {
            return Err(MaterializeError::Blob(format!(
                "{path}: the daemon read commit {}, not {commit}",
                read.commit_id
            )));
        }
        if let Some(entry) = &read.entry
            && !entry.file_id.is_empty()
            && entry.file_id != hex
        {
            return Err(MaterializeError::Blob(format!(
                "{path}: the daemon read object {}, not the listed {hex}",
                entry.file_id
            )));
        }
        if offset == 0 {
            size = read.size;
        }
        if symlink {
            link_bytes.extend_from_slice(&read.content);
        } else {
            writer.write(&read.content)?;
        }
        file.write_all(&read.content)?;
        offset += read.content.len() as u64;
        if offset >= size || read.content.is_empty() {
            break;
        }
    }
    if offset != size {
        return Err(MaterializeError::Blob(format!(
            "{path}: read {offset} bytes of {size}"
        )));
    }
    if symlink {
        let got = reef_symlink_id(&link_bytes);
        if got != id {
            return Err(MaterializeError::Blob(format!(
                "{path}: the symlink read hashes to {}, not the listed {hex}",
                got.hex()
            )));
        }
    } else {
        let (got, computed_size) = writer.finish()?;
        if computed_size != size {
            return Err(MaterializeError::Blob(format!(
                "{path}: the bytes read have size {computed_size}, not the listed {size}"
            )));
        }
        if got != id {
            return Err(MaterializeError::Blob(format!(
                "{path}: the bytes read hash to {}, not the listed {hex}",
                got.hex()
            )));
        }
    }
    let target = cache.path_hex(&hex);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    file.flush()?;
    file.persist(&target).map_err(|error| error.error)?;
    Ok((id, size, symlink))
}

/// Lays out verified Reef entries under `dir`. Returns the files' bytes and
/// the tree's `reef-checks.toml`.
fn lay_out_reef(
    dir: &Path,
    entries: &[(ReefEntry, Option<PathBuf>)],
) -> Result<(u64, Option<Vec<u8>>), MaterializeError> {
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    let mut made: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut bytes = 0u64;
    let mut checks_file = None;
    let now = std::time::SystemTime::now();
    for (ReefEntry { path, value, .. }, blob) in entries {
        let components: Vec<&str> = path.split('/').collect();
        let mut parent = String::new();
        for component in &components[..components.len() - 1] {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            if made.insert(parent.clone()) {
                std::fs::DirBuilder::new()
                    .mode(0o755)
                    .create(dir.join(&parent))?;
            }
        }
        let target = dir.join(path);
        match value {
            ReefValue::Submodule(_) => {
                std::fs::DirBuilder::new().mode(0o755).create(&target)?;
                made.insert(path.clone());
            }
            ReefValue::Directory => {
                if made.insert(path.clone()) {
                    std::fs::DirBuilder::new().mode(0o755).create(&target)?;
                }
            }
            ReefValue::Symlink(_) => {
                let blob = blob
                    .as_ref()
                    .ok_or_else(|| MaterializeError::Io(std::io::Error::other("no blob path")))?;
                let link = std::fs::read(blob)?;
                bytes += link.len() as u64;
                std::os::unix::fs::symlink(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&link),
                    &target,
                )?;
                touch(blob, now);
            }
            ReefValue::File { executable, .. } => {
                let blob = blob
                    .as_ref()
                    .ok_or_else(|| MaterializeError::Io(std::io::Error::other("no blob path")))?;
                let permissions = if *executable { 0o755 } else { 0o644 };
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(permissions)
                    .open(&target)?;
                let mut source = std::fs::File::open(blob)?;
                bytes += std::io::copy(&mut source, &mut out)?;
                out.set_permissions(std::fs::Permissions::from_mode(permissions))?;
                touch(blob, now);
                if path == crate::CHECKS_FILE && out.metadata()?.len() <= MAX_CHECKS_FILE {
                    checks_file = Some(std::fs::read(&target)?);
                }
            }
        }
    }
    Ok((bytes, checks_file))
}

/// Opens a file the directory read called regular, refusing it if it no
/// longer is one ([`git::open_regular_file`]).
fn open_listed_file(
    on_disk: &Path,
    path: &str,
) -> Result<(std::fs::File, std::fs::Metadata), MaterializeError> {
    git::open_regular_file(on_disk)?.ok_or_else(|| {
        MaterializeError::Disk(format!("{path}: the disk entry is not a regular file"))
    })
}

/// Checks the laid-out Reef tree on disk the way git's `disk_tree_id`
/// walks it: every file's id and size and every symlink's id are
/// recomputed from disk without following links, a file's executable bit
/// comes from its mode on disk, every directory or file the listing does
/// not name is refused, and the tree re-encoded from the disk entries must
/// equal `tree_id`.
#[expect(
    clippy::too_many_lines,
    reason = "one disk walk that checks each entry kind and extra entries"
)]
fn verify_reef_disk(
    dir: &Path,
    entries: &[(ReefEntry, Option<PathBuf>)],
    tree_id: &str,
) -> Result<(), MaterializeError> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut expected: BTreeMap<&str, &ReefEntry> = entries
        .iter()
        .map(|(entry, _)| (entry.path.as_str(), entry))
        .collect();
    let mut expected_dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (entry, _) in entries {
        let parts: Vec<&str> = entry.path.split('/').collect();
        let mut prefix = String::new();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            expected_dirs.insert(prefix.clone());
        }
    }
    let mut disk_entries = Vec::with_capacity(entries.len());
    let mut stack = vec![(dir.to_owned(), String::new())];
    while let Some((current, prefix)) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let name = entry.file_name();
            let Ok(name) = std::str::from_utf8(name.as_bytes()) else {
                return Err(MaterializeError::Disk(format!(
                    "a name under {prefix:?} is not UTF-8"
                )));
            };
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                let Some(listed) = expected.remove(path.as_str()) else {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the disk holds a symlink the listing does not name"
                    )));
                };
                let ReefValue::Symlink(id) = &listed.value else {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the disk has a symlink where the listing does not"
                    )));
                };
                let link = std::fs::read_link(entry.path())?;
                let got = reef_symlink_id(link.as_os_str().as_bytes());
                if got != *id {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the laid-out symlink hashes to {}, not the listed {}",
                        got.hex(),
                        id.hex()
                    )));
                }
                disk_entries.push(ReefEntry {
                    path,
                    value: ReefValue::Symlink(got),
                    git_mode: listed.git_mode.clone(),
                });
            } else if file_type.is_file() {
                let Some(listed) = expected.remove(path.as_str()) else {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the disk holds a file the listing does not name"
                    )));
                };
                let ReefValue::File { id, .. } = &listed.value else {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the disk has a file where the listing does not"
                    )));
                };
                let (file, meta) = open_listed_file(&entry.path(), &path)?;
                let (got, size) = reef_objects::chunk::file_id(file)?;
                if got != *id {
                    return Err(MaterializeError::Disk(format!(
                        "{path}: the laid-out bytes hash to {}, not the listed {}",
                        got.hex(),
                        id.hex()
                    )));
                }
                let executable = meta.permissions().mode() & 0o111 != 0;
                disk_entries.push(ReefEntry {
                    path,
                    value: ReefValue::File {
                        id: *id,
                        executable,
                        size,
                    },
                    git_mode: listed.git_mode.clone(),
                });
            } else if file_type.is_dir() {
                match expected.remove(path.as_str()) {
                    Some(
                        listed @ ReefEntry {
                            value: ReefValue::Submodule(_),
                            ..
                        },
                    ) => {
                        let mut children = std::fs::read_dir(entry.path())?;
                        if children.next().is_some() {
                            return Err(MaterializeError::Disk(format!(
                                "{path}: the submodule directory is not empty"
                            )));
                        }
                        disk_entries.push(listed.clone());
                    }
                    Some(
                        listed @ ReefEntry {
                            value: ReefValue::Directory,
                            ..
                        },
                    ) => {
                        disk_entries.push(listed.clone());
                        stack.push((entry.path(), path));
                    }
                    Some(_) => {
                        return Err(MaterializeError::Disk(format!(
                            "{path}: the disk has a directory where the listing does not"
                        )));
                    }
                    None => {
                        if !expected_dirs.contains(&path) {
                            return Err(MaterializeError::Disk(format!(
                                "{path}: the disk holds a directory the listing does not name"
                            )));
                        }
                        stack.push((entry.path(), path));
                    }
                }
            } else {
                return Err(MaterializeError::Disk(format!(
                    "{path}: the disk holds an entry that is not a file, directory or symlink"
                )));
            }
        }
    }
    if !expected.is_empty() {
        let missing: Vec<&str> = expected.keys().copied().collect();
        return Err(MaterializeError::Disk(format!(
            "the disk is missing {}",
            missing.join(", ")
        )));
    }
    let disk = reef_tree_id(&disk_entries).map_err(MaterializeError::Disk)?;
    if disk.hex() != tree_id {
        return Err(MaterializeError::Disk(format!(
            "the laid-out directory hashes to tree {}, not the job's {tree_id}",
            disk.hex()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use reef_api::v1::daemon_service_server::{DaemonService, DaemonServiceServer};
    use reef_api::v1::file_service_server::{FileService, FileServiceServer};
    use tokio_stream::wrappers::UnixListenerStream;
    use tonic::{Request, Response, Status};

    use super::*;

    /// A daemon whose one commit lists `entries`, whatever they are, and
    /// serves [`CONTENT`] for every file: a real one cannot be made to list
    /// `.git` or a git mode its tree does not hold.
    #[derive(Clone)]
    struct Fake {
        entries: Vec<v1::FileEntry>,
        api_revision: u32,
        /// Pages of one entry, each starting at the cursor's own entry and
        /// not after it.
        repeats_cursor: bool,
    }

    const COMMIT: &str = "c0";
    const CONTENT: &[u8] = b"[core]\n";

    fn content_id() -> ReefObjectId {
        reef_objects::chunk::file_id(CONTENT).unwrap().0
    }

    #[tonic::async_trait]
    impl FileService for Fake {
        async fn list_files(
            &self,
            request: Request<v1::ListFilesRequest>,
        ) -> Result<Response<v1::ListFilesResponse>, Status> {
            let mut entries = self.entries.clone();
            let mut next_page_token = String::new();
            if self.repeats_cursor {
                let cursor = request.into_inner().page_token;
                entries.retain(|entry| entry.path >= cursor);
                entries.truncate(1);
                next_page_token = entries[0].path.clone();
            }
            Ok(Response::new(v1::ListFilesResponse {
                commit_id: COMMIT.to_owned(),
                entries,
                next_page_token,
                ..v1::ListFilesResponse::default()
            }))
        }

        async fn read_file(
            &self,
            _: Request<v1::ReadFileRequest>,
        ) -> Result<Response<v1::ReadFileResponse>, Status> {
            Ok(Response::new(v1::ReadFileResponse {
                commit_id: COMMIT.to_owned(),
                size: CONTENT.len() as u64,
                content: CONTENT.to_vec(),
                ..v1::ReadFileResponse::default()
            }))
        }

        async fn edit_files(
            &self,
            _: Request<v1::EditFilesRequest>,
        ) -> Result<Response<v1::EditFilesResponse>, Status> {
            Err(Status::unimplemented("an executor never edits"))
        }
    }

    #[tonic::async_trait]
    impl DaemonService for Fake {
        async fn get_daemon_status(
            &self,
            _: Request<v1::GetDaemonStatusRequest>,
        ) -> Result<Response<v1::GetDaemonStatusResponse>, Status> {
            Ok(Response::new(v1::GetDaemonStatusResponse {
                api_revision: self.api_revision,
                ..v1::GetDaemonStatusResponse::default()
            }))
        }

        async fn create_web_session(
            &self,
            _: Request<v1::CreateWebSessionRequest>,
        ) -> Result<Response<v1::CreateWebSessionResponse>, Status> {
            Err(Status::unimplemented("an executor opens no web session"))
        }
    }

    /// Runs [`materialize_reef`] in `work` against `fake`, on a job naming
    /// `tree_id`. Returns the result, the job's directory and the cache's.
    async fn materialize_listed(
        work: &Path,
        fake: Fake,
        tree_id: String,
    ) -> (Result<Tree, MaterializeError>, PathBuf, PathBuf) {
        let socket = work.join("sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FileServiceServer::new(fake.clone()))
                .add_service(DaemonServiceServer::new(fake))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let client = Client::connect(&socket).await.unwrap();
        let spec = v1::JobSpec {
            commit_id: COMMIT.to_owned(),
            tree_id,
            ..v1::JobSpec::default()
        };
        let cache_dir = work.join("cache");
        let cache = BlobCache::new(cache_dir.clone(), 1 << 20).unwrap();
        let into = work.join("tree");
        let result = materialize_reef(
            &client,
            "repo",
            &spec,
            &into,
            &cache,
            Verify::Disk,
            &|_, _| {},
        )
        .await;
        server.abort();
        (result, into, cache_dir)
    }

    fn file_listed(path: &str, git_mode: &str) -> v1::FileEntry {
        v1::FileEntry {
            path: path.to_owned(),
            r#type: EntryType::File.into(),
            file_id: content_id().hex(),
            git_mode: git_mode.to_owned(),
        }
    }

    fn dir_listed(path: &str, git_mode: &str) -> v1::FileEntry {
        v1::FileEntry {
            path: path.to_owned(),
            r#type: EntryType::Directory.into(),
            file_id: String::new(),
            git_mode: git_mode.to_owned(),
        }
    }

    /// The id of the tree of one entry, encoded here and not by the code
    /// under test.
    fn one_entry(name: &str, value: EntryValue<'_>, git_mode: &str) -> ReefObjectId {
        let git_mode =
            (!git_mode.is_empty()).then(|| GitMode::new(&value, git_mode.as_bytes()).unwrap());
        let mut encoding = Vec::new();
        ReefObject::Tree(ReefTree {
            entries: vec![ReefTreeEntry {
                name,
                value,
                git_mode,
            }],
        })
        .encode(&mut encoding);
        ReefObjectId::of(&encoding)
    }

    fn content_file() -> EntryValue<'static> {
        EntryValue::File {
            id: content_id(),
            executable: false,
            size: CONTENT.len() as u64,
        }
    }

    /// The tree `d/f`, with `dir_mode` on `d` and `file_mode` on `f`.
    fn nested(dir_mode: &str, file_mode: &str) -> String {
        let inner = one_entry("f", content_file(), file_mode);
        one_entry("d", EntryValue::Tree(inner), dir_mode).hex()
    }

    fn names(dir: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    #[tokio::test]
    async fn reef_listing_refuses_dot_git_and_parent_components_before_writing() {
        for bad in [
            ".git/config",
            "nested/.GIT/config",
            "../escape",
            "a/../b",
            "plain\0name",
        ] {
            let work = tempfile::tempdir().unwrap();
            // A Reef tree cannot encode `..` or NUL, so those name no real
            // tree; the others name their true one, so only the path can
            // refuse them.
            let tree_id = if bad.contains("..") || bad.contains('\0') {
                "0".repeat(64)
            } else {
                let entry = ReefEntry {
                    path: bad.to_owned(),
                    value: ReefValue::File {
                        id: content_id(),
                        executable: false,
                        size: CONTENT.len() as u64,
                    },
                    git_mode: String::new(),
                };
                reef_tree_id(&[entry]).unwrap().hex()
            };
            let fake = Fake {
                entries: vec![file_listed(bad, "")],
                api_revision: reef_api::API_REVISION,
                repeats_cursor: false,
            };
            let (result, into, cache) = materialize_listed(work.path(), fake, tree_id).await;
            let error = result.unwrap_err();
            assert!(
                matches!(error, MaterializeError::Listing(_)),
                "{bad}: {error}"
            );
            assert!(!into.exists(), "{bad}: the job directory was written");
            assert_eq!(names(&cache), ["tmp"], "{bad}: the cache was written");
            assert!(names(&cache.join("tmp")).is_empty(), "{bad}");
        }
        let work = tempfile::tempdir().unwrap();
        let fake = Fake {
            entries: vec![file_listed("d/f", "")],
            api_revision: reef_api::API_REVISION,
            repeats_cursor: false,
        };
        let (result, into, _) = materialize_listed(work.path(), fake, nested("", "")).await;
        result.unwrap();
        assert_eq!(std::fs::read(into.join("d/f")).unwrap(), CONTENT);
    }

    // The message is asserted: any of these accepted by the tree encoder
    // would still be a `Listing` error, for its hash.
    #[tokio::test]
    async fn a_listing_that_repeats_or_contradicts_itself_is_refused() {
        let link = |path: &str| v1::FileEntry {
            r#type: EntryType::Symlink.into(),
            file_id: reef_symlink_id(CONTENT).hex(),
            ..file_listed(path, "")
        };
        let duplicate = "d: duplicate entry path";
        let clash = "a path component is both a file and a directory";
        for (case, entries, why) in [
            (
                "a directory twice",
                vec![dir_listed("d", ""), dir_listed("d", "")],
                duplicate,
            ),
            (
                "a directory, then a file",
                vec![dir_listed("d", ""), file_listed("d", "")],
                duplicate,
            ),
            (
                "a file, then a directory",
                vec![file_listed("d", ""), dir_listed("d", "")],
                clash,
            ),
            (
                "a directory under a file",
                vec![file_listed("d", ""), dir_listed("d/e", "")],
                clash,
            ),
            (
                "a directory under a symlink",
                vec![link("d"), dir_listed("d/e", "")],
                clash,
            ),
        ] {
            let work = tempfile::tempdir().unwrap();
            let fake = Fake {
                entries,
                api_revision: reef_api::API_REVISION,
                repeats_cursor: false,
            };
            let (result, into, _) = materialize_listed(work.path(), fake, "0".repeat(64)).await;
            let error = result.unwrap_err();
            assert!(
                matches!(&error, MaterializeError::Listing(text) if text.contains(why)),
                "{case}: {error}"
            );
            assert!(!into.exists(), "{case}: the job directory was written");
        }
    }

    #[tokio::test]
    async fn a_listing_page_that_makes_no_progress_is_an_error() {
        let fake = Fake {
            entries: vec![file_listed("a", ""), file_listed("b", "")],
            api_revision: reef_api::API_REVISION,
            repeats_cursor: true,
        };
        let work = tempfile::tempdir().unwrap();
        let (result, into, _) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            materialize_listed(work.path(), fake, "0".repeat(64)),
        )
        .await
        .expect("the listing never ended");
        let error = result.unwrap_err();
        assert!(error.to_string().contains("no progress"), "{error}");
        assert!(!into.exists(), "the job directory was written");
    }

    // The tree holds `040000` on `d` and `100664` on `d/f`. The listing that
    // says so is verified; every other word about a mode is refused before
    // anything is laid out.
    #[tokio::test]
    async fn a_git_mode_the_tree_does_not_hold_is_refused() {
        let listed = |dir_mode: &str, file_mode: &str| Fake {
            entries: vec![dir_listed("d", dir_mode), file_listed("d/f", file_mode)],
            api_revision: reef_api::API_REVISION,
            repeats_cursor: false,
        };
        let tree_id = nested("040000", "100664");
        let work = tempfile::tempdir().unwrap();
        let (result, into, _) =
            materialize_listed(work.path(), listed("040000", "100664"), tree_id.clone()).await;
        assert_eq!(result.unwrap().entries, 1);
        assert_eq!(std::fs::read(into.join("d/f")).unwrap(), CONTENT);

        let mismatch = "the entries hash to tree";
        for (dir_mode, file_mode, why) in [
            // Forged: a mode its entry could have.
            ("040000", "100600", mismatch),
            ("0040000", "100664", mismatch),
            // Withheld.
            ("040000", "", mismatch),
            // Of another type.
            (
                "040000",
                "040000",
                "d/f: git_mode \"040000\": a git_mode does not have its entry's type",
            ),
            ("040000", "120000", "does not have its entry's type"),
            ("040000", "100775", "does not have its entry's type"),
            (
                "100664",
                "100664",
                "d: git_mode \"100664\": a git_mode does not have its entry's type",
            ),
            // Not octal.
            ("040000", "10066x", "not an octal digit"),
            ("040000", "100668", "not an octal digit"),
            ("04000 ", "100664", "not an octal digit"),
            // The usual spelling is never sent as a mode.
            ("040000", "100644", "canonical spelling"),
        ] {
            let work = tempfile::tempdir().unwrap();
            let (result, into, _) =
                materialize_listed(work.path(), listed(dir_mode, file_mode), tree_id.clone()).await;
            let error = result.unwrap_err();
            assert!(
                matches!(&error, MaterializeError::Listing(text) if text.contains(why)),
                "{dir_mode:?} {file_mode:?}: {error}"
            );
            assert!(!error.to_string().contains("upgrade"), "{error}");
            assert!(!into.exists(), "{dir_mode:?} {file_mode:?}");
        }
    }

    // A daemon that does not know `include_directories` lists no directory
    // and no mode: a usual tree is verified as before, and an unusual one is
    // refused with what to do.
    #[tokio::test]
    async fn an_older_daemon_is_named_when_an_unusual_tree_does_not_hash() {
        let older = Fake {
            entries: vec![file_listed("d/f", "")],
            api_revision: GIT_MODE_REVISION - 1,
            repeats_cursor: false,
        };
        let work = tempfile::tempdir().unwrap();
        let (result, into, _) =
            materialize_listed(work.path(), older.clone(), nested("", "")).await;
        result.unwrap();
        assert_eq!(std::fs::read(into.join("d/f")).unwrap(), CONTENT);

        let work = tempfile::tempdir().unwrap();
        let tree_id = nested("040000", "100664");
        let (result, into, _) = materialize_listed(work.path(), older, tree_id.clone()).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "listing: the entries hash to tree {}, not the job's {tree_id}; the daemon's \
                 API revision is 81, and a tree with unusual git file modes needs 82: upgrade \
                 the daemon",
                nested("", "")
            )
        );
        assert!(!into.exists());
    }

    #[test]
    fn reef_disk_check_checks_modes_links_and_extra_entries() {
        use std::os::unix::fs::PermissionsExt as _;
        let work = tempfile::tempdir().unwrap();
        let dir = work.path().join("tree");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file.txt"), b"hi\n").unwrap();
        std::fs::set_permissions(dir.join("file.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let (id, size) = reef_objects::chunk::file_id(&b"hi\n"[..]).unwrap();
        let entry = ReefEntry {
            path: "file.txt".to_owned(),
            value: ReefValue::File {
                id,
                executable: false,
                size,
            },
            git_mode: String::new(),
        };
        let tree_id = reef_tree_id(std::slice::from_ref(&entry)).unwrap().hex();
        let entries = vec![(entry, None)];
        verify_reef_disk(&dir, &entries, &tree_id).unwrap();

        // A file the listing does not name.
        std::fs::write(dir.join("extra.txt"), b"extra\n").unwrap();
        let error = verify_reef_disk(&dir, &entries, &tree_id).unwrap_err();
        assert!(matches!(error, MaterializeError::Disk(_)), "{error}");
        std::fs::remove_file(dir.join("extra.txt")).unwrap();

        // The executable bit comes from the disk, not the listing.
        std::fs::set_permissions(dir.join("file.txt"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let error = verify_reef_disk(&dir, &entries, &tree_id).unwrap_err();
        assert!(matches!(error, MaterializeError::Disk(_)), "{error}");
        std::fs::set_permissions(dir.join("file.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();

        // A regular file that turned into a symlink is refused.
        std::fs::remove_file(dir.join("file.txt")).unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.join("file.txt")).unwrap();
        let error = verify_reef_disk(&dir, &entries, &tree_id).unwrap_err();
        assert!(matches!(error, MaterializeError::Disk(_)), "{error}");
    }

    // `verify_reef_disk` refuses a FIFO the directory read sees before it
    // opens anything, so only the open itself can be handed one swapped in
    // later.
    #[test]
    fn reef_disk_check_refuses_a_fifo_at_the_open_without_blocking() {
        let work = tempfile::tempdir().unwrap();
        let fifo = work.path().join("file.txt");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(open_listed_file(&fifo, "file.txt").map(drop)));
        let error = receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the open blocked on a FIFO with no writer")
            .unwrap_err();
        assert!(matches!(error, MaterializeError::Disk(_)), "{error}");
    }

    #[test]
    fn eviction_removes_the_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        std::fs::create_dir_all(cache.join("aa")).unwrap();
        std::fs::create_dir_all(cache.join("tmp")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
        for (name, age) in [("old", old), ("new", std::time::SystemTime::now())] {
            let path = cache.join("aa").join(name);
            std::fs::write(&path, [0u8; 600]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(age)
                .unwrap();
        }
        assert_eq!(evict_in(cache, 1000).unwrap(), 600);
        assert!(!cache.join("aa/old").exists());
        assert!(cache.join("aa/new").exists());
        assert_eq!(evict_in(cache, 1000).unwrap(), 0);
    }
}
