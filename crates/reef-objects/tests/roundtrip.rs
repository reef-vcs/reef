//! Tests 6 and 7 of R4.03 PR 4: encode/decode round trips over the corpus, and refusal of
//! non-canonical encodings (ADR 0128 decision 2).

mod common;

use std::collections::BTreeSet;

use common::{load_objects_json, object_corpus, objects_file};
use reef_objects::id::{Kind, ObjectId};
use reef_objects::object::{
    Commit, EntryValue, FormatError, MAX_BLOB, MAX_OBJECT, Object, Person, decode, kind_of,
};

fn uvarint(mut value: u64, out: &mut Vec<u8>) {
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

fn lbytes(bytes: &[u8], out: &mut Vec<u8>) {
    uvarint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn id_bytes(tag: u8) -> [u8; 32] {
    [tag; 32]
}

/// A valid tree whose entries are files named `names`, in the order given.
fn tree_of(names: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![0x04];
    uvarint(names.len() as u64, &mut out);
    for name in names {
        lbytes(name, &mut out);
        out.push(0x01);
        out.extend_from_slice(&id_bytes(0xaa));
        uvarint(1, &mut out);
    }
    out
}

/// A tree of one entry `a` of type `base`, carrying `mode` as its `git_mode`.
fn tree_with_mode(base: u8, mode: &[u8]) -> Vec<u8> {
    let mut out = vec![0x04, 1];
    lbytes(b"a", &mut out);
    out.push(base | 0x80);
    if base == 0x05 {
        lbytes(&[0x22; 20], &mut out);
    } else {
        out.extend_from_slice(&id_bytes(0xaa));
    }
    if base == 0x01 || base == 0x02 {
        uvarint(1, &mut out);
    }
    lbytes(mode, &mut out);
    out
}

fn tree_with_submodule(length: usize) -> Vec<u8> {
    let mut out = vec![0x04, 1];
    lbytes(b"sub", &mut out);
    out.push(0x05);
    lbytes(&vec![0x22; length], &mut out);
    out
}

fn person_raw(out: &mut Vec<u8>, name: &[u8], email: &[u8]) {
    lbytes(name, out);
    lbytes(email, out);
    out.extend_from_slice(&0i64.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
}

#[allow(
    clippy::too_many_arguments,
    reason = "a raw commit builder for malformed inputs"
)]
fn commit_raw(
    parents: &[[u8; 32]],
    predecessors: &[[u8; 32]],
    trees: &[[u8; 32]],
    labels: &[&[u8]],
    description: &[u8],
    author_name: &[u8],
    email: &[u8],
) -> Vec<u8> {
    let mut out = vec![0x05];
    uvarint(parents.len() as u64, &mut out);
    for id in parents {
        out.extend_from_slice(id);
    }
    uvarint(predecessors.len() as u64, &mut out);
    for id in predecessors {
        out.extend_from_slice(id);
    }
    uvarint(trees.len() as u64, &mut out);
    for id in trees {
        out.extend_from_slice(id);
    }
    uvarint(labels.len() as u64, &mut out);
    for label in labels {
        lbytes(label, &mut out);
    }
    out.extend_from_slice(&[0x44; 16]);
    lbytes(description, &mut out);
    person_raw(&mut out, author_name, email);
    person_raw(&mut out, b"b", email);
    lbytes(&[], &mut out);
    lbytes(&[], &mut out);
    out
}

fn one_parent_one_tree() -> Vec<u8> {
    commit_raw(
        &[id_bytes(1)],
        &[],
        &[id_bytes(2)],
        &[],
        b"ok\n",
        b"a",
        b"e",
    )
}

fn chunk_list_raw(level: u8, total_size: u64, children: &[(ObjectId, u64)]) -> Vec<u8> {
    let mut out = vec![0x02, level];
    uvarint(total_size, &mut out);
    uvarint(children.len() as u64, &mut out);
    for (id, size) in children {
        out.extend_from_slice(id.as_bytes());
        uvarint(*size, &mut out);
    }
    out
}

#[test]
fn encode_decode() {
    let corpus = object_corpus();
    let mut kinds = BTreeSet::new();
    let mut saw_signed = false;
    let mut saw_submodule = false;
    let mut saw_git_mode = false;

    for (name, object) in &corpus {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        let kind = kind_of(&encoding).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(kind.byte(), encoding[0], "{name}");
        kinds.insert(kind);

        let decoded = decode(&encoding).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(decoded, *object, "decode(encode(x)) != x for {name}");
        let mut again = Vec::new();
        decoded.encode(&mut again);
        assert_eq!(again, encoding, "encode(decode(b)) != b for {name}");
        assert_eq!(ObjectId::of(&again), ObjectId::of(&encoding));

        match (name, &decoded) {
            (_, Object::Commit(commit)) if !commit.signature.is_empty() => saw_signed = true,
            (_, Object::Tree(tree)) => {
                for entry in &tree.entries {
                    if matches!(entry.value, EntryValue::GitSubmodule(_)) {
                        saw_submodule = true;
                    }
                    if entry.git_mode.is_some() {
                        saw_git_mode = true;
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        kinds,
        BTreeSet::from([
            Kind::Blob,
            Kind::ChunkList,
            Kind::Symlink,
            Kind::Tree,
            Kind::Commit
        ])
    );
    assert!(saw_signed, "the corpus includes a signed commit");
    assert!(saw_submodule, "the corpus includes a submodule entry");
    assert!(saw_git_mode, "the corpus includes a git_mode");

    // objects.json is exactly this corpus, recomputed.
    assert_eq!(objects_file(), load_objects_json(), "objects.json drifted");

    // Decision 5: references.
    let refs = |name: &str| -> Vec<ObjectId> {
        let (_, object) = corpus
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .unwrap_or_else(|| panic!("{name} is missing"));
        object.references().collect()
    };
    let fixed = |tag: u8| ObjectId::from_bytes(&[tag; 32]).unwrap();
    assert_eq!(refs("commit-simple"), vec![fixed(0x51), fixed(0x61)]);
    // Predecessors are not references.
    assert_eq!(
        refs("commit-predecessors"),
        vec![fixed(0x51), fixed(0x52), fixed(0x61)]
    );
    // Submodule ids are not references.
    assert_eq!(
        refs("tree-entries"),
        vec![
            fixed(0x21),
            fixed(0x22),
            fixed(0x23),
            fixed(0x24),
            fixed(0x25),
            fixed(0x26)
        ]
    );
    assert_eq!(refs("chunk-list-level0"), vec![fixed(0x11), fixed(0x12)]);
    assert_eq!(refs("blob-hello").len(), 0);
    assert_eq!(refs("symlink").len(), 0);

    // The signed commit's signature field is last and the signed data is its prefix.
    let (_, signed) = corpus
        .iter()
        .find(|(candidate, _)| *candidate == "commit-signed")
        .expect("commit-signed");
    let Object::Commit(signed_commit) = signed else {
        panic!("commit-signed is not a commit");
    };
    let mut signed_encoding = Vec::new();
    signed.encode(&mut signed_encoding);
    let prefix_len = Commit::signed_prefix_len(&signed_encoding).expect("signed prefix");
    let mut unsigned_encoding = Vec::new();
    let mut unsigned = signed_commit.clone();
    unsigned.signature = &[];
    Object::Commit(unsigned).encode(&mut unsigned_encoding);
    assert_eq!(
        &signed_encoding[..prefix_len],
        &unsigned_encoding[..unsigned_encoding.len() - 1]
    );
    assert_eq!(
        prefix_len + 1 + signed_commit.signature.len(),
        signed_encoding.len()
    );
    let mut blob_encoding = Vec::new();
    Object::Blob(b"x").encode(&mut blob_encoding);
    assert!(Commit::signed_prefix_len(&blob_encoding).is_err());
}

#[test]
#[allow(clippy::too_many_lines, reason = "one table of malformed encodings")]
fn non_canonical_is_refused() {
    // Non-minimal and overlong uvarints.
    let children = [
        (ObjectId::from_bytes(&[1; 32]).unwrap(), 3),
        (ObjectId::from_bytes(&[2; 32]).unwrap(), 7),
    ];
    let valid_list = chunk_list_raw(0, 10, &children);
    assert!(decode(&valid_list).is_ok());
    let mut non_minimal_total = valid_list.clone();
    non_minimal_total.splice(2..3, [0x8a, 0x00]);
    assert!(matches!(
        decode(&non_minimal_total),
        Err(FormatError::Varint(_))
    ));
    let mut non_minimal_count = valid_list.clone();
    non_minimal_count.splice(3..4, [0x82, 0x00]);
    assert!(matches!(
        decode(&non_minimal_count),
        Err(FormatError::Varint(_))
    ));
    let overlong = [vec![0x04], vec![0xff; 9]];
    assert!(matches!(
        decode(&overlong.concat()),
        Err(FormatError::Varint(_))
    ));

    // Trailing bytes after a structured object; a blob or symlink is all content, so the
    // appended byte is part of its content.
    for (name, object) in object_corpus() {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        encoding.push(0);
        match &object {
            Object::Blob(content) => {
                let Object::Blob(decoded) = decode(&encoding).expect("a longer blob") else {
                    panic!("{name} decoded as another kind");
                };
                assert_eq!(decoded.len(), content.len() + 1);
            }
            Object::Symlink(target) => {
                let Object::Symlink(decoded) = decode(&encoding).expect("a longer symlink") else {
                    panic!("{name} decoded as another kind");
                };
                assert_eq!(decoded.len(), target.len() + 1);
            }
            _ => assert!(
                matches!(decode(&encoding), Err(FormatError::TrailingBytes)),
                "{name} with a trailing byte"
            ),
        }
    }

    // Tree names: unsorted, duplicate, empty, dot, dot-dot, slash, NUL, non-UTF-8.
    for bad in [
        vec![&b"b"[..], &b"a"[..]],
        vec![&b"a"[..], &b"a"[..]],
        vec![&b""[..]],
        vec![&b"."[..]],
        vec![&b".."[..]],
        vec![&b"a/b"[..]],
        vec![&b"a\0b"[..]],
        vec![&[0xff][..]],
    ] {
        assert!(decode(&tree_of(&bad)).is_err(), "tree names {bad:?}");
    }
    assert!(decode(&tree_of(&[b"a", b"b"])).is_ok());

    // Submodule ids are 20 or 32 bytes.
    for length in [0, 19, 21, 31, 33] {
        assert!(
            decode(&tree_with_submodule(length)).is_err(),
            "submodule {length}"
        );
    }
    assert!(decode(&tree_with_submodule(20)).is_ok());
    assert!(decode(&tree_with_submodule(32)).is_ok());

    // Commit rules.
    assert!(decode(&one_parent_one_tree()).is_ok());
    assert!(decode(&commit_raw(&[], &[], &[id_bytes(2)], &[], b"x", b"a", b"e")).is_err());
    assert!(decode(&commit_raw(&[id_bytes(1)], &[], &[], &[], b"x", b"a", b"e")).is_err());
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2), id_bytes(3)],
            &[],
            b"x",
            b"a",
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2)],
            &[b"only"],
            b"x",
            b"a",
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2), id_bytes(3), id_bytes(4)],
            &[b"a", b"b"],
            b"x",
            b"a",
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2), id_bytes(3), id_bytes(4)],
            &[b"a", b"b", b"c"],
            b"x",
            b"a",
            b"e"
        ))
        .is_ok()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2), id_bytes(3), id_bytes(4)],
            &[&[0xff], b"b", b"c"],
            b"x",
            b"a",
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2)],
            &[],
            &[0xff],
            b"a",
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2)],
            &[],
            b"x",
            &[0xff],
            b"e"
        ))
        .is_err()
    );
    assert!(
        decode(&commit_raw(
            &[id_bytes(1)],
            &[],
            &[id_bytes(2)],
            &[],
            b"x",
            b"a",
            &[0xff]
        ))
        .is_err()
    );

    // Chunk lists: count 1, 0 or 1,025; level above 4; child size 0; sizes not summing; overflow.
    let one_entry = chunk_list_raw(0, 5, &[(ObjectId::from_bytes(&[1; 32]).unwrap(), 5)]);
    assert!(matches!(
        decode(&one_entry),
        Err(FormatError::Invalid(
            "a chunk list's count is outside 2..=1,024"
        ))
    ));
    let zero_count = vec![0x02, 0, 1, 0];
    assert!(matches!(
        decode(&zero_count),
        Err(FormatError::Invalid(
            "a chunk list's count is outside 2..=1,024"
        ))
    ));
    let too_many_children: Vec<(ObjectId, u64)> =
        vec![(ObjectId::from_bytes(&[1; 32]).unwrap(), 1); 1_025];
    let too_many = chunk_list_raw(0, 1_025, &too_many_children);
    assert_eq!(too_many_children.len(), 1_025);
    assert!(matches!(
        decode(&too_many),
        Err(FormatError::Invalid(
            "a chunk list's count is outside 2..=1,024"
        ))
    ));
    let mut high_level = valid_list.clone();
    high_level[1] = 5;
    assert!(matches!(
        decode(&high_level),
        Err(FormatError::Invalid("a chunk list level is above 4"))
    ));
    let zero_child = chunk_list_raw(
        0,
        7,
        &[
            (ObjectId::from_bytes(&[1; 32]).unwrap(), 0),
            (ObjectId::from_bytes(&[2; 32]).unwrap(), 7),
        ],
    );
    assert!(matches!(
        decode(&zero_child),
        Err(FormatError::Invalid("a chunk list child size is zero"))
    ));
    assert!(matches!(
        decode(&chunk_list_raw(0, 11, &children)),
        Err(FormatError::Invalid(
            "chunk list sizes do not sum to total_size"
        ))
    ));
    let overflow = chunk_list_raw(
        0,
        0,
        &[
            (ObjectId::from_bytes(&[1; 32]).unwrap(), u64::MAX >> 1),
            (ObjectId::from_bytes(&[2; 32]).unwrap(), u64::MAX >> 1),
            (ObjectId::from_bytes(&[3; 32]).unwrap(), 1),
            (ObjectId::from_bytes(&[4; 32]).unwrap(), 1),
        ],
    );
    assert!(matches!(
        decode(&overflow),
        Err(FormatError::Invalid("chunk list sizes overflow u64"))
    ));

    // Length limits.
    let mut max_blob = vec![0x01];
    max_blob.extend(vec![0u8; MAX_BLOB]);
    assert!(decode(&max_blob).is_ok());
    max_blob.push(0);
    assert!(decode(&max_blob).is_err());
    let mut max_symlink = vec![0x03];
    max_symlink.extend(vec![0u8; 65_535]);
    assert!(decode(&max_symlink).is_ok());
    max_symlink.push(0);
    assert!(decode(&max_symlink).is_err());
    // A hostile 16 MiB tree claiming a huge entry count is refused before any reservation.
    let mut hostile_tree = vec![0x04];
    uvarint(16_777_208, &mut hostile_tree);
    hostile_tree.resize(MAX_OBJECT, 0);
    assert!(matches!(
        decode(&hostile_tree),
        Err(FormatError::Invalid(
            "tree entry count exceeds the encoding"
        ))
    ));
    let huge_description = vec![b'x'; MAX_OBJECT];
    let over = commit_raw(
        &[id_bytes(1)],
        &[],
        &[id_bytes(2)],
        &[],
        &huge_description,
        b"a",
        b"e",
    );
    assert!(over.len() > MAX_OBJECT);
    assert!(matches!(
        decode(&over),
        Err(FormatError::Invalid("an object encoding exceeds 16 MiB"))
    ));

    // An encoding of exactly 16 MiB is accepted.
    let encode_commit = |description: &str| -> Vec<u8> {
        let person = Person {
            name: "a",
            email: "b",
            millis: 0,
            tz_minutes: 0,
        };
        let mut out = Vec::new();
        Object::Commit(Commit {
            parents: vec![ObjectId::from_bytes(&[1; 32]).unwrap()],
            predecessors: vec![],
            trees: vec![ObjectId::from_bytes(&[2; 32]).unwrap()],
            labels: vec![],
            change_id: [0x44; 16],
            description,
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        })
        .encode(&mut out);
        out
    };
    let base_len = encode_commit("").len();
    let overhead = base_len - 1;
    // The description's length takes a four-byte uvarint at this size.
    let description_len = MAX_OBJECT - overhead - 4;
    assert!((1 << 21..1 << 28).contains(&description_len));
    let description = "x".repeat(description_len);
    let exact = encode_commit(&description);
    assert_eq!(exact.len(), MAX_OBJECT);
    assert!(matches!(decode(&exact), Ok(Object::Commit(_))));
    assert!(decode(&[]).is_err());
    assert!(decode(&[0x00]).is_err());
    assert!(decode(&[0x06]).is_err());
    assert!(kind_of(&[]).is_err());
    assert!(kind_of(&[0x06]).is_err());
    for byte in 1..=5u8 {
        assert_eq!(kind_of(&[byte]).unwrap().byte(), byte);
    }
}

const FILE: u8 = 0x01;
const EXECUTABLE: u8 = 0x02;
const SYMLINK: u8 = 0x03;
const TREE: u8 = 0x04;
const SUBMODULE: u8 = 0x05;

#[test]
fn a_git_mode_of_its_entrys_type_round_trips() {
    let sixteen_bytes = format!("{:0>16}", "100664");
    for (base, mode) in [
        (FILE, "0100644"),
        (FILE, "100664"),
        (FILE, sixteen_bytes.as_str()),
        (EXECUTABLE, "0100755"),
        (EXECUTABLE, "100754"),
        (EXECUTABLE, "100775"),
        (SYMLINK, "0120000"),
        (SYMLINK, "120777"),
        (TREE, "040000"),
        (TREE, "40755"),
        (SUBMODULE, "0160000"),
        (SUBMODULE, "167777"),
    ] {
        let encoding = tree_with_mode(base, mode.as_bytes());
        let object = decode(&encoding)
            .unwrap_or_else(|error| panic!("type {base:#04x} mode {mode}: {error}"));
        let mut again = Vec::new();
        object.encode(&mut again);
        assert_eq!(again, encoding, "type {base:#04x} mode {mode}");
    }
}

#[test]
fn a_git_mode_that_is_not_its_entrys_is_refused() {
    const LENGTH: &str = "a git_mode is not 1 to 16 bytes";
    const DIGIT: &str = "a git_mode byte is not an octal digit";
    const BOUND: &str = "a git_mode exceeds 0o177777";
    const CANONICAL: &str = "a git_mode is its type's canonical spelling";
    const TYPE: &str = "a git_mode does not have its entry's type";

    let seventeen_bytes = format!("{:0>17}", "100664");
    for (base, mode, why) in [
        (FILE, "", LENGTH),
        (FILE, seventeen_bytes.as_str(), LENGTH),
        (FILE, "100648", DIGIT),
        (FILE, "+100664", DIGIT),
        (FILE, "0o100664", DIGIT),
        (FILE, "100664 ", DIGIT),
        // A regular file's type bits under 0o170000, so only the bound refuses these.
        (FILE, "1100644", BOUND),
        (FILE, "7777777777100644", BOUND),
        (FILE, "100644", CANONICAL),
        (EXECUTABLE, "100755", CANONICAL),
        (SYMLINK, "120000", CANONICAL),
        (TREE, "40000", CANONICAL),
        (SUBMODULE, "160000", CANONICAL),
        (FILE, "100755", TYPE),
        (FILE, "0100755", TYPE),
        // Only the owner's bit, 0o100, makes a mode executable.
        (FILE, "100754", TYPE),
        (EXECUTABLE, "100645", TYPE),
        (FILE, "120000", TYPE),
        (FILE, "40000", TYPE),
        (FILE, "644", TYPE),
        (EXECUTABLE, "100644", TYPE),
        (EXECUTABLE, "100664", TYPE),
        // S-454: the git id of the tree where `a` is a regular file holding the target.
        (SYMLINK, "100644", TYPE),
        (TREE, "100644", TYPE),
        (TREE, "140000", TYPE),
        (SUBMODULE, "40000", TYPE),
    ] {
        assert_eq!(
            decode(&tree_with_mode(base, mode.as_bytes())),
            Err(FormatError::Invalid(why)),
            "type {base:#04x} mode {mode:?}"
        );
    }
}
