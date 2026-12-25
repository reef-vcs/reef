//! Object ids: BLAKE3 with Reef's derived key over an object's canonical encoding
//! (ADR 0128 decision 1).

use std::fmt;

use reef_error::{Classify, ErrorKind};

use crate::object::FormatError;

/// Length of an object id in bytes.
pub const ID_LEN: usize = 32;

/// The BLAKE3 derive-key context of every object id (ADR 0128 decision 1).
pub const CONTEXT: &str = "reef-vcs object v1";

/// An object identity: `BLAKE3::derive_key(CONTEXT, encoding)` (ADR 0128 decision 1).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId([u8; ID_LEN]);

impl ObjectId {
    /// The root commit's id (32 zero bytes), which is never stored or sent (ADR 0128 decision 5).
    pub const ROOT_COMMIT: ObjectId = ObjectId([0; ID_LEN]);

    /// The empty tree's id: the id of `[0x04, 0x00]` (ADR 0128 decision 5).
    pub const EMPTY_TREE: ObjectId = ObjectId([
        0x8c, 0x78, 0xe4, 0xdb, 0xaf, 0xd0, 0xde, 0xac, 0x3a, 0x94, 0xf2, 0x97, 0xae, 0x82, 0xb3,
        0xa4, 0xe9, 0xe0, 0x49, 0x84, 0x96, 0x99, 0xe0, 0x1b, 0xc0, 0x3f, 0x93, 0x6f, 0x6c, 0x68,
        0x1c, 0x44,
    ]);

    /// The id of an object's canonical encoding: `BLAKE3::derive_key(CONTEXT, encoding)`.
    pub fn of(encoding: &[u8]) -> ObjectId {
        ObjectId(blake3::derive_key(CONTEXT, encoding))
    }

    /// An id from its 32 bytes.
    pub fn from_bytes(b: &[u8]) -> Result<Self, FormatError> {
        if b.len() != ID_LEN {
            return Err(FormatError::BadIdLength(b.len()));
        }
        let mut bytes = [0u8; ID_LEN];
        bytes.copy_from_slice(b);
        Ok(ObjectId(bytes))
    }

    /// The id's 32 bytes.
    pub fn as_bytes(&self) -> &[u8; ID_LEN] {
        &self.0
    }

    /// The id as 64 lowercase hex digits.
    pub fn hex(&self) -> String {
        let mut out = String::with_capacity(ID_LEN * 2);
        for byte in self.0 {
            use fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

/// The five object kinds and their kind bytes (ADR 0128 decision 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Kind {
    /// A file's content, at most 256 KiB (`0x01`).
    Blob = 1,
    /// A chunk list over blobs or lower-level chunk lists (`0x02`).
    ChunkList = 2,
    /// A symlink's target (`0x03`).
    Symlink = 3,
    /// A directory (`0x04`).
    Tree = 4,
    /// A commit (`0x05`).
    Commit = 5,
}

impl Kind {
    /// The kind of an object whose encoding starts with `byte`, if any.
    pub fn from_byte(byte: u8) -> Option<Kind> {
        match byte {
            1 => Some(Kind::Blob),
            2 => Some(Kind::ChunkList),
            3 => Some(Kind::Symlink),
            4 => Some(Kind::Tree),
            5 => Some(Kind::Commit),
            _ => None,
        }
    }

    /// The kind byte.
    pub fn byte(self) -> u8 {
        self as u8
    }
}

/// The classification of a format error: an encoding that does not decode is invalid input.
impl Classify for FormatError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}
