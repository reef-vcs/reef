//! The five object kinds, their canonical encodings and the decoder (ADR 0128 decisions 1
//! and 2).

use reef_error::{Classify, ErrorKind};

use crate::id::{ID_LEN, Kind, ObjectId};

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

/// The classification of a format error: an encoding that does not decode is invalid input.
impl Classify for FormatError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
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
    pub git_mode: Option<GitMode<'a>>,
}

impl<'a> Entry<'a> {
    /// The mode git's tree holds for this entry, as the bytes before the space: its
    /// `git_mode`, or else its type's canonical spelling.
    pub fn mode_bytes(&self) -> &'a [u8] {
        self.git_mode
            .map_or_else(|| canonical_mode(&self.value), GitMode::as_bytes)
    }
}

/// A git mode that is not the canonical spelling for its entry's type: the bytes a git tree
/// held before the space (ADR 0128, amendment of 2026-12-27).
///
/// It is checked against the entry it is built for, so it belongs on that entry: moved to one
/// of another type, it encodes to bytes [`decode`] refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitMode<'a>(&'a [u8]);

impl<'a> GitMode<'a> {
    /// Checks `bytes` as the `git_mode` of an entry holding `value`: 1 to 16 octal digits of
    /// at most `0o177777`, of `value`'s type and executable bit, and not that type's canonical
    /// spelling. The decoder accepts exactly the modes this does.
    pub fn new(value: &EntryValue<'_>, bytes: &'a [u8]) -> Result<GitMode<'a>, FormatError> {
        if !(1..=16).contains(&bytes.len()) {
            return Err(FormatError::Invalid("a git_mode is not 1 to 16 bytes"));
        }
        let mode = octal_value(bytes).ok_or(FormatError::Invalid(
            "a git_mode byte is not an octal digit",
        ))?;
        if mode > 0o177_777 {
            return Err(FormatError::Invalid("a git_mode exceeds 0o177777"));
        }
        if bytes == canonical_mode(value) {
            return Err(FormatError::Invalid(
                "a git_mode is its type's canonical spelling",
            ));
        }
        // The type jj reads for a mode (gitoxide's `EntryMode::kind`), so two trees that
        // differ only in an entry's type cannot share a git id.
        let file_type = mode & 0o170_000;
        let of_its_type = match value {
            EntryValue::File { executable, .. } => {
                file_type == 0o100_000 && (mode & 0o100 != 0) == *executable
            }
            EntryValue::Symlink(_) => file_type == 0o120_000,
            EntryValue::Tree(_) => file_type == 0o040_000,
            EntryValue::GitSubmodule(_) => file_type == 0o160_000,
        };
        if !of_its_type {
            return Err(FormatError::Invalid(
                "a git_mode does not have its entry's type",
            ));
        }
        Ok(GitMode(bytes))
    }

    /// The mode as git's tree holds it.
    pub fn as_bytes(self) -> &'a [u8] {
        self.0
    }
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
    /// A symlink: the id of its symlink object (kind `0x03`), whose bytes are the target.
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
#[allow(
    clippy::large_enum_variant,
    reason = "the sketch's shape; callers match on the variant rather than store many Objects"
)]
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
/// A chunk list's children's kinds are checked as the children are read and by the store's
/// `COMPLETE` rule (ADR 0127 decision 7).
pub fn decode(encoding: &[u8]) -> Result<Object<'_>, FormatError> {
    let kind_byte = *encoding
        .first()
        .ok_or(FormatError::Truncated("the kind byte"))?;
    let kind = Kind::from_byte(kind_byte).ok_or(FormatError::UnknownKind(kind_byte))?;
    if encoding.len() > MAX_OBJECT {
        return Err(FormatError::Invalid("an object encoding exceeds 16 MiB"));
    }
    match kind {
        Kind::Blob => {
            let content = &encoding[1..];
            if content.len() > MAX_BLOB {
                return Err(FormatError::Invalid("a blob exceeds 262,144 bytes"));
            }
            Ok(Object::Blob(content))
        }
        Kind::ChunkList => decode_chunk_list(encoding),
        Kind::Symlink => {
            let target = &encoding[1..];
            if target.len() > 65_535 {
                return Err(FormatError::Invalid(
                    "a symlink target exceeds 65,535 bytes",
                ));
            }
            Ok(Object::Symlink(target))
        }
        Kind::Tree => decode_tree(encoding),
        Kind::Commit => Ok(Object::Commit(decode_commit(encoding)?.0)),
    }
}

/// The kind of an object whose encoding begins with `encoding`'s first byte.
pub fn kind_of(encoding: &[u8]) -> Result<Kind, FormatError> {
    let byte = *encoding
        .first()
        .ok_or(FormatError::Truncated("the kind byte"))?;
    Kind::from_byte(byte).ok_or(FormatError::UnknownKind(byte))
}

impl Object<'_> {
    /// Appends the object's canonical encoding to `out`.
    ///
    /// Callers must build only valid values: `encode` cannot fail and writes the fields as
    /// they are, while `decode` refuses an invalid encoding. Debug builds assert that the
    /// appended bytes decode to an object.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        match self {
            Object::Blob(content) => {
                out.push(Kind::Blob.byte());
                out.extend_from_slice(content);
            }
            Object::ChunkList(list) => {
                out.push(Kind::ChunkList.byte());
                out.push(list.level);
                put_uvarint(list.total_size, out);
                put_uvarint(list.children.len() as u64, out);
                for (id, size) in &list.children {
                    out.extend_from_slice(id.as_bytes());
                    put_uvarint(*size, out);
                }
            }
            Object::Symlink(target) => {
                out.push(Kind::Symlink.byte());
                out.extend_from_slice(target);
            }
            Object::Tree(tree) => {
                out.push(Kind::Tree.byte());
                put_uvarint(tree.entries.len() as u64, out);
                for entry in &tree.entries {
                    put_lbytes(entry.name.as_bytes(), out);
                    let git_mode = entry.git_mode;
                    match &entry.value {
                        EntryValue::File {
                            id,
                            executable,
                            size,
                        } => {
                            let base = if *executable { 0x02 } else { 0x01 };
                            out.push(mode_bit(base, git_mode));
                            out.extend_from_slice(id.as_bytes());
                            put_uvarint(*size, out);
                        }
                        EntryValue::Symlink(id) => {
                            out.push(mode_bit(0x03, git_mode));
                            out.extend_from_slice(id.as_bytes());
                        }
                        EntryValue::Tree(id) => {
                            out.push(mode_bit(0x04, git_mode));
                            out.extend_from_slice(id.as_bytes());
                        }
                        EntryValue::GitSubmodule(id) => {
                            out.push(mode_bit(0x05, git_mode));
                            put_lbytes(id, out);
                        }
                    }
                    if let Some(mode) = git_mode {
                        put_lbytes(mode.as_bytes(), out);
                    }
                }
            }
            Object::Commit(commit) => {
                out.push(Kind::Commit.byte());
                put_uvarint(commit.parents.len() as u64, out);
                for id in &commit.parents {
                    out.extend_from_slice(id.as_bytes());
                }
                put_uvarint(commit.predecessors.len() as u64, out);
                for id in &commit.predecessors {
                    out.extend_from_slice(id.as_bytes());
                }
                put_uvarint(commit.trees.len() as u64, out);
                for id in &commit.trees {
                    out.extend_from_slice(id.as_bytes());
                }
                put_uvarint(commit.labels.len() as u64, out);
                for label in &commit.labels {
                    put_lbytes(label.as_bytes(), out);
                }
                out.extend_from_slice(&commit.change_id);
                put_lbytes(commit.description.as_bytes(), out);
                encode_person(&commit.author, out);
                encode_person(&commit.committer, out);
                put_lbytes(commit.git_origin, out);
                put_lbytes(commit.signature, out);
            }
        }
        debug_assert!(
            decode(&out[start..]).is_ok(),
            "an encoded object must decode; callers build only valid values"
        );
    }

    /// The ids this object references (ADR 0128 decision 5): a commit's parents and trees, a
    /// tree's file, symlink and tree entries, and a chunk list's children. Predecessors and
    /// submodule ids are not references.
    ///
    /// A returned id can be [`ObjectId::ROOT_COMMIT`] (a root commit's parent) or
    /// [`ObjectId::EMPTY_TREE`]; neither is stored or sent (ADR 0128 decision 5), so walks
    /// must skip them.
    pub fn references(&self) -> impl Iterator<Item = ObjectId> + '_ {
        let mut ids = Vec::new();
        match self {
            Object::Blob(_) | Object::Symlink(_) => {}
            Object::ChunkList(list) => ids.extend(list.children.iter().map(|(id, _)| *id)),
            Object::Tree(tree) => {
                for entry in &tree.entries {
                    match &entry.value {
                        EntryValue::File { id, .. }
                        | EntryValue::Symlink(id)
                        | EntryValue::Tree(id) => ids.push(*id),
                        EntryValue::GitSubmodule(_) => {}
                    }
                }
            }
            Object::Commit(commit) => {
                ids.extend(commit.parents.iter().copied());
                ids.extend(commit.trees.iter().copied());
            }
        }
        ids.into_iter()
    }
}

impl Commit<'_> {
    /// The length of the signed prefix of a commit encoding: everything up to and excluding
    /// the `signature` field, which is last.
    pub fn signed_prefix_len(encoding: &[u8]) -> Result<usize, FormatError> {
        match decode(encoding)? {
            Object::Commit(_) => decode_commit(encoding).map(|(_, offset)| offset),
            _ => Err(FormatError::Invalid("not a commit")),
        }
    }
}

/// A tree entry's type byte, with the `git_mode` bit when the entry carries one.
fn mode_bit(base: u8, git_mode: Option<GitMode<'_>>) -> u8 {
    if git_mode.is_some() {
        base | 0x80
    } else {
        base
    }
}

/// The canonical git mode of a tree entry's type, as git spells it (ADR 0128 decision 2).
fn canonical_mode(value: &EntryValue<'_>) -> &'static [u8] {
    match value {
        EntryValue::File {
            executable: false, ..
        } => b"100644",
        EntryValue::File {
            executable: true, ..
        } => b"100755",
        EntryValue::Symlink(_) => b"120000",
        EntryValue::Tree(_) => b"40000",
        EntryValue::GitSubmodule(_) => b"160000",
    }
}

/// The value of a git mode's octal digits; `None` when there are none, one is not `0` to `7`,
/// or the value overflows.
pub(crate) fn octal_value(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u64, |value, &digit| match digit {
        b'0'..=b'7' => Some(value.checked_mul(8)? + u64::from(digit - b'0')),
        _ => None,
    })
}

fn put_uvarint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn put_lbytes(bytes: &[u8], out: &mut Vec<u8>) {
    put_uvarint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn encode_person(person: &Person<'_>, out: &mut Vec<u8>) {
    put_lbytes(person.name.as_bytes(), out);
    put_lbytes(person.email.as_bytes(), out);
    out.extend_from_slice(&person.millis.to_be_bytes());
    out.extend_from_slice(&person.tz_minutes.to_be_bytes());
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// A reader positioned after the kind byte.
    fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { data, pos: 1 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], FormatError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(FormatError::Truncated(what))?;
        let bytes = self
            .data
            .get(self.pos..end)
            .ok_or(FormatError::Truncated(what))?;
        self.pos = end;
        Ok(bytes)
    }

    fn byte(&mut self, what: &'static str) -> Result<u8, FormatError> {
        Ok(self.take(1, what)?[0])
    }

    /// An unsigned LEB128 in its shortest form, at most nine bytes (ADR 0128 decision 2).
    fn uvarint(&mut self, what: &'static str) -> Result<u64, FormatError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for index in 0..9 {
            let byte = self.byte(what)?;
            let low = u64::from(byte & 0x7f);
            if byte & 0x80 != 0 && index == 8 {
                return Err(FormatError::Varint("more than nine bytes"));
            }
            value |= low << shift;
            if byte & 0x80 == 0 {
                if index > 0 && low == 0 {
                    return Err(FormatError::Varint("not in its shortest form"));
                }
                return Ok(value);
            }
            shift += 7;
        }
        Err(FormatError::Varint("more than nine bytes"))
    }

    fn id(&mut self, what: &'static str) -> Result<ObjectId, FormatError> {
        let bytes = self.take(ID_LEN, what)?;
        ObjectId::from_bytes(bytes).map_err(|_| FormatError::Truncated(what))
    }

    fn lbytes(&mut self, what: &'static str) -> Result<&'a [u8], FormatError> {
        let len = self.uvarint(what)?;
        let len = usize::try_from(len).map_err(|_| FormatError::Truncated(what))?;
        self.take(len, what)
    }

    fn text(&mut self, what: &'static str) -> Result<&'a str, FormatError> {
        std::str::from_utf8(self.lbytes(what)?)
            .map_err(|_| FormatError::Invalid("a commit or tree text field is not UTF-8"))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::TrailingBytes)
        }
    }
}

fn decode_chunk_list(encoding: &[u8]) -> Result<Object<'_>, FormatError> {
    let mut r = Reader::new(encoding);
    let level = r.byte("the chunk list level")?;
    if level > 4 {
        return Err(FormatError::Invalid("a chunk list level is above 4"));
    }
    let total_size = r.uvarint("the total size")?;
    let count = r.uvarint("the child count")?;
    if !(2..=LIST_FANOUT as u64).contains(&count) {
        return Err(FormatError::Invalid(
            "a chunk list's count is outside 2..=1,024",
        ));
    }
    let count = usize::try_from(count)
        .map_err(|_| FormatError::Invalid("a chunk list's count exceeds usize"))?;
    let mut children = Vec::with_capacity(count);
    let mut sum = 0u64;
    for _ in 0..count {
        let id = r.id("a child id")?;
        let child_size = r.uvarint("a child size")?;
        if child_size == 0 {
            return Err(FormatError::Invalid("a chunk list child size is zero"));
        }
        sum = sum
            .checked_add(child_size)
            .ok_or(FormatError::Invalid("chunk list sizes overflow u64"))?;
        children.push((id, child_size));
    }
    if sum != total_size {
        return Err(FormatError::Invalid(
            "chunk list sizes do not sum to total_size",
        ));
    }
    r.finish()?;
    Ok(Object::ChunkList(ChunkList {
        level,
        total_size,
        children,
    }))
}

fn decode_tree(encoding: &[u8]) -> Result<Object<'_>, FormatError> {
    let mut r = Reader::new(encoding);
    let count = r.uvarint("the entry count")?;
    let count = usize::try_from(count)
        .map_err(|_| FormatError::Invalid("tree entry count exceeds usize"))?;
    // The smallest valid entry is 24 bytes: a one-byte name, a type byte, and a 20-byte
    // submodule id with its length. Refusing before reserving keeps a hostile 16 MiB tree
    // from asking for about 1.1 GiB.
    if count > r.remaining() / 24 {
        return Err(FormatError::Invalid(
            "tree entry count exceeds the encoding",
        ));
    }
    let mut entries = Vec::with_capacity(count);
    let mut previous: Option<&[u8]> = None;
    for _ in 0..count {
        let name_bytes = r.lbytes("a tree entry name")?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| FormatError::Invalid("a tree entry name is not UTF-8"))?;
        if name.is_empty() {
            return Err(FormatError::Invalid("a tree entry name is empty"));
        }
        if name == "." || name == ".." {
            return Err(FormatError::Invalid("a tree entry name is . or .."));
        }
        if name.bytes().any(|byte| byte == b'/' || byte == 0) {
            return Err(FormatError::Invalid("a tree entry name holds / or NUL"));
        }
        if let Some(prev) = previous
            && prev >= name_bytes
        {
            return Err(FormatError::Invalid(
                "tree entry names are not strictly ascending",
            ));
        }
        previous = Some(name_bytes);
        let type_byte = r.byte("a tree entry type")?;
        let has_mode = type_byte & 0x80 != 0;
        let base = type_byte & 0x7f;
        let value = match base {
            0x01 | 0x02 => {
                let id = r.id("a file id")?;
                let size = r.uvarint("a file size")?;
                EntryValue::File {
                    id,
                    executable: base == 0x02,
                    size,
                }
            }
            0x03 => EntryValue::Symlink(r.id("a symlink id")?),
            0x04 => EntryValue::Tree(r.id("a tree id")?),
            0x05 => {
                let id = r.lbytes("a submodule id")?;
                if id.len() != 20 && id.len() != 32 {
                    return Err(FormatError::Invalid(
                        "a git submodule id is not 20 or 32 bytes",
                    ));
                }
                EntryValue::GitSubmodule(id)
            }
            _ => return Err(FormatError::Invalid("unknown tree entry type")),
        };
        let git_mode = if has_mode {
            Some(GitMode::new(&value, r.lbytes("a git mode")?)?)
        } else {
            None
        };
        entries.push(Entry {
            name,
            value,
            git_mode,
        });
    }
    r.finish()?;
    Ok(Object::Tree(Tree { entries }))
}

/// Parses a commit encoding and returns it with the byte offset at which its signature field
/// starts.
fn decode_commit(encoding: &[u8]) -> Result<(Commit<'_>, usize), FormatError> {
    let mut r = Reader::new(encoding);
    let parent_count = r.uvarint("the parent count")?;
    if parent_count == 0 {
        return Err(FormatError::Invalid("a commit has no parent"));
    }
    if parent_count > (r.remaining() / ID_LEN) as u64 {
        return Err(FormatError::Invalid(
            "the parent count exceeds the encoding",
        ));
    }
    let parent_count = usize::try_from(parent_count)
        .map_err(|_| FormatError::Invalid("the parent count exceeds usize"))?;
    let mut parents = Vec::with_capacity(parent_count);
    for _ in 0..parent_count {
        parents.push(r.id("a parent id")?);
    }
    let predecessor_count = r.uvarint("the predecessor count")?;
    if predecessor_count > (r.remaining() / ID_LEN) as u64 {
        return Err(FormatError::Invalid(
            "the predecessor count exceeds the encoding",
        ));
    }
    let predecessor_count = usize::try_from(predecessor_count)
        .map_err(|_| FormatError::Invalid("the predecessor count exceeds usize"))?;
    let mut predecessors = Vec::with_capacity(predecessor_count);
    for _ in 0..predecessor_count {
        predecessors.push(r.id("a predecessor id")?);
    }
    let tree_count = r.uvarint("the tree count")?;
    if tree_count == 0 || tree_count % 2 == 0 {
        return Err(FormatError::Invalid(
            "a commit's tree terms count must be odd and at least one",
        ));
    }
    if tree_count > (r.remaining() / ID_LEN) as u64 {
        return Err(FormatError::Invalid("the tree count exceeds the encoding"));
    }
    let tree_count = usize::try_from(tree_count)
        .map_err(|_| FormatError::Invalid("the tree count exceeds usize"))?;
    let mut trees = Vec::with_capacity(tree_count);
    for _ in 0..tree_count {
        trees.push(r.id("a tree id")?);
    }
    let label_count = r.uvarint("the label count")?;
    if label_count != 0
        && !(tree_count > 1 && usize::try_from(label_count).is_ok_and(|n| n == tree_count))
    {
        return Err(FormatError::Invalid(
            "a commit's labels count must be zero, or equal to the tree terms when there is more than one",
        ));
    }
    if label_count > r.remaining() as u64 {
        return Err(FormatError::Invalid("the label count exceeds the encoding"));
    }
    let label_count = usize::try_from(label_count)
        .map_err(|_| FormatError::Invalid("the label count exceeds usize"))?;
    let mut labels = Vec::with_capacity(label_count);
    for _ in 0..label_count {
        labels.push(r.text("a commit label")?);
    }
    let change_id_bytes = r.take(16, "the change id")?;
    let mut change_id = [0u8; 16];
    change_id.copy_from_slice(change_id_bytes);
    let description = r.text("the description")?;
    let author = decode_person(&mut r)?;
    let committer = decode_person(&mut r)?;
    let git_origin = r.lbytes("the git origin")?;
    let signature_offset = r.pos;
    let signature = r.lbytes("the signature")?;
    r.finish()?;
    Ok((
        Commit {
            parents,
            predecessors,
            trees,
            labels,
            change_id,
            description,
            author,
            committer,
            git_origin,
            signature,
        },
        signature_offset,
    ))
}

fn decode_person<'a>(r: &mut Reader<'a>) -> Result<Person<'a>, FormatError> {
    let name = r.text("a signature name")?;
    let email = r.text("a signature email")?;
    let millis = i64::from_be_bytes(
        r.take(8, "a timestamp")?
            .try_into()
            .map_err(|_| FormatError::Truncated("a timestamp"))?,
    );
    let tz_minutes = i32::from_be_bytes(
        r.take(4, "a timezone")?
            .try_into()
            .map_err(|_| FormatError::Truncated("a timezone"))?,
    );
    Ok(Person {
        name,
        email,
        millis,
        tz_minutes,
    })
}
