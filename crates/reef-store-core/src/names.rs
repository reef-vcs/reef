//! Names, ids and the ref key: `reef.store.v1`'s naming rules (ADR 0127
//! decisions 5, 7, 9 and 10).

use std::fmt;
use std::str::FromStr;

use reef_api::store::v1;
use reef_objects::ObjectId;

use crate::limits::MAX_AGENT_BYTES;

/// One ref's key: a bookmark name or a change id.
///
/// The derived order is the refs table's `(kind, name COLLATE "C")`: every
/// bookmark before every change id, names in byte order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefKey {
    /// A bookmark name.
    Bookmark(String),
    /// A 32-hex change id.
    ChangeId(String),
}

impl RefKey {
    /// The ref as the protocol names it: `bookmark:<name>` or
    /// `change:<change id>`.
    pub fn label(&self) -> String {
        match self {
            RefKey::Bookmark(name) => format!("bookmark:{name}"),
            RefKey::ChangeId(id) => format!("change:{id}"),
        }
    }

    /// The ref as a wire message.
    pub fn wire(&self) -> v1::Ref {
        v1::Ref {
            name: Some(match self {
                RefKey::Bookmark(name) => v1::r#ref::Name::Bookmark(name.clone()),
                RefKey::ChangeId(id) => v1::r#ref::Name::ChangeId(id.clone()),
            }),
        }
    }

    /// The ref `wire` names, when it is well formed.
    pub fn from_wire(wire: &v1::Ref) -> Option<RefKey> {
        match wire.name.as_ref()? {
            v1::r#ref::Name::Bookmark(name) if is_bookmark_ref(name) => {
                Some(RefKey::Bookmark(name.clone()))
            }
            v1::r#ref::Name::ChangeId(id) if is_lower_hex(id, 32) => {
                Some(RefKey::ChangeId(id.clone()))
            }
            _ => None,
        }
    }

    /// The refs table's `kind`: 1 bookmark, 2 change id.
    pub fn kind(&self) -> i16 {
        match self {
            RefKey::Bookmark(_) => 1,
            RefKey::ChangeId(_) => 2,
        }
    }

    /// The refs table's `name`: the bookmark name or the change id.
    pub fn name(&self) -> &str {
        match self {
            RefKey::Bookmark(name) | RefKey::ChangeId(name) => name,
        }
    }
}

/// A store repository's id: 64 bits shown as 16 lowercase hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoId(pub u64);

impl RepoId {
    /// The id as the `bigint` column holds it (two's complement).
    pub fn as_i64(self) -> i64 {
        self.0.cast_signed()
    }

    /// The id from the `bigint` column's bits.
    pub fn from_i64(value: i64) -> RepoId {
        RepoId(value.cast_unsigned())
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl FromStr for RepoId {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if !is_lower_hex(text, 16) {
            return Err(());
        }
        u64::from_str_radix(text, 16).map(RepoId).map_err(|_| ())
    }
}

/// A repository reference: a 16-hex id first, then a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepositoryRef<'a> {
    /// A 16-hex repository id.
    Id(RepoId),
    /// A repository name.
    Name(&'a str),
}

/// `text` as an id when it is 16 lowercase hex digits, otherwise as a name.
pub fn repository_ref(text: &str) -> RepositoryRef<'_> {
    match text.parse::<RepoId>() {
        Ok(id) => RepositoryRef::Id(id),
        Err(()) => RepositoryRef::Name(text),
    }
}

/// The longest repository name: four segments of 63 bytes and their slashes.
pub const MAX_REPOSITORY_NAME_BYTES: usize = 4 * 63 + 3;

/// Whether `name` is a repository name: one to four segments joined by `/`,
/// each matching `[a-z0-9][a-z0-9._-]{0,62}`.
pub fn is_repository_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('/').count() <= 4
        && name.split('/').all(|segment| {
            let mut bytes = segment.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && segment.len() <= 63
                && bytes.all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        })
}

/// Whether `name` is a bookmark name: non-empty UTF-8 of at most 255 bytes
/// with no control characters. `/` and other visible characters are allowed,
/// as jj and git accept `feature/x`.
pub fn is_bookmark_ref(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control)
}

/// Whether `text` is `len` lowercase hex digits.
pub fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The 32-byte object id `hex` is, when it is 64 lowercase hex digits.
pub fn parse_object_id(hex: &str) -> Option<ObjectId> {
    let bytes = parse_lower_hex::<32>(hex)?;
    ObjectId::from_bytes(&bytes).ok()
}

/// The 16-byte change id `hex` is, when it is 32 lowercase hex digits.
pub fn parse_change_id(hex: &str) -> Option<[u8; 16]> {
    parse_lower_hex::<16>(hex)
}

fn parse_lower_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if !is_lower_hex(text, N * 2) {
        return None;
    }
    let mut out = [0u8; N];
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[index] = u8::try_from(hi * 16 + lo).ok()?;
    }
    Some(out)
}

/// Whether `id` is the root commit or the empty tree: never stored or sent, so
/// walks skip it (ADR 0128 decision 5).
pub fn special(id: ObjectId) -> bool {
    id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE
}

/// Whether `agent` is a visible-ASCII `reef-agent` value of at most 256 bytes.
pub fn visible_agent(agent: &str) -> bool {
    agent.len() <= MAX_AGENT_BYTES && agent.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

/// SHA-256 of `bytes`, as 64 lowercase hex digits.
pub fn hash_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    hex_of(digest.as_ref())
}

/// `bytes` as lowercase hex digits.
pub fn hex_of(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            use fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}
