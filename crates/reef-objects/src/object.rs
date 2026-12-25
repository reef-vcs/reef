//! The five object kinds, their canonical encodings and the decoder (ADR 0128 decisions 1
//! and 2).

use crate::id::{Kind, ObjectId};

/// The largest encoding any object may have: 16 MiB (ADR 0128 decision 2).
pub const MAX_OBJECT: usize = 16 << 20;

/// The largest blob: 256 KiB, the chunker's `CHUNK_MAX` (ADR 0128 decision 2).
pub const MAX_BLOB: usize = 256 << 10;

/// The largest object that travels whole on the store protocol; larger ones travel in parts
/// (ADR 0128 decision 2, ADR 0127 decision 6).
pub const MAX_WHOLE: usize = 1 << 20;

/// The most children a chunk list may have (ADR 0128 decision 2).
pub const LIST_FANOUT: usize = 1024;

/// Why an encoding is not an object.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FormatError {
    /// The first byte is not one of the five kind bytes.
    #[error("unknown object kind {0:#04x}")]
    UnknownKind(u8),
    /// The encoding ends inside a field.
    #[error("the encoding ends inside {0}")]
    Truncated(&'static str),
    /// Bytes follow the end of the object.
    #[error("trailing bytes after the object")]
    TrailingBytes,
    /// A uvarint is overlong or not in its shortest form.
    #[error("invalid uvarint: {0}")]
    Varint(&'static str),
    /// A rule of ADR 0128 decision 2 does not hold.
    #[error("{0}")]
    Invalid(&'static str),
    /// A git origin header is malformed.
    #[error("malformed git origin: {0}")]
    MalformedOrigin(&'static str),
    /// An object id is not 32 bytes.
    #[error("an object id is {0} bytes, not 32")]
    BadIdLength(usize),
}

/// A chunk list (ADR 0128 decision 2): a level, the total size of the content it covers, and
/// its children with their sizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkList {
    /// The list's level, 0 to 4.
    pub level: u8,
    /// The total size in bytes of the content the list covers.
    pub total_size: u64,
    /// The children's ids and sizes, in order.
    pub children: Vec<(ObjectId, u64)>,
}

/// A tree: entries in strictly ascending byte order of name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree<'a> {
    /// The entries, in order.
    pub entries: Vec<Entry<'a>>,
}

/// One tree entry: a name, a value and an optional non-canonical git mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    /// The entry's name: UTF-8, not empty, `.` or `..`, without `/` or NUL.
    pub name: &'a str,
    /// What the entry holds.
    pub value: EntryValue<'a>,
    /// The entry's mode in the git tree it was imported from, when it is not canonical.
    pub git_mode: Option<u32>,
}

/// What a tree entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryValue<'a> {
    /// A regular file or an executable file: its content id, executable bit, and size.
    File {
        /// The file's root object id: a blob or a chunk list.
        id: ObjectId,
        /// Whether the file is executable (`0o100755` rather than `0o100644`).
        executable: bool,
        /// The content's length in bytes.
        size: u64,
    },
    /// A symlink: the id of the blob holding its target.
    Symlink(ObjectId),
    /// A subdirectory: the id of its tree.
    Tree(ObjectId),
    /// A git submodule: the commit id jj holds (20 or 32 bytes).
    GitSubmodule(&'a [u8]),
}

/// A commit's author or committer, as jj's `Signature` and `Timestamp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person<'a> {
    /// The name.
    pub name: &'a str,
    /// The email address.
    pub email: &'a str,
    /// Milliseconds since the Unix epoch.
    pub millis: i64,
    /// Minutes east of UTC.
    pub tz_minutes: i32,
}

/// A commit (ADR 0128 decision 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit<'a> {
    /// Parent commit ids; at least one.
    pub parents: Vec<ObjectId>,
    /// Predecessor commit ids; not references.
    pub predecessors: Vec<ObjectId>,
    /// The root tree terms in `Merge`'s order; an odd count.
    pub trees: Vec<ObjectId>,
    /// Conflict labels: empty, or one per tree term when there is more than one term.
    pub labels: Vec<&'a str>,
    /// The 16-byte change id.
    pub change_id: [u8; 16],
    /// The commit description; UTF-8.
    pub description: &'a str,
    /// The author.
    pub author: Person<'a>,
    /// The committer.
    pub committer: Person<'a>,
    /// The raw body of the git commit this commit came from, or empty.
    pub git_origin: &'a [u8],
    /// The signature over the encoding up to this field, or empty.
    pub signature: &'a [u8],
}

/// A decoded object, borrowing from its encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Object<'a> {
    /// A blob's content.
    Blob(&'a [u8]),
    /// A chunk list.
    ChunkList(ChunkList),
    /// A symlink's target bytes.
    Symlink(&'a [u8]),
    /// A tree.
    Tree(Tree<'a>),
    /// A commit.
    Commit(Commit<'a>),
}

/// Decodes an encoding, checking every rule of ADR 0128 decision 2 that the bytes decide.
pub fn decode(_encoding: &[u8]) -> Result<Object<'_>, FormatError> {
    Err(FormatError::Invalid("not implemented"))
}

/// The kind of an object whose encoding begins with `encoding`'s first byte.
pub fn kind_of(_encoding: &[u8]) -> Result<Kind, FormatError> {
    Err(FormatError::Invalid("not implemented"))
}

impl Object<'_> {
    /// Appends the object's canonical encoding to `out`.
    pub fn encode(&self, _out: &mut Vec<u8>) {}

    /// The ids this object references (ADR 0128 decision 5): a commit's parents and trees, a
    /// tree's file, symlink and tree entries, and a chunk list's children.
    pub fn references(&self) -> impl Iterator<Item = ObjectId> + '_ {
        std::iter::empty()
    }
}

impl Commit<'_> {
    /// The length of the signed prefix of a commit encoding: everything up to and excluding
    /// the `signature` field, which is last.
    pub fn signed_prefix_len(_encoding: &[u8]) -> Result<usize, FormatError> {
        Err(FormatError::Invalid("not implemented"))
    }
}
