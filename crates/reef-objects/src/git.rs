//! Git object ids, computed by Reef itself (ADR 0128 decision 15): moved from
//! `reef-executor/src/githash.rs` and generalized over SHA-1 and SHA-256.
//!
//! SHA-1 ids are computed with collision detection (`sha1dc`), as git's own SHA-1 is; a
//! detected collision is [`TreeError::Collision`], never a digest. SHA-256 ids use `sha2`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, Metadata};
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use reef_error::{Classify, ErrorKind};
use sha2::Digest as _;

use crate::object::{FormatError, octal_value};

/// A git hash kind: SHA-1 (20-byte ids, collision-detecting) or SHA-256 (32-byte ids).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GitHash {
    /// Git's original SHA-1, through `sha1dc`.
    Sha1,
    /// Git's SHA-256 object format.
    Sha256,
}

impl GitHash {
    /// The length of this kind's object ids in bytes.
    pub fn id_len(self) -> usize {
        match self {
            GitHash::Sha1 => 20,
            GitHash::Sha256 => 32,
        }
    }

    /// A hex id of this kind's length as bytes.
    pub fn parse_hex(self, text: &str) -> Result<ObjectId, TreeError> {
        if text.len() != self.id_len() * 2 {
            return Err(TreeError::BadId(text.to_owned()));
        }
        decode_hex(text).ok_or_else(|| TreeError::BadId(text.to_owned()))
    }
}

/// A git object id: 20 bytes for SHA-1, 32 for SHA-256.
pub type ObjectId = Vec<u8>;

/// What a tree entry is, by its git mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `100644`.
    File,
    /// `100755`.
    Executable,
    /// `120000`: the blob is the link's target.
    Symlink,
    /// `160000`: the id is a commit's, and nothing is checked out.
    Submodule,
}

impl Mode {
    fn text(self) -> &'static [u8] {
        match self {
            Mode::File => b"100644",
            Mode::Executable => b"100755",
            Mode::Symlink => b"120000",
            Mode::Submodule => b"160000",
        }
    }

    /// The mode as the octal number git stores in a tree entry.
    pub fn octal(self) -> u32 {
        match self {
            Mode::File => 0o100_644,
            Mode::Executable => 0o100_755,
            Mode::Symlink => 0o120_000,
            Mode::Submodule => 0o160_000,
        }
    }
}

/// Why entries do not form a tree, or why a git id could not be computed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TreeError {
    /// A path with an empty, `.`, `..` or `.git` component, or a NUL.
    #[error("{0:?} is not a path a tree can hold")]
    BadPath(String),
    /// A path that is both a file and a directory, or listed twice.
    #[error("{0:?} is listed twice, or both as a file and as a directory")]
    Clash(String),
    /// A digest collision attack was detected.
    #[error("SHA-1 collision attack detected while hashing {0}")]
    Collision(String),
    /// An id that is not the right number of hex digits.
    #[error("{0:?} is not a git object id")]
    BadId(String),
    /// A tree entry's mode that is not octal digits.
    #[error("{0:?} is not a git mode")]
    BadMode(String),
}

impl Classify for TreeError {
    fn kind(&self) -> ErrorKind {
        match self {
            TreeError::Collision(_) => ErrorKind::Internal,
            TreeError::BadPath(_)
            | TreeError::Clash(_)
            | TreeError::BadId(_)
            | TreeError::BadMode(_) => ErrorKind::InvalidArgument,
        }
    }
}

/// Lowercase hex of a git object id (or any bytes).
pub fn hex(id: &[u8]) -> String {
    let mut out = String::with_capacity(id.len() * 2);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Lowercase hex only, digit by digit: no `+`, no whitespace, no uppercase.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}

/// 40 hex digits as a SHA-1 id.
pub fn parse_hex(text: &str) -> Result<ObjectId, TreeError> {
    GitHash::Sha1.parse_hex(text)
}

enum HasherState {
    Sha1(sha1dc::Hasher),
    Sha256(sha2::Sha256),
}

impl HasherState {
    fn new(kind: GitHash) -> HasherState {
        match kind {
            GitHash::Sha1 => HasherState::Sha1(sha1dc::Hasher::default()),
            GitHash::Sha256 => HasherState::Sha256(sha2::Sha256::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            HasherState::Sha1(hasher) => hasher.update(bytes),
            HasherState::Sha256(hasher) => sha2::Digest::update(hasher, bytes),
        }
    }

    fn finish(self, what: &str) -> Result<ObjectId, TreeError> {
        match self {
            HasherState::Sha1(hasher) => hasher
                .finalize()
                .map(|id| {
                    let bytes: [u8; 20] = id.into();
                    bytes.to_vec()
                })
                .map_err(|_| TreeError::Collision(what.to_owned())),
            HasherState::Sha256(hasher) => Ok(hasher.finalize().to_vec()),
        }
    }
}

/// Hashes `object_type`, `size` and `body` with git's `<type> <size>\0` header.
fn hash_object(
    kind: GitHash,
    object_type: &str,
    size: usize,
    body: &[u8],
    what: &str,
) -> Result<ObjectId, TreeError> {
    let mut hasher = HasherState::new(kind);
    hasher.update(format!("{object_type} {size}\0").as_bytes());
    hasher.update(body);
    hasher.finish(what)
}

/// A blob's id over bytes given in pieces; the size must be known first.
pub struct BlobHasher(HasherState);

impl BlobHasher {
    /// A blob of `size` bytes.
    pub fn new(kind: GitHash, size: u64) -> BlobHasher {
        let mut hasher = HasherState::new(kind);
        hasher.update(format!("blob {size}\0").as_bytes());
        BlobHasher(hasher)
    }

    /// More of the blob.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The id, or an error naming `what` on a detected collision.
    pub fn finish(self, what: &str) -> Result<ObjectId, TreeError> {
        self.0.finish(what)
    }
}

fn blob_of_bytes(kind: GitHash, bytes: &[u8]) -> Result<ObjectId, TreeError> {
    hash_object(kind, "blob", bytes.len(), bytes, "a blob")
}

/// The id of a blob holding the bytes of `content`.
pub fn blob_id(kind: GitHash, mut content: impl std::io::Read) -> std::io::Result<ObjectId> {
    let mut bytes = Vec::new();
    content.read_to_end(&mut bytes)?;
    blob_of_bytes(kind, &bytes).map_err(std::io::Error::other)
}

/// Opens the file at `path` to read it, for a caller that saw a regular file there: no
/// symlink at `path` is followed, and a FIFO swapped in since does not block the open.
/// `None` when what was opened is not a regular file. The metadata is the open file's, so
/// it and the bytes read are one inode's.
pub fn open_regular_file(path: &Path) -> std::io::Result<Option<(File, Metadata)>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    Ok(meta.is_file().then_some((file, meta)))
}

/// The id of the blob in the regular file at `path`, read once. A symlink or anything else
/// there is an error ([`open_regular_file`]).
pub fn file_blob_id(kind: GitHash, path: &Path) -> std::io::Result<Result<ObjectId, TreeError>> {
    let Some((mut file, meta)) = open_regular_file(path)? else {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    };
    let size = meta.len();
    let mut hasher = BlobHasher::new(kind, size);
    let mut buffer = vec![0u8; 1 << 16];
    let mut read = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        hasher.update(&buffer[..n]);
    }
    if read != size {
        return Err(std::io::Error::other(format!(
            "{} changed size while it was hashed",
            path.display()
        )));
    }
    Ok(hasher.finish(&path.display().to_string()))
}

/// A tree entry for [`tree_id`]: a name, a mode and the entry's git id.
#[derive(Clone, Copy, Debug)]
pub struct GitEntry<'a> {
    /// The entry's name in bytes.
    pub name: &'a [u8],
    /// The entry's git mode, the octal digits git writes before the space (for example
    /// `100644`, or a zero-padded `040000`).
    pub mode: &'a [u8],
    /// The entry's git object id: 20 bytes for SHA-1, 32 for SHA-256.
    pub id: &'a [u8],
}

/// The id of a tree with `entries`, in git's order, each mode written as it is given.
pub fn tree_id(kind: GitHash, entries: &[GitEntry<'_>]) -> Result<ObjectId, TreeError> {
    tree_body_id(kind, &tree_body(kind, entries)?)
}

/// The git tree id of a raw tree body, with git's `tree <len>\0` header.
pub fn tree_body_id(kind: GitHash, body: &[u8]) -> Result<ObjectId, TreeError> {
    hash_object(kind, "tree", body.len(), body, "a tree")
}

/// The body of a git tree with `entries`, in git's order, each mode written as it is given.
pub fn tree_body(kind: GitHash, entries: &[GitEntry<'_>]) -> Result<Vec<u8>, TreeError> {
    let id_len = kind.id_len();
    let mut ordered: Vec<(Vec<u8>, &GitEntry<'_>)> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.id.len() != id_len {
            return Err(TreeError::BadId(format!(
                "{} bytes is not a {} id",
                entry.id.len(),
                id_len * 8
            )));
        }
        let mode = octal_value(entry.mode)
            .ok_or_else(|| TreeError::BadMode(String::from_utf8_lossy(entry.mode).into_owned()))?;
        let mut key = entry.name.to_vec();
        // Git treats every entry whose file type is a directory as a directory for sorting,
        // not only the canonical mode (fsck's verify_ordered); a git_mode may be `40755`.
        if mode & 0o170_000 == 0o040_000 {
            key.push(b'/');
        }
        ordered.push((key, entry));
    }
    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    let mut body = Vec::new();
    for (_, entry) in ordered {
        body.extend_from_slice(entry.mode);
        body.push(b' ');
        body.extend_from_slice(entry.name);
        body.push(0);
        body.extend_from_slice(entry.id);
    }
    Ok(body)
}

/// The git commit id of a raw commit body, with git's `commit <len>\0` header.
pub fn commit_id(kind: GitHash, git_origin: &[u8]) -> Result<ObjectId, TreeError> {
    hash_object(kind, "commit", git_origin.len(), git_origin, "a commit")
}

/// Builds tree ids from `(path, mode, id)` entries: every non-directory entry of the tree,
/// slash-separated, in any order.
pub struct TreeBuilder {
    kind: GitHash,
    root: Dir,
}

#[derive(Default)]
struct Dir {
    entries: BTreeMap<Vec<u8>, Node>,
}

enum Node {
    Leaf(Mode, ObjectId),
    Dir(Dir),
}

impl TreeBuilder {
    /// An empty tree of `kind`.
    pub fn new(kind: GitHash) -> TreeBuilder {
        TreeBuilder {
            kind,
            root: Dir::default(),
        }
    }

    /// Adds an entry.
    pub fn add(&mut self, path: &str, mode: Mode, id: ObjectId) -> Result<(), TreeError> {
        if id.len() != self.kind.id_len() {
            return Err(TreeError::BadId(format!(
                "{} bytes is not a {} id",
                id.len(),
                self.kind.id_len() * 8
            )));
        }
        let components = components(path)?;
        let (last, parents) = components
            .split_last()
            .ok_or_else(|| TreeError::BadPath(path.to_owned()))?;
        let mut dir = &mut self.root;
        for component in parents {
            let node = dir
                .entries
                .entry(component.as_bytes().to_vec())
                .or_insert_with(|| Node::Dir(Dir::default()));
            dir = match node {
                Node::Dir(dir) => dir,
                Node::Leaf(..) => return Err(TreeError::Clash(path.to_owned())),
            };
        }
        match dir.entries.entry(last.as_bytes().to_vec()) {
            std::collections::btree_map::Entry::Occupied(_) => {
                Err(TreeError::Clash(path.to_owned()))
            }
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(Node::Leaf(mode, id));
                Ok(())
            }
        }
    }

    /// The root tree's id.
    pub fn finish(&self) -> Result<ObjectId, TreeError> {
        hash_dir(self.kind, &self.root, "")
    }
}

fn hash_dir(kind: GitHash, dir: &Dir, path: &str) -> Result<ObjectId, TreeError> {
    // Git sorts entries by name as bytes, a directory's name compared as if it ended in `/`.
    let mut entries: Vec<(Vec<u8>, &[u8], ObjectId)> = Vec::with_capacity(dir.entries.len());
    for (name, node) in &dir.entries {
        let child = if path.is_empty() {
            String::from_utf8_lossy(name).into_owned()
        } else {
            format!("{path}/{}", String::from_utf8_lossy(name))
        };
        match node {
            Node::Leaf(mode, id) => entries.push((name.clone(), mode.text(), id.clone())),
            Node::Dir(sub) => {
                let id = hash_dir(kind, sub, &child)?;
                let mut key = name.clone();
                key.push(b'/');
                entries.push((key, b"40000", id));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut body = Vec::new();
    for (key, mode, id) in &entries {
        let name = key.strip_suffix(b"/").unwrap_or(key);
        body.extend_from_slice(mode);
        body.push(b' ');
        body.extend_from_slice(name);
        body.push(0);
        body.extend_from_slice(id);
    }
    let what = if path.is_empty() {
        "the root tree".to_owned()
    } else {
        path.to_owned()
    };
    hash_object(kind, "tree", body.len(), &body, &what)
}

/// A path's components: refused when one is empty, `.`, `..`, `.git` in any case, or holds a
/// NUL.
pub fn components(path: &str) -> Result<Vec<&str>, TreeError> {
    let parts: Vec<&str> = path.split('/').collect();
    let bad = parts.iter().any(|component| {
        component.is_empty()
            || *component == "."
            || *component == ".."
            || component.eq_ignore_ascii_case(".git")
            || component.contains('\0')
    });
    if bad || path.is_empty() {
        return Err(TreeError::BadPath(path.to_owned()));
    }
    Ok(parts)
}

/// The tree id of the directory at `root` as it is on disk: regular files by their executable
/// bit, symlinks by their target, with the `submodules` (paths and commit ids) added as git
/// leaves them, empty directories ignored. Nothing is followed through a link.
pub fn disk_tree_id(
    kind: GitHash,
    root: &Path,
    submodules: &[(String, ObjectId)],
) -> std::io::Result<Result<ObjectId, TreeError>> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let mut builder = TreeBuilder::new(kind);
    let skip: std::collections::BTreeSet<&str> =
        submodules.iter().map(|(path, _)| path.as_str()).collect();
    let mut stack = vec![(root.to_owned(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Ok(name) = std::str::from_utf8(name.as_bytes()) else {
                return Ok(Err(TreeError::BadPath(name.to_string_lossy().into_owned())));
            };
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if !skip.contains(path.as_str()) {
                    stack.push((entry.path(), path));
                }
            } else if file_type.is_symlink() {
                let target = std::fs::read_link(entry.path())?;
                let id = match blob_of_bytes(kind, target.as_os_str().as_bytes()) {
                    Ok(id) => id,
                    Err(error) => return Ok(Err(error)),
                };
                if let Err(error) = builder.add(&path, Mode::Symlink, id) {
                    return Ok(Err(error));
                }
            } else if file_type.is_file() {
                let mode = if entry.metadata()?.permissions().mode() & 0o111 != 0 {
                    Mode::Executable
                } else {
                    Mode::File
                };
                let id = match file_blob_id(kind, &entry.path())? {
                    Ok(id) => id,
                    Err(error) => return Ok(Err(error)),
                };
                if let Err(error) = builder.add(&path, mode, id) {
                    return Ok(Err(error));
                }
            } else {
                return Ok(Err(TreeError::BadPath(path)));
            }
        }
    }
    for (path, id) in submodules {
        if let Err(error) = builder.add(path, Mode::Submodule, id.clone()) {
            return Ok(Err(error));
        }
    }
    Ok(builder.finish())
}

/// The raw object id in a git commit body's `tree` header (20 or 32 bytes). Git requires
/// that header on the first line, in lowercase hex.
pub fn origin_tree(git_origin: &[u8]) -> Result<ObjectId, FormatError> {
    let end = git_origin
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(git_origin.len());
    let first = &git_origin[..end];
    let hex = first
        .strip_prefix(b"tree ")
        .ok_or(FormatError::MalformedOrigin(
            "no tree header on the first line",
        ))?;
    let text = std::str::from_utf8(hex)
        .map_err(|_| FormatError::MalformedOrigin("the tree header is not ASCII"))?;
    decode_hex(text)
        .filter(|id| id.len() == 20 || id.len() == 32)
        .ok_or(FormatError::MalformedOrigin(
            "the tree header is not a 40 or 64 lowercase hex id",
        ))
}

/// The line starting at `pos`, with its `\n` if it has one, and the position after it.
fn next_line(data: &[u8], pos: usize) -> (&[u8], usize) {
    let end = data[pos..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(data.len(), |offset| pos + offset + 1);
    (&data[pos..end], end)
}

/// A git commit body's signature and the body without that header: `gpgsig` for SHA-1 and
/// `gpgsig-sha256` for SHA-256, as `GitBackend` (gix) reads them.
///
/// A multi-line value keeps every line's terminator, including the first line's `\n` and the
/// last continuation line's; a single-line value has no trailing `\n`, as gix's
/// `any_header_field` drops it. A run of continuation lines is multi-line only when every
/// line ends with `\n`: if one does not, gix's multi-line parse fails and the value is the
/// first line alone, with every continuation line staying in the signed data.
pub fn origin_signature(kind: GitHash, git_origin: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let header: &[u8] = match kind {
        GitHash::Sha1 => b"gpgsig ",
        GitHash::Sha256 => b"gpgsig-sha256 ",
    };
    let mut signed = Vec::with_capacity(git_origin.len());
    let mut signature: Option<Vec<u8>> = None;
    let mut pos = 0;
    while pos < git_origin.len() {
        let (line, end) = next_line(git_origin, pos);
        let terminated = line.ends_with(b"\n");
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if signature.is_none()
            && terminated
            && let Some(rest) = body.strip_prefix(header)
        {
            let mut continuations: Vec<&[u8]> = Vec::new();
            let mut scan = end;
            let mut split_run = false;
            while scan < git_origin.len() {
                let (next, next_end) = next_line(git_origin, scan);
                let next_terminated = next.ends_with(b"\n");
                let next_body = next.strip_suffix(b"\n").unwrap_or(next);
                let Some(rest) = next_body.strip_prefix(b" ") else {
                    break;
                };
                if !next_terminated {
                    split_run = true;
                    break;
                }
                continuations.push(rest);
                scan = next_end;
            }
            let mut sig = rest.to_vec();
            if split_run || continuations.is_empty() {
                pos = end;
            } else {
                sig.push(b'\n');
                for continuation in continuations {
                    sig.extend_from_slice(continuation);
                    sig.push(b'\n');
                }
                pos = scan;
            }
            signature = Some(sig);
            continue;
        }
        signed.extend_from_slice(line);
        pos = end;
        if body.is_empty() && terminated {
            if pos < git_origin.len() {
                signed.extend_from_slice(&git_origin[pos..]);
            }
            break;
        }
    }
    signature.map(|sig| (sig, signed))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ids from git itself: `git hash-object`, `git mktree`, `git write-tree`.
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    const HELLO_BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a"; // "hello\n"
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    fn hello() -> ObjectId {
        parse_hex(HELLO_BLOB).expect("hello blob id")
    }

    /// [`file_blob_id`] on its own thread, so that an open that blocks fails the test
    /// instead of hanging it.
    fn hashed_within_ten_seconds(path: std::path::PathBuf) -> std::io::Result<ObjectId> {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(file_blob_id(GitHash::Sha1, &path)));
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the open blocked on a FIFO with no writer")
            .map(|id| id.expect("no collision"))
    }

    // `disk_tree_id` hashes only what the directory read called a regular file, so only
    // the open itself can be handed something swapped in since.
    #[test]
    fn file_blob_id_refuses_a_fifo_without_blocking() {
        let work = tempfile::tempdir().expect("a directory");
        let fifo = work.path().join("file.txt");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("a FIFO");
        hashed_within_ten_seconds(fifo).expect_err("a FIFO was hashed");
    }

    #[test]
    fn file_blob_id_does_not_follow_a_symlink() {
        let work = tempfile::tempdir().expect("a directory");
        std::fs::write(work.path().join("elsewhere"), b"hello\n").expect("the target");
        let link = work.path().join("file.txt");
        std::os::unix::fs::symlink("elsewhere", &link).expect("a link");
        hashed_within_ten_seconds(link).expect_err("the link was followed");
    }

    #[test]
    fn blob_ids_are_git_s() {
        assert_eq!(
            hex(&blob_of_bytes(GitHash::Sha1, b"").expect("empty blob")),
            EMPTY_BLOB
        );
        assert_eq!(
            hex(&blob_of_bytes(GitHash::Sha1, b"hello\n").expect("hello")),
            HELLO_BLOB
        );
        assert_eq!(
            hex(&blob_id(GitHash::Sha1, &b"hello\n"[..]).expect("hello by reader")),
            HELLO_BLOB
        );
    }

    #[test]
    fn the_empty_tree() {
        assert_eq!(
            hex(&TreeBuilder::new(GitHash::Sha1)
                .finish()
                .expect("empty tree")),
            EMPTY_TREE
        );
        assert_eq!(
            hex(&tree_id(GitHash::Sha1, &[]).expect("empty tree entries")),
            EMPTY_TREE
        );
    }

    #[test]
    fn a_tree_with_one_file() {
        // printf 'hello\n' > hello; git add hello; git write-tree
        let mut builder = TreeBuilder::new(GitHash::Sha1);
        builder
            .add("hello", Mode::File, hello())
            .expect("add hello");
        assert_eq!(
            hex(&builder.finish().expect("tree")),
            "b4d01e9b0c4a9356736dfddf8830ba9a54f5271c"
        );
        let entry = GitEntry {
            name: b"hello",
            mode: b"100644",
            id: &hello(),
        };
        assert_eq!(
            hex(&tree_id(GitHash::Sha1, &[entry]).expect("tree id")),
            "b4d01e9b0c4a9356736dfddf8830ba9a54f5271c"
        );
    }

    #[test]
    fn directories_sort_with_a_trailing_slash() {
        // `a.b` (file) sorts before `a/` (directory), though `a` < `a.b`.
        // git: mkdir a; echo hello > a/x; echo hello > a.b; git add .; git write-tree
        let hello = hello();
        let mut builder = TreeBuilder::new(GitHash::Sha1);
        builder.add("a/x", Mode::File, hello.clone()).expect("a/x");
        builder.add("a.b", Mode::File, hello.clone()).expect("a.b");
        let mut reversed = TreeBuilder::new(GitHash::Sha1);
        reversed.add("a.b", Mode::File, hello.clone()).expect("a.b");
        reversed.add("a/x", Mode::File, hello.clone()).expect("a/x");
        assert_eq!(
            builder.finish().expect("tree"),
            reversed.finish().expect("tree")
        );
        assert_eq!(
            hex(&builder.finish().expect("tree")),
            "ae079d5d2fecf69af67f09002152cd6cbbbd6ef8",
        );

        // The same root from GitEntry: a directory's name sorts as `a/`.
        let subtree = tree_id(
            GitHash::Sha1,
            &[GitEntry {
                name: b"x",
                mode: b"100644",
                id: &hello,
            }],
        )
        .expect("subtree");
        let root = tree_id(
            GitHash::Sha1,
            &[
                GitEntry {
                    name: b"a",
                    mode: b"40000",
                    id: &subtree,
                },
                GitEntry {
                    name: b"a.b",
                    mode: b"100644",
                    id: &hello,
                },
            ],
        )
        .expect("root");
        assert_eq!(root, builder.finish().expect("tree"));
    }

    #[test]
    fn symlinks_and_executables() {
        // ...then: ln -s a/x link; printf '#!/bin/sh\n' > run.sh; chmod +x run.sh
        let hello = hello();
        let mut builder = TreeBuilder::new(GitHash::Sha1);
        builder.add("a/x", Mode::File, hello.clone()).expect("a/x");
        builder.add("a.b", Mode::File, hello).expect("a.b");
        builder
            .add(
                "link",
                Mode::Symlink,
                blob_of_bytes(GitHash::Sha1, b"a/x").expect("link blob"),
            )
            .expect("link");
        builder
            .add(
                "run.sh",
                Mode::Executable,
                blob_of_bytes(GitHash::Sha1, b"#!/bin/sh\n").expect("script blob"),
            )
            .expect("run.sh");
        assert_eq!(
            hex(&builder.finish().expect("tree")),
            "407930139bf3da5238a5541597ded586ed1d8909",
        );
    }

    #[test]
    fn the_disk_hashes_as_the_listing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir(root.join("a")).expect("dir a");
        std::fs::write(root.join("a/x"), "hello\n").expect("write a/x");
        std::fs::write(root.join("a.b"), "hello\n").expect("write a.b");
        std::os::unix::fs::symlink("a/x", root.join("link")).expect("symlink");
        std::fs::write(root.join("run.sh"), "#!/bin/sh\n").expect("write run.sh");
        std::fs::set_permissions(
            root.join("run.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("chmod");
        std::fs::create_dir(root.join("empty")).expect("empty dir");
        assert_eq!(
            hex(&disk_tree_id(GitHash::Sha1, root, &[])
                .expect("read disk")
                .expect("disk tree")),
            "407930139bf3da5238a5541597ded586ed1d8909",
        );
        std::fs::write(root.join("a/x"), "changed\n").expect("rewrite a/x");
        assert_ne!(
            hex(&disk_tree_id(GitHash::Sha1, root, &[])
                .expect("read disk")
                .expect("disk tree")),
            "407930139bf3da5238a5541597ded586ed1d8909",
        );
    }

    #[test]
    fn clashes_and_bad_paths_are_refused() {
        let id = vec![0u8; 20];
        let mut builder = TreeBuilder::new(GitHash::Sha1);
        builder.add("a", Mode::Symlink, id.clone()).expect("add a");
        assert!(matches!(
            builder.add("a/b", Mode::File, id.clone()),
            Err(TreeError::Clash(_))
        ));
        assert!(matches!(
            builder.add("a", Mode::File, id.clone()),
            Err(TreeError::Clash(_))
        ));
        for bad in ["", "/a", "a//b", "a/./b", "a/../b", ".git/config", "x/.GIT"] {
            assert!(
                matches!(
                    builder.add(bad, Mode::File, id.clone()),
                    Err(TreeError::BadPath(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn hex_round_trips() {
        let id = parse_hex(HELLO_BLOB).expect("parse");
        assert_eq!(hex(&id), HELLO_BLOB);
        assert!(parse_hex("xyz").is_err());
        assert!(parse_hex(&"g".repeat(40)).is_err());
        assert!(parse_hex(&"a".repeat(39)).is_err());
        assert!(parse_hex(&"+0".repeat(20)).is_err());
        assert!(parse_hex(&"A".repeat(40)).is_err());
        assert_eq!(GitHash::Sha256.id_len(), 32);
    }

    #[test]
    fn tree_builder_checks_the_id_width() {
        let mut sha1 = TreeBuilder::new(GitHash::Sha1);
        assert!(matches!(
            sha1.add("a", Mode::File, vec![0; 32]),
            Err(TreeError::BadId(_))
        ));
        assert!(sha1.add("a", Mode::File, vec![0; 20]).is_ok());
        let mut sha256 = TreeBuilder::new(GitHash::Sha256);
        assert!(matches!(
            sha256.add("a", Mode::File, vec![0; 20]),
            Err(TreeError::BadId(_))
        ));
        assert!(sha256.add("a", Mode::File, vec![0; 32]).is_ok());
    }
}
