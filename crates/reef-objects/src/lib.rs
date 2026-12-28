//! Reef's object format (ADR 0128): the five object kinds and their canonical encodings,
//! `BLAKE3` identities, the `FastCDC` chunker and its gear table, and git object id
//! recomputation.
//!
//! The format record is [docs/object-format.md](../../docs/object-format.md). The crate links
//! no jj-lib, tokio, gRPC, protobuf or SQLite, so the executor and the store use it alike.

pub mod chunk;
#[cfg(feature = "git")]
pub mod git;
pub mod id;
pub mod object;

pub use chunk::{
    CHUNK_AVG, CHUNK_MAX, CHUNK_MIN, FileWriter, GEAR, GEAR_CONTEXT, MASK_L, MASK_S, cut, file_id,
};
pub use id::{CONTEXT, ID_LEN, Kind, ObjectId};
pub use object::{
    ChunkList, Commit, Entry, EntryValue, FormatError, GitMode, LIST_FANOUT, MAX_BLOB, MAX_OBJECT,
    MAX_WHOLE, Object, Person, Tree, decode, kind_of,
};
