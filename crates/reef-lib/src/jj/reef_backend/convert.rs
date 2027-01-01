//! Conversions between jj-lib's backend types and Reef's object format
//! (ADR 0128 decisions 2 and 7).

use jj_lib::backend::{
    BackendError, BackendResult, ChangeId, Commit, CommitId, CopyId, FileId, MillisSinceEpoch,
    SecureSig, Signature, SymlinkId, Timestamp, Tree, TreeId, TreeValue,
};
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathComponentBuf;
use reef_objects::git::{GitHash, origin_signature, origin_tree};
use reef_objects::id::{ID_LEN, ObjectId};
use reef_objects::{EntryValue, FormatError, MAX_OBJECT, Object, Person, Tree as ReefTree};

/// Lowercase hex of raw bytes.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A 32-byte Reef object id from jj's bytes of the given object type.
pub(crate) fn object_id(bytes: &[u8], object_type: &str, hash: &str) -> BackendResult<ObjectId> {
    ObjectId::from_bytes(bytes).map_err(|_| BackendError::InvalidHashLength {
        expected: ID_LEN,
        actual: bytes.len(),
        object_type: object_type.to_owned(),
        hash: hash.to_owned(),
    })
}

pub(crate) fn commit_id(id: &CommitId) -> BackendResult<ObjectId> {
    object_id(id.as_bytes(), "commit", &id.hex())
}

pub(crate) fn tree_id(id: &TreeId) -> BackendResult<ObjectId> {
    object_id(id.as_bytes(), "tree", &id.hex())
}

pub(crate) fn file_id(id: &FileId) -> BackendResult<ObjectId> {
    object_id(id.as_bytes(), "file", &id.hex())
}

pub(crate) fn symlink_id(id: &SymlinkId) -> BackendResult<ObjectId> {
    object_id(id.as_bytes(), "symlink", &id.hex())
}

/// The encoded length of `uvarint(value)` (ADR 0128 decision 2).
pub(crate) fn uvarint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

/// The encoded length of `lbytes(len)`.
pub(crate) fn lbytes_len(len: usize) -> usize {
    uvarint_len(len as u64) + len
}

fn person_encoding_len(person: &Person<'_>) -> usize {
    lbytes_len(person.name.len()) + lbytes_len(person.email.len()) + 8 + 4
}

/// The 16 bytes of a change id.
pub(crate) fn change_id_bytes(id: &ChangeId) -> BackendResult<[u8; 16]> {
    let bytes = id.as_bytes();
    let mut out = [0u8; 16];
    if bytes.len() != out.len() {
        return Err(BackendError::InvalidHashLength {
            expected: out.len(),
            actual: bytes.len(),
            object_type: "change".to_owned(),
            hash: hex(bytes),
        });
    }
    out.copy_from_slice(bytes);
    Ok(out)
}

/// A Reef commit decoded from `encoding` as jj's commit.
pub(crate) fn reef_commit_to_jj(
    commit: &reef_objects::Commit<'_>,
    encoding: &[u8],
) -> Result<Commit, FormatError> {
    let trees: Vec<TreeId> = commit
        .trees
        .iter()
        .map(|id| TreeId::new(id.as_bytes().to_vec()))
        .collect();
    let root_tree = Merge::from_vec(trees);
    let conflict_labels = if commit.labels.is_empty() {
        Merge::resolved(String::new())
    } else {
        Merge::from_vec(
            commit
                .labels
                .iter()
                .map(|label| (*label).to_owned())
                .collect::<Vec<_>>(),
        )
    };
    let secure_sig = if commit.signature.is_empty() {
        if commit.git_origin.is_empty() {
            None
        } else {
            // The header of the repository's hash, as jj reads git: a SHA-1 commit's
            // `gpgsig-sha256` is not its signature. The origin's tree id says which.
            let kind = match origin_tree(commit.git_origin) {
                Ok(tree) if tree.len() == 32 => GitHash::Sha256,
                _ => GitHash::Sha1,
            };
            origin_signature(kind, commit.git_origin).map(|(sig, data)| SecureSig { data, sig })
        }
    } else {
        let prefix = reef_objects::Commit::signed_prefix_len(encoding)?;
        Some(SecureSig {
            data: encoding[..prefix].to_vec(),
            sig: commit.signature.to_vec(),
        })
    };
    Ok(Commit {
        parents: commit
            .parents
            .iter()
            .map(|id| CommitId::new(id.as_bytes().to_vec()))
            .collect(),
        predecessors: commit
            .predecessors
            .iter()
            .map(|id| CommitId::new(id.as_bytes().to_vec()))
            .collect(),
        root_tree,
        conflict_labels,
        change_id: ChangeId::new(commit.change_id.to_vec()),
        description: commit.description.to_owned(),
        author: person_to_jj(&commit.author),
        committer: person_to_jj(&commit.committer),
        secure_sig,
    })
}

fn person_to_jj(person: &Person<'_>) -> Signature {
    Signature {
        name: person.name.to_owned(),
        email: person.email.to_owned(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(person.millis),
            tz_offset: person.tz_minutes,
        },
    }
}

/// jj's commit encoded as a Reef commit with `signature` in its signature field and
/// `git_origin`, the body of the git commit it is converted from, if it is.
pub(crate) fn jj_commit_to_encoding(
    commit: &Commit,
    signature: &[u8],
    git_origin: &[u8],
) -> BackendResult<Vec<u8>> {
    let parents: Vec<ObjectId> = commit
        .parents
        .iter()
        .map(commit_id)
        .collect::<Result<_, _>>()?;
    let predecessors: Vec<ObjectId> = commit
        .predecessors
        .iter()
        .map(commit_id)
        .collect::<Result<_, _>>()?;
    let trees: Vec<ObjectId> = commit
        .root_tree
        .iter()
        .map(tree_id)
        .collect::<Result<_, _>>()?;
    let labels: Vec<&str> = if commit.conflict_labels.is_resolved() {
        if commit
            .conflict_labels
            .as_resolved()
            .is_some_and(|label| !label.is_empty())
        {
            return Err(BackendError::Other(
                "a resolved conflict label must be empty".into(),
            ));
        }
        Vec::new()
    } else {
        commit.conflict_labels.iter().map(String::as_str).collect()
    };
    if !labels.is_empty() && (trees.len() <= 1 || labels.len() != trees.len()) {
        return Err(BackendError::Other(
            "conflict labels must match the tree terms of a conflicted commit".into(),
        ));
    }
    if parents.is_empty() {
        return Err(BackendError::Other(
            "Cannot write a commit with no parents".into(),
        ));
    }
    let change_id = change_id_bytes(&commit.change_id)?;
    let author = person_from_jj(&commit.author);
    let committer = person_from_jj(&commit.committer);
    let encoding_len = 1
        + uvarint_len(parents.len() as u64)
        + ID_LEN * parents.len()
        + uvarint_len(predecessors.len() as u64)
        + ID_LEN * predecessors.len()
        + uvarint_len(trees.len() as u64)
        + ID_LEN * trees.len()
        + uvarint_len(labels.len() as u64)
        + labels
            .iter()
            .map(|label| lbytes_len(label.len()))
            .sum::<usize>()
        + 16
        + lbytes_len(commit.description.len())
        + person_encoding_len(&author)
        + person_encoding_len(&committer)
        + lbytes_len(git_origin.len())
        + lbytes_len(signature.len());
    if encoding_len > MAX_OBJECT {
        return Err(BackendError::Other(
            format!("the commit's encoding is {encoding_len} bytes, over the 16 MiB limit").into(),
        ));
    }
    let reef_commit = reef_objects::Commit {
        parents,
        predecessors,
        trees,
        labels,
        change_id,
        description: &commit.description,
        author,
        committer,
        git_origin,
        signature,
    };
    let mut encoding = Vec::new();
    Object::Commit(reef_commit).encode(&mut encoding);
    Ok(encoding)
}

pub(crate) fn person_from_jj(signature: &Signature) -> Person<'_> {
    Person {
        name: &signature.name,
        email: &signature.email,
        millis: signature.timestamp.timestamp.0,
        tz_minutes: signature.timestamp.tz_offset,
    }
}

/// A Reef tree decoded from `encoding` as jj's tree.
pub(crate) fn reef_tree_to_jj(tree: &ReefTree<'_>, hash: &str) -> BackendResult<Tree> {
    let mut entries = Vec::with_capacity(tree.entries.len());
    for entry in &tree.entries {
        let name =
            RepoPathComponentBuf::new(entry.name).map_err(|error| BackendError::ReadObject {
                object_type: "tree".to_owned(),
                hash: hash.to_owned(),
                source: Box::new(error),
            })?;
        let value = match &entry.value {
            EntryValue::File {
                id,
                executable,
                size: _,
            } => TreeValue::File {
                id: FileId::new(id.as_bytes().to_vec()),
                executable: *executable,
                copy_id: CopyId::placeholder(),
            },
            EntryValue::Symlink(id) => TreeValue::Symlink(SymlinkId::new(id.as_bytes().to_vec())),
            EntryValue::Tree(id) => TreeValue::Tree(TreeId::new(id.as_bytes().to_vec())),
            EntryValue::GitSubmodule(id) => TreeValue::GitSubmodule(CommitId::new((*id).to_vec())),
        };
        entries.push((name, value));
    }
    Ok(Tree::from_sorted_entries(entries))
}
