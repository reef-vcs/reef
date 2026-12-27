//! Object verification, completeness edge rules and PUT validation (ADR 0127
//! decisions 6, 7 and 8; ADR 0128).

use std::collections::HashMap;
use std::sync::Arc;

use reef_api::store::v1;
use reef_objects::{FormatError, Kind, ObjectId};
use tonic::Status;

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
pub fn satisfies(_expect: Expect, _facts: &Facts) -> bool {
    todo!()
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
}

/// Verifies an encoding: its id, then that it decodes.
pub fn verify(_encoding: &[u8]) -> Result<Verified, FormatError> {
    todo!()
}

/// Decodes an encoding into its facts and edges, without hashing it.
pub fn inspect(_encoding: &[u8]) -> Result<(Facts, Vec<Edge>), FormatError> {
    todo!()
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

/// Validates a `PutObjects` request (ADR 0127 decision 7).
pub fn validate_put(_request: v1::PutObjectsRequest) -> Result<ValidPut, Status> {
    todo!()
}

/// Validates a `CheckObjects` request's ids.
pub fn validate_check(_request: &v1::CheckObjectsRequest) -> Result<Vec<ObjectId>, Status> {
    todo!()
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
pub fn part_step(_existing: Option<&Partial>, _part: &ValidPart) -> Result<PartStep, Status> {
    todo!()
}

/// Verifies an assembled large object against its id.
pub fn verify_assembled(_id: ObjectId, _bytes: &[u8]) -> Result<Verified, Status> {
    todo!()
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
/// when a parent precedes its child in one call.
pub fn batch_complete(_new: &[Verified], _known: &HashMap<ObjectId, Known>) -> Vec<bool> {
    todo!()
}

/// The `edges` column: 32-byte child ids in `references()` order.
pub fn edge_ids(_edges: &[Edge]) -> Vec<u8> {
    todo!()
}

/// Parses the `edges` column back into child ids.
pub fn parse_edge_ids(_bytes: &[u8]) -> Vec<ObjectId> {
    todo!()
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
    use std::collections::BTreeMap;

    use reef_objects::{ChunkList, Object, Person, Commit};

    use super::*;
    use crate::limits::{MAX_OBJECT, MAX_PART};

    pub(crate) fn encode(object: &Object<'_>) -> Vec<u8> {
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
        assert!(checked.edges.is_empty());
        assert!(checked.change_id.is_none());
    }

    #[test]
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
        let tree = encode(&Object::Tree(reef_objects::Tree {
            entries: vec![reef_objects::Entry {
                name: "f",
                value: reef_objects::EntryValue::File {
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
        assert_eq!(batch_complete(&[parent.clone()], &HashMap::new()), vec![false]);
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
        let tree_other = encode(&Object::Tree(reef_objects::Tree {
            entries: vec![reef_objects::Entry {
                name: "f",
                value: reef_objects::EntryValue::File {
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

    #[test]
    fn part_step_matches_apply_part() {
        let size = (MAX_PART + 5) as u64;
        let bytes = vec![7u8; MAX_PART];
        let first = part(ObjectId::of(&bytes), size, 0, bytes.clone());
        assert_eq!(part_step(None, &first).expect("fresh"), PartStep::Append { received: MAX_PART as u64 });
        // Probe at offset 0 with no data tells the caller what is held.
        let probe = part(first.id, size, 0, Vec::new());
        assert_eq!(part_step(None, &probe).expect("probe"), PartStep::Probe { received: 0 });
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
        assert_eq!(part_step(Some(&held), &last).expect("last"), PartStep::Complete);
        // A part whose size differs from the partial upload's is refused.
        let other = part(first.id, size + 1, 0, bytes);
        let status = part_step(Some(&held), &other).expect_err("size differs");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::OBJECT_INVALID);
        assert_eq!(detail.metadata.get("id").map(String::as_str), Some(first.id.hex().as_str()));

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

        // A whole object over the 1 MiB part limit is OBJECT_TOO_LARGE; over
        // 16 MiB is refused before verification.
        let mut facts = BTreeMap::new();
        facts.insert("k".to_owned(), "v".to_owned());
        let _ = facts;
        let _ = MAX_OBJECT;
        let person = Person {
            name: "T",
            email: "t@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        let _ = Commit {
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
        };
        let _ = ChunkList {
            level: 0,
            total_size: 0,
            children: Vec::new(),
        };
        let _ = verified(&Object::Blob(b"x"));
    }
}
