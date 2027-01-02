//! Object verification, completeness edge rules and PUT validation (ADR 0127
//! decisions 6, 7 and 8; ADR 0128).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::{EntryValue, FormatError, ID_LEN, Kind, Object, ObjectId, decode};
use tonic::Status;

use crate::errors::invalid_argument;
use crate::limits::{
    MAX_BATCH_BYTES, MAX_BATCH_ENTRIES, MAX_CHECK_IDS, MAX_COMMIT_PARENTS, MAX_COMMIT_TREES,
    MAX_OBJECT, MAX_PART,
};

/// What a stored object's row records about it, for its parent's edge checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The object's kind.
    pub kind: Kind,
    /// A blob's byte length or a chunk list's `total_size`.
    pub content_size: Option<u64>,
    /// A chunk list's level.
    pub level: Option<u8>,
}

/// What one edge of an object's closure requires of its child (ADR 0127
/// decision 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    /// A commit's parent, or a change ref's target.
    Commit,
    /// A commit's tree or a tree entry's subtree.
    Tree,
    /// A tree entry's symlink.
    Symlink,
    /// A tree entry's file: a blob or chunk list of `size` bytes.
    File {
        /// The size the entry records.
        size: u64,
    },
    /// A chunk list's child.
    Chunk {
        /// The parent chunk list's level.
        parent_level: u8,
        /// Whether this child is the parent's last.
        last: bool,
        /// The size the parent records for this child.
        size: u64,
    },
}

/// One object's requirement on one child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    /// The child's id.
    pub id: ObjectId,
    /// What the child must be.
    pub expect: Expect,
}

/// Whether `facts` satisfies `expect` (ADR 0127 decision 7).
pub fn satisfies(expect: Expect, facts: &Facts) -> bool {
    match expect {
        Expect::Commit => facts.kind == Kind::Commit,
        Expect::Tree => facts.kind == Kind::Tree,
        Expect::Symlink => facts.kind == Kind::Symlink,
        Expect::File { size } => {
            matches!(facts.kind, Kind::Blob | Kind::ChunkList) && facts.content_size == Some(size)
        }
        Expect::Chunk {
            parent_level,
            last,
            size,
        } => {
            if facts.content_size != Some(size) {
                return false;
            }
            if parent_level == 0 {
                facts.kind == Kind::Blob
            } else if last {
                match facts.kind {
                    Kind::Blob => true,
                    Kind::ChunkList => facts.level.is_some_and(|level| level < parent_level),
                    _ => false,
                }
            } else {
                facts.kind == Kind::ChunkList
                    && facts.level.is_some_and(|level| level + 1 == parent_level)
            }
        }
    }
}

/// A verified object: its id, canonical bytes, facts and edges.
#[derive(Clone, Debug)]
pub struct Verified {
    /// The object's id.
    pub id: ObjectId,
    /// Its canonical encoding.
    pub encoding: Arc<[u8]>,
    /// Its facts.
    pub facts: Facts,
    /// Its references with their expectations, without `ROOT_COMMIT` and
    /// `EMPTY_TREE`.
    pub edges: Vec<Edge>,
    /// A commit's parent count.
    pub parent_count: u16,
    /// A commit's change id.
    pub change_id: Option<[u8; 16]>,
    /// A limit of the store that it is over, well formed as it is.
    over: Option<OverLimit>,
}

/// What a commit names too many of for a store to take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverLimit {
    /// The limit's name, as a refusal's `limit` metadata has it.
    pub limit: &'static str,
    /// What the commit names too many of: `parents` or `trees`.
    pub what: &'static str,
    /// How many it names.
    pub count: usize,
    /// The most a store takes.
    pub most: usize,
}

/// The limit of a store that a commit of `parents` parents and `trees` tree
/// terms is over, if it is over one. A term counts each time it appears.
pub fn over_commit_limits(parents: usize, trees: usize) -> Option<OverLimit> {
    [
        ("commit_parents", "parents", parents, MAX_COMMIT_PARENTS),
        ("commit_trees", "trees", trees, MAX_COMMIT_TREES),
    ]
    .into_iter()
    .find(|(_, _, count, most)| count > most)
    .map(|(limit, what, count, most)| OverLimit {
        limit,
        what,
        count,
        most,
    })
}

fn over_a_limit(object: &Object<'_>) -> Option<OverLimit> {
    let Object::Commit(commit) = object else {
        return None;
    };
    over_commit_limits(commit.parents.len(), commit.trees.len())
}

impl Verified {
    /// Refuses an upload of an object that is over a limit of the store,
    /// naming it, so that a client can say which commit it is.
    fn within_limits(self) -> Result<Self, Status> {
        let Some(over) = self.over else {
            return Ok(self);
        };
        let OverLimit {
            limit,
            what,
            count,
            most,
        } = over;
        Err(invalid_argument(
            "",
            format!(
                "commit {} names {count} {what}; a store takes at most {most}",
                self.id.hex()
            ),
            std::collections::BTreeMap::from([
                ("limit".to_owned(), limit.to_owned()),
                ("count".to_owned(), count.to_string()),
                ("id".to_owned(), self.id.hex()),
            ]),
        ))
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one exhaustive match over the five object kinds, each in its ADR 0127 decision 7 shape"
)]
fn describe(object: &Object<'_>) -> (Facts, Vec<Edge>, u16, Option<[u8; 16]>) {
    match object {
        Object::Blob(bytes) => (
            Facts {
                kind: Kind::Blob,
                content_size: Some(bytes.len() as u64),
                level: None,
            },
            Vec::new(),
            0,
            None,
        ),
        Object::Symlink(_) => (
            Facts {
                kind: Kind::Symlink,
                content_size: None,
                level: None,
            },
            Vec::new(),
            0,
            None,
        ),
        Object::ChunkList(list) => {
            let count = list.children.len();
            let edges = list
                .children
                .iter()
                .enumerate()
                .map(|(index, (child, size))| Edge {
                    id: *child,
                    expect: Expect::Chunk {
                        parent_level: list.level,
                        last: index + 1 == count,
                        size: *size,
                    },
                })
                .collect();
            (
                Facts {
                    kind: Kind::ChunkList,
                    content_size: Some(list.total_size),
                    level: Some(list.level),
                },
                edges,
                0,
                None,
            )
        }
        Object::Tree(tree) => {
            let mut edges = Vec::new();
            for entry in &tree.entries {
                match &entry.value {
                    EntryValue::File { id, size, .. } => edges.push(Edge {
                        id: *id,
                        expect: Expect::File { size: *size },
                    }),
                    EntryValue::Symlink(id) => edges.push(Edge {
                        id: *id,
                        expect: Expect::Symlink,
                    }),
                    EntryValue::Tree(id) => {
                        if *id != ObjectId::EMPTY_TREE {
                            edges.push(Edge {
                                id: *id,
                                expect: Expect::Tree,
                            });
                        }
                    }
                    EntryValue::GitSubmodule(_) => {}
                }
            }
            (
                Facts {
                    kind: Kind::Tree,
                    content_size: None,
                    level: None,
                },
                edges,
                0,
                None,
            )
        }
        Object::Commit(commit) => {
            let mut edges = Vec::new();
            for parent in &commit.parents {
                if *parent != ObjectId::ROOT_COMMIT {
                    edges.push(Edge {
                        id: *parent,
                        expect: Expect::Commit,
                    });
                }
            }
            for tree in &commit.trees {
                if *tree != ObjectId::EMPTY_TREE {
                    edges.push(Edge {
                        id: *tree,
                        expect: Expect::Tree,
                    });
                }
            }
            (
                Facts {
                    kind: Kind::Commit,
                    content_size: None,
                    level: None,
                },
                edges,
                u16::try_from(commit.parents.len()).unwrap_or(u16::MAX),
                Some(commit.change_id),
            )
        }
    }
}

/// Verifies an encoding: its id, then that it decodes.
pub fn verify(encoding: &[u8]) -> Result<Verified, FormatError> {
    let id = ObjectId::of(encoding);
    let object = decode(encoding)?;
    let (facts, edges, parent_count, change_id) = describe(&object);
    Ok(Verified {
        id,
        encoding: Arc::from(encoding),
        facts,
        edges,
        parent_count,
        change_id,
        over: over_a_limit(&object),
    })
}

/// Decodes an encoding into its facts and edges, without hashing it.
pub fn inspect(encoding: &[u8]) -> Result<(Facts, Vec<Edge>), FormatError> {
    let object = decode(encoding)?;
    let (facts, edges, _, _) = describe(&object);
    Ok((facts, edges))
}

/// A validated part of a large object.
#[derive(Clone, Debug)]
pub struct ValidPart {
    /// The object's id.
    pub id: ObjectId,
    /// The object's total size.
    pub size: u64,
    /// This part's offset.
    pub offset: u64,
    /// This part's bytes.
    pub data: Vec<u8>,
}

/// A validated `PutObjects` request.
#[derive(Clone, Debug)]
pub struct ValidPut {
    /// The repository named by the request.
    pub repository: String,
    /// The verified whole objects, in request order.
    pub wholes: Vec<Verified>,
    /// The validated parts, in request order.
    pub parts: Vec<ValidPart>,
}

fn object_invalid_whole(index: usize, why: &str) -> Status {
    invalid_argument(
        reef_api::error::OBJECT_INVALID,
        format!("object {index} is not a valid object: {why}"),
        std::collections::BTreeMap::from([
            ("index".to_owned(), index.to_string()),
            ("why".to_owned(), why.to_owned()),
        ]),
    )
}

fn object_invalid_id(id: &ObjectId, why: &str) -> Status {
    invalid_argument(
        reef_api::error::OBJECT_INVALID,
        format!("object {} is not valid: {why}", id.hex()),
        std::collections::BTreeMap::from([
            ("id".to_owned(), id.hex()),
            ("why".to_owned(), why.to_owned()),
        ]),
    )
}

fn object_too_large(
    message: impl Into<String>,
    metadata: std::collections::BTreeMap<String, String>,
) -> Status {
    invalid_argument(reef_api::error::OBJECT_TOO_LARGE, message, metadata)
}

fn batch_too_large(message: impl Into<String>) -> Status {
    invalid_argument(
        reef_api::error::BATCH_TOO_LARGE,
        message,
        std::collections::BTreeMap::new(),
    )
}

/// Validates a `PutObjects` request (ADR 0127 decision 7).
#[allow(
    clippy::too_many_lines,
    reason = "the brief's request checks in ADR 0127 decision 7's order; each refusal is one check"
)]
pub fn validate_put(request: v1::PutObjectsRequest) -> Result<ValidPut, Status> {
    let entries = request.objects.len() + request.parts.len();
    if entries > MAX_BATCH_ENTRIES {
        return Err(batch_too_large(format!(
            "PutObjects names {entries} entries; at most {MAX_BATCH_ENTRIES}"
        )));
    }
    let bytes: usize = request
        .objects
        .iter()
        .map(Vec::len)
        .chain(request.parts.iter().map(|part| part.data.len()))
        .fold(0usize, usize::saturating_add);
    if bytes > MAX_BATCH_BYTES {
        return Err(batch_too_large(format!(
            "PutObjects carries {bytes} bytes; at most {MAX_BATCH_BYTES}"
        )));
    }
    for (index, object) in request.objects.iter().enumerate() {
        if object.len() > MAX_PART {
            return Err(object_too_large(
                format!("object {index} is over {MAX_PART} bytes"),
                std::collections::BTreeMap::from([("index".to_owned(), index.to_string())]),
            ));
        }
    }
    for part in &request.parts {
        if part.id.len() != ID_LEN {
            return Err(invalid_argument(
                "",
                format!("a part's id is {} bytes, not {ID_LEN}", part.id.len()),
                std::collections::BTreeMap::new(),
            ));
        }
        if part.size > MAX_OBJECT as u64 {
            return Err(object_too_large(
                format!("an object of {} bytes is over {MAX_OBJECT}", part.size),
                std::collections::BTreeMap::new(),
            ));
        }
        if part.data.len() > MAX_PART {
            return Err(object_too_large(
                format!("a part of {} bytes is over {MAX_PART}", part.data.len()),
                std::collections::BTreeMap::new(),
            ));
        }
        if part.size <= MAX_PART as u64 {
            return Err(invalid_argument(
                "",
                "a part is for an object over 1 MiB",
                std::collections::BTreeMap::new(),
            ));
        }
        if part.offset % MAX_PART as u64 != 0 {
            return Err(invalid_argument(
                "",
                "a part's offset is not a multiple of 1 MiB",
                std::collections::BTreeMap::new(),
            ));
        }
        if !(part.data.is_empty() && part.offset == 0) {
            if part.offset >= part.size {
                return Err(invalid_argument(
                    "",
                    "a part's offset is at or past the object's size",
                    std::collections::BTreeMap::new(),
                ));
            }
            let expected =
                usize::try_from((part.size - part.offset).min(MAX_PART as u64)).unwrap_or(MAX_PART);
            if part.data.len() != expected {
                return Err(invalid_argument(
                    "",
                    "a part's data does not match its offset and the object's size",
                    std::collections::BTreeMap::new(),
                ));
            }
        }
    }
    let mut wholes = Vec::with_capacity(request.objects.len());
    for (index, object) in request.objects.iter().enumerate() {
        let verified =
            verify(object).map_err(|error| object_invalid_whole(index, &error.to_string()))?;
        wholes.push(verified.within_limits()?);
    }
    let mut parts = Vec::with_capacity(request.parts.len());
    for part in request.parts {
        let id = ObjectId::from_bytes(&part.id).map_err(|_| {
            invalid_argument(
                "",
                "an object id is not 32 bytes",
                std::collections::BTreeMap::new(),
            )
        })?;
        parts.push(ValidPart {
            id,
            size: part.size,
            offset: part.offset,
            data: part.data,
        });
    }
    Ok(ValidPut {
        repository: request.repository,
        wholes,
        parts,
    })
}

/// Validates a `CheckObjects` request's ids.
pub fn validate_check(request: &v1::CheckObjectsRequest) -> Result<Vec<ObjectId>, Status> {
    validate_ids("CheckObjects", &request.ids)
}

/// Validates a `ConfirmObjects` request's ids.
pub fn validate_confirm(request: &v1::ConfirmObjectsRequest) -> Result<Vec<ObjectId>, Status> {
    validate_ids("ConfirmObjects", &request.ids)
}

fn validate_ids(rpc: &str, ids: &[Vec<u8>]) -> Result<Vec<ObjectId>, Status> {
    if ids.len() > MAX_CHECK_IDS {
        return Err(invalid_argument(
            "",
            format!("{rpc} names {} ids; at most {MAX_CHECK_IDS}", ids.len()),
            std::collections::BTreeMap::new(),
        ));
    }
    for id in ids {
        if id.len() != ID_LEN {
            return Err(invalid_argument(
                "",
                format!("an object id is {} bytes, not {ID_LEN}", id.len()),
                std::collections::BTreeMap::new(),
            ));
        }
    }
    ids.iter()
        .map(|id| ObjectId::from_bytes(id))
        .collect::<Result<_, _>>()
        .map_err(|_| {
            invalid_argument(
                "",
                "an object id is not 32 bytes",
                std::collections::BTreeMap::new(),
            )
        })
}

/// The state of a caller's partial upload of one large object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partial {
    /// The object's total size.
    pub size: u64,
    /// The bytes already held.
    pub received: u64,
}

/// What one part does to a partial upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartStep {
    /// An empty part at offset 0 probes the upload; `received` is held.
    Probe {
        /// The bytes already held.
        received: u64,
    },
    /// A part not at `received` is ignored; `received` is held.
    Ignore {
        /// The bytes already held.
        received: u64,
    },
    /// A non-final part appends; `received` is the new total held.
    Append {
        /// The bytes now held.
        received: u64,
    },
    /// The final part completes the object.
    Complete,
}

/// Applies one part's rules against the partial upload held for its caller.
pub fn part_step(existing: Option<&Partial>, part: &ValidPart) -> Result<PartStep, Status> {
    if let Some(existing) = existing
        && existing.size != part.size
    {
        return Err(object_invalid_id(&part.id, SIZE_DIFFERS));
    }
    let received = existing.map_or(0, |partial| partial.received);
    if part.data.is_empty() && part.offset == 0 {
        return Ok(PartStep::Probe { received });
    }
    if part.offset != received {
        return Ok(PartStep::Ignore { received });
    }
    let after = received.saturating_add(part.data.len() as u64);
    if after == part.size {
        Ok(PartStep::Complete)
    } else {
        Ok(PartStep::Append { received: after })
    }
}

/// Refuses parts whose sizes cannot go together, so that a call is refused
/// for them before any of it is stored: two of one object that disagree, or
/// one that disagrees with the caller's upload of it, whose sizes are
/// `uploads`. Nothing is asked of a part whose object is `held`, stored
/// already or by the call's whole objects: its size is not looked at.
#[allow(
    clippy::implicit_hasher,
    reason = "callers hold their own maps, as for `batch_complete`"
)]
pub fn check_part_sizes(
    parts: &[ValidPart],
    uploads: &HashMap<ObjectId, u64>,
    held: impl Fn(&ObjectId) -> bool,
) -> Result<(), Status> {
    let mut sizes: HashMap<ObjectId, u64> = HashMap::new();
    for part in parts {
        if held(&part.id) {
            continue;
        }
        let size = sizes
            .entry(part.id)
            .or_insert_with(|| uploads.get(&part.id).copied().unwrap_or(part.size));
        if *size != part.size {
            return Err(object_invalid_id(&part.id, SIZE_DIFFERS));
        }
    }
    Ok(())
}

const SIZE_DIFFERS: &str = "the part's size differs from the partial upload's";

/// Whether `part` would complete the partial upload `existing`, by
/// `part_step`'s own rule.
pub fn completes_part(existing: Option<&Partial>, part: &ValidPart) -> bool {
    existing.is_some() && matches!(part_step(existing, part), Ok(PartStep::Complete))
}

/// Verifies an assembled large object against its id.
pub fn verify_assembled(id: ObjectId, bytes: &[u8]) -> Result<Verified, Status> {
    if ObjectId::of(bytes) != id {
        return Err(object_invalid_id(
            &id,
            "the assembled bytes hash to another id",
        ));
    }
    let verified = verify(bytes).map_err(|error| object_invalid_id(&id, &error.to_string()))?;
    verified.within_limits()
}

/// What is known about a stored object when its parent arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Known {
    /// The stored object's facts.
    pub facts: Facts,
    /// Whether its closure is already known complete.
    pub complete: bool,
}

/// Computes the `complete` flag of every object in `new`, children first even
/// when a parent precedes its child in one call. Each edge is read once,
/// whatever order the objects come in.
#[allow(
    clippy::implicit_hasher,
    reason = "the sketch fixes HashMap; callers hold their own maps"
)]
pub fn batch_complete<V: Borrow<Verified>>(
    new: &[V],
    known: &HashMap<ObjectId, Known>,
) -> Vec<bool> {
    let index_of: HashMap<ObjectId, usize> = new
        .iter()
        .enumerate()
        .map(|(index, object)| (object.borrow().id, index))
        .collect();
    let mut complete: Vec<Option<bool>> = vec![None; new.len()];
    // An explicit stack: a chain is as deep as it is long. An id is the hash
    // of what names its children, so no object is under itself.
    let mut stack: Vec<(usize, bool)> = (0..new.len()).map(|index| (index, false)).collect();
    while let Some((index, children_done)) = stack.pop() {
        if complete[index].is_some() {
            continue;
        }
        let edges = &new[index].borrow().edges;
        if !children_done {
            stack.push((index, true));
            stack.extend(
                edges
                    .iter()
                    .filter_map(|edge| index_of.get(&edge.id))
                    .filter(|child| complete[**child].is_none())
                    .map(|child| (*child, false)),
            );
            continue;
        }
        let ready = edges.iter().all(|edge| {
            if let Some(&child) = index_of.get(&edge.id) {
                complete[child] == Some(true) && satisfies(edge.expect, &new[child].borrow().facts)
            } else {
                known
                    .get(&edge.id)
                    .is_some_and(|child| child.complete && satisfies(edge.expect, &child.facts))
            }
        });
        complete[index] = Some(ready);
    }
    complete
        .into_iter()
        .map(|complete| complete == Some(true))
        .collect()
}

/// The `edges` column: 32-byte child ids in `references()` order.
pub fn edge_ids(edges: &[Edge]) -> Vec<u8> {
    let mut out = Vec::with_capacity(edges.len() * ID_LEN);
    for edge in edges {
        out.extend_from_slice(edge.id.as_bytes());
    }
    out
}

/// Parses the `edges` column back into child ids.
pub fn parse_edge_ids(bytes: &[u8]) -> Vec<ObjectId> {
    bytes
        .as_chunks::<ID_LEN>()
        .0
        .iter()
        .filter_map(|chunk| ObjectId::from_bytes(chunk).ok())
        .collect()
}

/// `ms` as a protobuf timestamp.
pub fn ts(ms: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: i32::try_from(ms.rem_euclid(1000) * 1_000_000).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use reef_objects::{ChunkList, Entry, EntryValue, Object, Person, Tree};

    use super::*;
    use crate::limits::MAX_PART;

    fn encode(object: &Object<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        object.encode(&mut bytes);
        bytes
    }

    fn verified(object: &Object<'_>) -> Verified {
        verify(&encode(object)).expect("a valid object verifies")
    }

    fn part(id: ObjectId, size: u64, offset: u64, data: Vec<u8>) -> ValidPart {
        ValidPart {
            id,
            size,
            offset,
            data,
        }
    }

    #[test]
    fn verify_refuses_bytes_that_do_not_decode() {
        assert!(verify(&[0xff, 0x00]).is_err());
        assert!(verify(&[]).is_err());
        let encoding = encode(&Object::Blob(b"hello"));
        let checked = verify(&encoding).expect("a blob verifies");
        assert_eq!(checked.id, ObjectId::of(&encoding));
        assert_eq!(checked.facts.kind, Kind::Blob);
        assert_eq!(checked.facts.content_size, Some(5));
        assert_eq!(checked.facts.level, None);
        assert_eq!(checked.edges.len(), 0);
        assert!(checked.change_id.is_none());
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one assertion per Expect arm in one table"
    )]
    fn satisfies_follows_0127_decision_7() {
        let blob = |size| Facts {
            kind: Kind::Blob,
            content_size: Some(size),
            level: None,
        };
        let chunk = |level, size| Facts {
            kind: Kind::ChunkList,
            content_size: Some(size),
            level: Some(level),
        };
        let tree = Facts {
            kind: Kind::Tree,
            content_size: None,
            level: None,
        };
        let symlink = Facts {
            kind: Kind::Symlink,
            content_size: None,
            level: None,
        };
        let commit = Facts {
            kind: Kind::Commit,
            content_size: None,
            level: None,
        };

        assert!(satisfies(Expect::Commit, &commit));
        assert!(!satisfies(Expect::Commit, &tree));
        assert!(satisfies(Expect::Tree, &tree));
        assert!(!satisfies(Expect::Tree, &commit));
        assert!(satisfies(Expect::Symlink, &symlink));
        assert!(!satisfies(Expect::Symlink, &blob(1)));

        assert!(satisfies(Expect::File { size: 10 }, &blob(10)));
        assert!(satisfies(Expect::File { size: 10 }, &chunk(0, 10)));
        assert!(!satisfies(Expect::File { size: 10 }, &blob(11)));
        assert!(!satisfies(Expect::File { size: 10 }, &symlink));
        assert!(!satisfies(Expect::File { size: 10 }, &tree));

        // A level-0 chunk list's children are blobs of the recorded size.
        assert!(satisfies(
            Expect::Chunk {
                parent_level: 0,
                last: false,
                size: 4
            },
            &blob(4)
        ));
        assert!(satisfies(
            Expect::Chunk {
                parent_level: 0,
                last: true,
                size: 4
            },
            &blob(4)
        ));
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 0,
                last: false,
                size: 4
            },
            &chunk(0, 4)
        ));

        // A non-last child of a level-2 list is a level-1 chunk list.
        assert!(satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: false,
                size: 9
            },
            &chunk(1, 9)
        ));
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: false,
                size: 9
            },
            &chunk(0, 9)
        ));
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: false,
                size: 9
            },
            &blob(9)
        ));

        // A last child at a lower level, or a blob, is allowed; a wrong size is not.
        for facts in [blob(9), chunk(1, 9), chunk(0, 9)] {
            assert!(satisfies(
                Expect::Chunk {
                    parent_level: 2,
                    last: true,
                    size: 9
                },
                &facts
            ));
        }
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: true,
                size: 9
            },
            &chunk(2, 9)
        ));
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: true,
                size: 8
            },
            &chunk(0, 9)
        ));
        assert!(!satisfies(
            Expect::Chunk {
                parent_level: 2,
                last: true,
                size: 9
            },
            &symlink
        ));
    }

    #[test]
    fn batch_complete_orders_children_first() {
        let blob = encode(&Object::Blob(b"abc"));
        let tree = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: ObjectId::of(&blob),
                    executable: false,
                    size: 3,
                },
                git_mode: None,
            }],
        }));
        // Parent before child in one call: both become complete.
        let new = vec![
            verify(&tree).expect("tree verifies"),
            verify(&blob).expect("blob verifies"),
        ];
        let flags = batch_complete(&new, &HashMap::new());
        assert_eq!(flags, vec![true, true]);

        // Without the child, the parent is not complete; a known complete child
        // makes it complete.
        let parent = verify(&tree).expect("tree verifies");
        assert_eq!(
            batch_complete(std::slice::from_ref(&parent), &HashMap::new()),
            vec![false]
        );
        let known = HashMap::from([(
            ObjectId::of(&blob),
            Known {
                facts: verify(&blob).expect("blob verifies").facts,
                complete: true,
            },
        )]);
        assert_eq!(batch_complete(&[parent], &known), vec![true]);

        // A wrong-size child does not make the parent complete even complete itself.
        let other = encode(&Object::Blob(b"abcd"));
        let known = HashMap::from([(
            ObjectId::of(&other),
            Known {
                facts: verify(&other).expect("blob verifies").facts,
                complete: true,
            },
        )]);
        let tree_other = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: ObjectId::of(&other),
                    executable: false,
                    size: 3,
                },
                git_mode: None,
            }],
        }));
        let parent = verify(&tree_other).expect("tree verifies");
        assert_eq!(batch_complete(&[parent], &known), vec![false]);
    }

    /// Each object waits for the one after it, so that going over the call's
    /// objects until nothing changes reads them all once for each one.
    #[test]
    fn batch_complete_takes_a_chain_listed_parents_first() {
        const LENGTH: u32 = 100_000;
        let id = |at: u32| ObjectId::of(&at.to_le_bytes());
        let chain: Vec<Verified> = (0..LENGTH)
            .map(|at| Verified {
                id: id(at),
                encoding: Arc::from(Vec::new()),
                facts: Facts {
                    kind: Kind::Commit,
                    content_size: None,
                    level: None,
                },
                edges: (at + 1 < LENGTH)
                    .then(|| Edge {
                        id: id(at + 1),
                        expect: Expect::Commit,
                    })
                    .into_iter()
                    .collect(),
                parent_count: 1,
                change_id: None,
                over: None,
            })
            .collect();
        let started = std::time::Instant::now();
        let complete = batch_complete(&chain, &HashMap::new());
        assert!(complete.iter().all(|complete| *complete));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn part_step_matches_apply_part() {
        let size = (MAX_PART + 5) as u64;
        let bytes = vec![7u8; MAX_PART];
        let first = part(ObjectId::of(&bytes), size, 0, bytes.clone());
        assert_eq!(
            part_step(None, &first).expect("fresh"),
            PartStep::Append {
                received: MAX_PART as u64
            }
        );
        // Probe at offset 0 with no data tells the caller what is held.
        let probe = part(first.id, size, 0, Vec::new());
        assert_eq!(
            part_step(None, &probe).expect("probe"),
            PartStep::Probe { received: 0 }
        );
        let held = Partial {
            size,
            received: MAX_PART as u64,
        };
        assert_eq!(
            part_step(Some(&held), &probe).expect("probe"),
            PartStep::Probe {
                received: MAX_PART as u64
            }
        );
        // A part not at the held offset is ignored and says where to resume.
        let stale = part(first.id, size, 0, vec![1u8; MAX_PART]);
        assert_eq!(
            part_step(Some(&held), &stale).expect("ignored"),
            PartStep::Ignore {
                received: MAX_PART as u64
            }
        );
        let far = part(first.id, size, 2 * MAX_PART as u64, vec![1u8; 1]);
        assert_eq!(
            part_step(Some(&held), &far).expect("ignored"),
            PartStep::Ignore {
                received: MAX_PART as u64
            }
        );
        // The final part completes it.
        let last = part(first.id, size, MAX_PART as u64, vec![7u8; 5]);
        assert_eq!(
            part_step(Some(&held), &last).expect("last"),
            PartStep::Complete
        );
        // A part whose size differs from the partial upload's is refused.
        let other = part(first.id, size + 1, 0, bytes);
        let status = part_step(Some(&held), &other).expect_err("size differs");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::OBJECT_INVALID);
        assert_eq!(
            detail.metadata.get("id").map(String::as_str),
            Some(first.id.hex().as_str())
        );

        // validate_put refuses offsets that are not a multiple of 1 MiB.
        let id = vec![0u8; 32];
        let request = |offset: u64| v1::PutObjectsRequest {
            repository: "r".to_owned(),
            objects: Vec::new(),
            parts: vec![v1::ObjectPart {
                id: id.clone(),
                size: (2 * MAX_PART + 10) as u64,
                offset,
                data: vec![0u8; 4],
                complete: false,
            }],
        };
        let status = validate_put(request(3)).expect_err("misaligned offset refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let status = validate_put(request(2 * MAX_PART as u64)).expect_err("short part refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        // A part over 16 MiB is OBJECT_TOO_LARGE; a whole object over 1 MiB is too.
        let status = validate_put(v1::PutObjectsRequest {
            repository: "r".to_owned(),
            objects: vec![vec![0u8; MAX_PART + 1]],
            parts: Vec::new(),
        })
        .expect_err("whole object too large");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        let person = Person {
            name: "T",
            email: "t@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        let commit = verified(&Object::Commit(reef_objects::Commit {
            parents: vec![ObjectId::ROOT_COMMIT],
            predecessors: Vec::new(),
            trees: vec![ObjectId::EMPTY_TREE],
            labels: Vec::new(),
            change_id: [0; 16],
            description: "",
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        }));
        assert_eq!(commit.change_id, Some([0u8; 16]));
        assert_eq!(commit.parent_count, 1);
        assert_eq!(commit.edges.len(), 0);
        let _ = ChunkList {
            level: 0,
            total_size: 0,
            children: Vec::new(),
        };
    }
}
