//! One git id for each commit of a Reef-backend repository (R4.16, ADR 0131): the vectors
//! that pin the rule, jj's own writer as its reference, the same ids from every machine, what
//! a fetch recognizes, and the landing gate.
//!
//! # The vectors
//!
//! Every literal id in [`VECTORS`], [`TREE`] and [`OLD_MODES`] was made once, outside the
//! code under test, and copied here. The commits and [`TREE`] were written by jj 0.47's
//! `GitBackend` (`write_commit`, `write_tree`) into repositories made by
//! `git init --bare --object-format=sha1|sha256`, with `git.write-change-id-header` on; the
//! commits name the empty tree and the parents `11…11` and `22…22`. [`OLD_MODES`] and the
//! blob ids of [`TREE`]'s contents are git's own (`git hash-object`, with `--literally` for
//! the tree, since jj writes no such mode). A change to a literal here gives every commit
//! Reef wrote a new id on every git host.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
#![allow(clippy::too_many_lines, reason = "tables and one scenario to a test")]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use futures::io::Cursor;
use jj_lib::backend::{
    Backend as _, ChangeId, Commit as JjCommit, CommitId, CopyId, FileId, MillisSinceEpoch,
    Signature, Timestamp, Tree as JjTree, TreeId, TreeValue,
};
use jj_lib::git_backend::{GitBackend, GitBackendSettings};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::repo_path::{RepoPath, RepoPathComponentBuf};
use reef_lib::jj::git_export::{
    BodyFrom, ExportError, Exporter, NameFault, NotExportable, OriginField, PersonFault, Who,
    commit_body, tree_body,
};
use reef_lib::jj::land::{self, LandError, LandPlan, LandTarget, PlannedMember};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{
    CommitIdHex, NoSources, OpKind, OpMeta, ReefBackend, Repo, UserSettings, store_factories,
};
use reef_objects::git::{GitHash, commit_id, hex, tree_body_id};
use reef_objects::{Commit, Entry, EntryValue, GitMode, Object, ObjectId, Person, decode};
use reef_pack::{MapKind, ObjectCache};

fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: "reef-test@example.com".into(),
    })
    .unwrap()
}

fn raw(text: &str) -> Vec<u8> {
    [GitHash::Sha1, GitHash::Sha256]
        .into_iter()
        .find_map(|hash| hash.parse_hex(text).ok())
        .unwrap()
}

fn git_oid(bytes: &[u8]) -> gix::ObjectId {
    gix::ObjectId::try_from(bytes).unwrap()
}

// ---------------------------------------------------------------- vectors

/// `1700000000987` and `+05:30`: the milliseconds round down.
fn author() -> Person<'static> {
    Person {
        name: "A Person",
        email: "a@example.com",
        millis: 1_700_000_000_987,
        tz_minutes: 330,
    }
}

fn committer() -> Person<'static> {
    Person {
        name: "C Person",
        email: "c@example.com",
        millis: 1_700_000_001_000,
        tz_minutes: -210,
    }
}

fn a(millis: i64, tz_minutes: i32) -> Person<'static> {
    Person {
        name: "A",
        email: "a@example.com",
        millis,
        tz_minutes,
    }
}

fn fields(change: u8, description: &'static str, by: Person<'static>) -> Commit<'static> {
    Commit {
        parents: vec![ObjectId::of(b"a parent")],
        predecessors: vec![],
        trees: vec![ObjectId::EMPTY_TREE],
        labels: vec![],
        change_id: [change; 16],
        description,
        author: by.clone(),
        committer: by,
        git_origin: b"",
        signature: b"",
    }
}

fn plain() -> Commit<'static> {
    let mut commit = fields(0x5a, "one\n\nReef-Change: x\n", author());
    commit.committer = committer();
    commit
}

fn changed(change: u8) -> Commit<'static> {
    let mut commit = plain();
    commit.change_id = [change; 16];
    commit
}

fn simple(change: u8, description: &'static str) -> Commit<'static> {
    fields(change, description, a(1_700_000_000_000, 0))
}

fn at(change: u8, millis: i64, tz_minutes: i32) -> Commit<'static> {
    fields(change, "x\n", a(millis, tz_minutes))
}

fn nobody() -> Commit<'static> {
    let nobody = Person {
        name: "",
        email: "",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    fields(3, "x\n", nobody)
}

/// A commit, the parents it has in git (`0x11` is the id `11…11`), and jj's id for it under
/// SHA-1 and SHA-256.
struct Vector {
    name: &'static str,
    commit: Commit<'static>,
    parents: &'static [u8],
    sha1: &'static str,
    sha256: &'static str,
}

fn vector(
    name: &'static str,
    commit: Commit<'static>,
    parents: &'static [u8],
    sha1: &'static str,
    sha256: &'static str,
) -> Vector {
    Vector {
        name,
        commit,
        parents,
        sha1,
        sha256,
    }
}

const PLAIN_SHA1: &str = "cf002e000d5589644068af6978aded1f526d347f";

fn vectors() -> Vec<Vector> {
    vec![
        vector(
            "plain",
            plain(),
            &[0x11],
            PLAIN_SHA1,
            "bc3f8bb297391bbe4712078f954a35db3c926f928ca4163d79216b5a13dd955e",
        ),
        vector(
            "merge",
            changed(1),
            &[0x11, 0x22],
            "76e2c0df176c25b8a6ca08ca25876247c791f7ed",
            "5da24738aaa792a92e565cac8386b68ad2281d4a37dd90c0c2465ad879ba89b5",
        ),
        vector(
            "root child",
            changed(2),
            &[],
            "6aa5b640b1d8e85575c43383013c55e58a91ff99",
            "5207c67cfdaec7809c7dc0adea781e9b7669d94fb99cdb852e8e133b2560b4a8",
        ),
        vector(
            "merge with the root",
            changed(13),
            &[0x22],
            "3a70b401081c8d98b3ee197795565c824d26c73c",
            "ac6ebdce1abc516f7518051121fc512a4c09fcb7ae1b51982f1de27a7096d463",
        ),
        vector(
            "empty name and email",
            nobody(),
            &[0x11],
            "381894c8ab8329c0e1bd9587033e05a6e216f34e",
            "6922c8f3c33c51ad0c3ec0e7617f4df107e854d410562a34acbab4b6eee9cf39",
        ),
        vector(
            "empty message",
            simple(4, ""),
            &[0x11],
            "c5c1deb4641f02f54aef36fee9ac865be50e4438",
            "f06d36f56f6974d1807d16b020dd5227bf5ea48d25286b68a2a94fc9f5e2de56",
        ),
        vector(
            "no final newline",
            simple(5, "no newline"),
            &[0x11],
            "686933df6762a44d1fc784bc7f34953058cc586a",
            "6679c1dbdf073192fbb58abfa8b2c39c2949fda0c9cf1489c04119779fa92ca9",
        ),
        vector(
            "crlf",
            simple(6, "\n\na\r\nb\n\n"),
            &[0x11],
            "683a327e10405b96d122ec16bfc9f31db5b98b56",
            "f9614f0bc122924e7b4b1e44a2ae8a26e1c021fad9fe72048e159262be92bd68",
        ),
        vector(
            "far future",
            at(7, 9_223_372_036_854_775_000, 0),
            &[0x11],
            "21f230b704e6efc43b10da73309e32533d8fbb00",
            "f99640b29569148e3f09257032dd6e674708a8c5713fce3bfddf0e1b1b1efdff",
        ),
        vector(
            "zone -00:30",
            at(8, 1_700_000_000_000, -30),
            &[0x11],
            "0ea36e50d5829203c6d3d100c950a021ef7c7612",
            "e6b5ce92dfaa231339cf96ae05029c69fefefc0b81455c2c7eecf9e313f7ddeb",
        ),
        vector(
            "zone +05:45",
            at(9, 1_700_000_000_000, 345),
            &[0x11],
            "6723daa30355f0c85b9dbabfcd687c4fd36d73e2",
            "7fe8dd20149ec98721c7a98ccdeaa957eeea443939152194b19147ec267b1710",
        ),
        vector(
            "zone +99:59",
            at(10, 1_700_000_000_000, 5999),
            &[0x11],
            "35cdd0ae2679001628a6778575bd456758fd7f9c",
            "0b739c49d838c9f5a888dd448491324ec80115b8ad206056930057f5298a6b62",
        ),
        vector(
            "zone -99:59",
            at(11, 1_700_000_000_000, -5999),
            &[0x11],
            "db461fc7b5a4b8ceb6765fec60acfb76325c6c65",
            "603782bda8f7adf162c9ce0e8537aeffbae9fb78a1e860478a4e967f798105a5",
        ),
        vector(
            "the first second of 1970",
            at(12, 999, 0),
            &[0x11],
            "996ec71b2aeaa62d214355cc9247e0f636ac701f",
            "8567b3a4fb4cb98f5cd33b08457cc7a54e28b599db8c971d4e8f5cd17a9f162e",
        ),
    ]
}

fn empty_tree(hash: GitHash) -> gix::ObjectId {
    git_oid(&tree_body_id(hash, b"").unwrap())
}

fn id_of(hash: GitHash, commit: &Commit<'_>, parents: &[u8]) -> String {
    let parents: Vec<_> = parents
        .iter()
        .map(|byte| git_oid(&vec![*byte; hash.id_len()]))
        .collect();
    let body = commit_body(hash, commit, &parents, &empty_tree(hash)).unwrap();
    assert_eq!(body.from, BodyFrom::Fields);
    hex(&commit_id(hash, &body.bytes).unwrap())
}

#[test]
fn a_commit_reef_wrote_has_the_id_jj_gives_it() {
    for vector in vectors() {
        for (hash, expected) in [
            (GitHash::Sha1, vector.sha1),
            (GitHash::Sha256, vector.sha256),
        ] {
            let id = id_of(hash, &vector.commit, vector.parents);
            assert_eq!(id, expected, "{}", vector.name);
        }
    }
}

/// What git has no place for changes no byte: milliseconds, predecessors and Reef's own
/// signature.
#[test]
fn what_git_does_not_hold_changes_no_id() {
    let mut other = plain();
    other.author.millis = 1_700_000_000_000;
    other.committer.millis = 1_700_000_001_999;
    other.predecessors = vec![ObjectId::of(b"an earlier commit")];
    other.signature = b"a Reef signature";
    assert_eq!(id_of(GitHash::Sha1, &other, &[0x11]), PLAIN_SHA1);
}

const HELLO: &[u8] = b"hello\n";
const TARGET: &str = "a.b";
/// A Git LFS pointer, which is a file like any other.
const POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

/// A tree of `a` (an empty directory), `a.b`, `a0`, a symlink, an executable and a submodule:
/// git sorts `a.b` before the directory `a`. The ids are of [`HELLO`], [`TARGET`] and
/// [`POINTER`] as blobs, and of the tree.
const TREE: [(GitHash, [&str; 3], &str); 2] = [
    (
        GitHash::Sha1,
        [
            "ce013625030ba8dba906f756967f9e9ca394464a",
            "f6f28df96c2b40c951164286e08be7c38ec74851",
            "60c8d8ab2adcf57a391163a7eeb0cdb8bf348e44",
        ],
        "fd13d3de4d137fb86c160e91c923bea8c40a2bd3",
    ),
    (
        GitHash::Sha256,
        [
            "2cf8d83d9ee29543b34a87727421fdecb7e3f3a183d337639025de576db9ebb4",
            "87d428ab97475cd9d0f6dff678bf5542d2c60e1d2a391d1d54f298ca7d1adedd",
            "5882179bdeedd1522495b6b3ea2d6a8f39d490b69599cfebf0ce8d3052b6cf80",
        ],
        "0b32e6c3d151f322e0ea3b63061de4ea83684326b582dd29ebb40fcc81edee3b",
    ),
];

/// A `100664` file holding [`HELLO`] and a `040000` directory, as old git histories have
/// them.
const OLD_MODES: [&str; 2] = [
    "189a9df444616b3b369be153159c1391ad9c7741",
    "fc544588b6e8f40f787675d233591857f8361f64714504a056a0750d902bb674",
];

fn file(executable: bool) -> EntryValue<'static> {
    EntryValue::File {
        id: ObjectId::of(b"a file"),
        executable,
        size: 1,
    }
}

fn entry<'a>(name: &'a str, value: EntryValue<'a>) -> Entry<'a> {
    Entry {
        name,
        value,
        git_mode: None,
    }
}

fn link() -> EntryValue<'static> {
    EntryValue::Symlink(ObjectId::of(b"a link"))
}

fn tree_id_of(hash: GitHash, entries: &[(Entry<'_>, gix::ObjectId)]) -> String {
    let body = tree_body(hash, entries).unwrap();
    hex(&tree_body_id(hash, &body).unwrap())
}

#[test]
fn a_tree_has_the_id_jj_and_git_give_it() {
    for ((hash, blobs, expected), old_modes) in TREE.into_iter().zip(OLD_MODES) {
        let [hello, target, pointer] = blobs.map(|id| git_oid(&raw(id)));
        let submodule = vec![0x11; hash.id_len()];
        let directory = || EntryValue::Tree(ObjectId::EMPTY_TREE);
        let entries = [
            (entry("a", directory()), empty_tree(hash)),
            (entry("a.b", file(false)), hello),
            (entry("a0", file(false)), pointer),
            (entry("link", link()), target),
            (entry("run", file(true)), hello),
            (
                entry("sub", EntryValue::GitSubmodule(&submodule)),
                git_oid(&submodule),
            ),
        ];
        assert_eq!(tree_id_of(hash, &entries), expected);

        let group = Entry {
            git_mode: Some(GitMode::new(&file(false), b"100664").unwrap()),
            ..entry("group", file(false))
        };
        let padded = Entry {
            git_mode: Some(GitMode::new(&directory(), b"040000").unwrap()),
            ..entry("padded", directory())
        };
        let entries = [(group, hello), (padded, empty_tree(hash))];
        assert_eq!(tree_id_of(hash, &entries), old_modes);
    }
}

// ---------------------------------------------------------------- refusals of the fields

#[test]
fn fields_git_cannot_hold_are_refused() {
    let named = |name| {
        let mut commit = plain();
        commit.author.name = name;
        commit
    };
    let timed = |millis, tz_minutes| {
        let mut commit = plain();
        commit.author.millis = millis;
        commit.author.tz_minutes = tz_minutes;
        commit
    };
    let person = |why| NotExportable::Person {
        who: Who::Author,
        why,
    };
    let character = |found| person(PersonFault::Character(found));
    let mut committer_email = plain();
    committer_email.committer.email = "c>@example.com";
    let mut nul = plain();
    nul.description = "a\0b\n";
    let mut conflicted = plain();
    conflicted.trees = vec![ObjectId::EMPTY_TREE; 3];
    let cases = [
        (
            "a header in a name",
            named("A <x@y> 1 +0000\nparent 1111111111111111111111111111111111111111\nx"),
            character('<'),
        ),
        ("a newline alone", named("A\nB"), character('\n')),
        ("<", named("A <b"), character('<')),
        ("NUL", named("A\0b"), character('\0')),
        (
            "> in an email",
            committer_email,
            NotExportable::Person {
                who: Who::Committer,
                why: PersonFault::Character('>'),
            },
        ),
        (
            "before 1970",
            timed(-1, 0),
            person(PersonFault::BeforeEpoch),
        ),
        (
            "100,000 minutes",
            timed(0, 100_000),
            person(PersonFault::Zone),
        ),
        ("-100:00", timed(0, -6000), person(PersonFault::Zone)),
        ("NUL in the message", nul, NotExportable::NulInMessage),
        ("conflicts", conflicted, NotExportable::Conflicted),
    ];
    for (name, commit, expected) in cases {
        let refused = commit_body(GitHash::Sha1, &commit, &[], &empty_tree(GitHash::Sha1));
        assert_eq!(refused.unwrap_err(), expected, "{name}");
    }
}

/// The names git's own tests refuse (`t1014-read-tree-confusing.sh`, and `git fsck`'s
/// `.gitmodules` symlink), and names beside them that it takes.
#[test]
fn names_git_reads_as_its_own_are_refused() {
    let refused = |name: &str, value: EntryValue<'static>| {
        let id = git_oid(&[1; 20]);
        match tree_body(GitHash::Sha1, &[(entry(name, value), id)]) {
            Ok(_) => None,
            Err(NotExportable::Name { path, why }) => {
                assert_eq!(path, name);
                Some(why)
            }
            Err(other) => panic!("{name:?}: {other}"),
        }
    };
    for name in [
        ".git",
        ".GIT",
        "\u{200c}.Git",
        ".gI\u{200c}T",
        ".GiT\u{200c}",
        "git~1",
        "GIT~1",
        ".git ",
        ".git.",
        ".\\.GIT\\foobar",
        ".git\\foobar",
        "a\\git~1",
        ".git...:alternate-stream",
    ] {
        let why = refused(name, file(false));
        assert_eq!(why, Some(NameFault::DotGit), "{name:?}");
    }
    for name in [
        ".gitmodules",
        ".GITMODULES",
        "gitmod~1",
        "gi7eba~1",
        ".gitmodules .",
        ".gitm\u{200c}odules",
        "a\\.gitmodules",
    ] {
        let why = refused(name, link());
        assert_eq!(why, Some(NameFault::SymlinkedGitModules), "{name:?}");
        assert_eq!(refused(name, file(false)), None, "{name:?} as a file");
    }
    for name in [".gitx", "git~2", ".git0", "git", "a\\.g\u{200c}it"] {
        assert_eq!(refused(name, file(false)), None, "{name:?}");
    }
    for name in [".gitattributes", ".gitignore"] {
        assert_eq!(refused(name, link()), None, "{name:?}");
    }
}

#[test]
fn a_submodule_names_a_commit_of_the_hash() {
    for (hash, target) in [
        (GitHash::Sha1, vec![1; 32]),
        (GitHash::Sha256, vec![1; 20]),
        (GitHash::Sha1, vec![0; 20]),
    ] {
        let sub = entry("sub", EntryValue::GitSubmodule(&target));
        assert_eq!(
            tree_body(hash, &[(sub, git_oid(&target))]).unwrap_err(),
            NotExportable::SubmoduleHash { path: "sub".into() },
            "{hash:?} {target:?}"
        );
    }
}

/// A commit with an origin keeps it only when the origin says what the commit says, and the
/// refusal names what differs. The change id is not compared.
#[test]
fn each_field_an_origin_differs_in_is_named() {
    let hash = GitHash::Sha1;
    let tree = empty_tree(hash);
    let parent = git_oid(&[0x11; 20]);
    let bytes = origin(&tree.to_string(), parent, "");
    let tree_line = bytes.split_inclusive(|byte| *byte == b'\n').next().unwrap();
    let unreadable = [tree_line, b"not a commit".as_slice()].concat();
    let conflict = origin(&tree.to_string(), parent, &format!("jj:trees {tree}\n"));
    let said = |git_origin: &'static [u8]| {
        let mut commit = simple(9, "m\n");
        commit.git_origin = git_origin;
        commit
    };
    let bytes: &'static [u8] = bytes.leak();
    let field =
        |commit: &Commit<'_>, parents: &[gix::ObjectId], tree: gix::ObjectId| match commit_body(
            hash, commit, parents, &tree,
        ) {
            Ok(body) => {
                assert_eq!((body.from, &body.bytes[..]), (BodyFrom::Origin, bytes));
                None
            }
            Err(NotExportable::OriginDiffers { field, .. }) => Some(field),
            Err(other) => panic!("{other}"),
        };
    let of = |commit: &Commit<'_>| field(commit, &[parent], tree);
    let changed = |change: fn(&mut Commit<'static>)| {
        let mut commit = said(bytes);
        change(&mut commit);
        of(&commit)
    };

    assert_eq!(of(&said(bytes)), None);
    assert_eq!(changed(|commit| commit.change_id = [1; 16]), None);
    assert_eq!(
        field(&said(bytes), &[parent], git_oid(&[2; 20])),
        Some(OriginField::Tree)
    );
    for parents in [&[][..], &[tree], &[parent, parent]] {
        assert_eq!(
            field(&said(bytes), parents, tree),
            Some(OriginField::Parents)
        );
    }
    assert_eq!(
        changed(|commit| commit.author.name = "B"),
        Some(OriginField::Author)
    );
    assert_eq!(
        changed(|commit| commit.author.millis += 1),
        Some(OriginField::Author)
    );
    assert_eq!(
        changed(|commit| commit.committer.tz_minutes = 60),
        Some(OriginField::Committer)
    );
    assert_eq!(
        changed(|commit| commit.description = "n\n"),
        Some(OriginField::Message)
    );
    assert_eq!(
        changed(|commit| commit.signature = b"a Reef signature"),
        Some(OriginField::Signature)
    );
    assert_eq!(of(&said(conflict.leak())), Some(OriginField::Conflict));
    assert_eq!(of(&said(unreadable.leak())), Some(OriginField::Headers));
    // A SHA-1 origin is no commit of a SHA-256 repository.
    let refused = commit_body(GitHash::Sha256, &said(bytes), &[], &tree);
    assert!(matches!(
        refused,
        Err(NotExportable::OriginDiffers {
            field: OriginField::Tree,
            ..
        })
    ));
}

// ---------------------------------------------------------------- a Reef-backend repository

fn hex_id(id: &CommitId) -> CommitIdHex {
    id.hex().parse().unwrap()
}

fn reef_id(bytes: &[u8]) -> ObjectId {
    ObjectId::from_bytes(bytes).unwrap()
}

fn target(commit: &jj_lib::commit::Commit) -> LandTarget {
    LandTarget {
        change: commit.change_id().hex().parse().unwrap(),
        commit: hex_id(commit.id()),
        bookmark: "main".into(),
    }
}

fn person(name: &str, millis: i64, tz_offset: i32) -> Signature {
    Signature {
        name: name.into(),
        email: "a@example.com".into(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(millis),
            tz_offset,
        },
    }
}

fn backend(repo: &ReadonlyRepo) -> &ReefBackend {
    repo.store().backend_impl::<ReefBackend>().unwrap()
}

/// The encoding of the commit `id`.
fn encoding(repo: &ReadonlyRepo, id: &CommitId) -> Arc<[u8]> {
    let id = reef_id(id.as_bytes());
    backend(repo).cache().get(&id).unwrap().unwrap()
}

fn reef_commit(encoding: &[u8]) -> Commit<'_> {
    let Ok(Object::Commit(commit)) = decode(encoding) else {
        panic!("not a commit");
    };
    commit
}

async fn write_file(repo: &ReadonlyRepo, contents: &[u8]) -> FileId {
    let mut contents = Cursor::new(contents.to_vec());
    let written = backend(repo).write_file(RepoPath::root(), &mut contents);
    written.await.unwrap()
}

async fn write_tree(repo: &ReadonlyRepo, mut entries: Vec<(&str, TreeValue)>) -> TreeId {
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let entries = entries
        .into_iter()
        .map(|(name, value)| (RepoPathComponentBuf::new(name).unwrap(), value))
        .collect();
    let tree = JjTree::from_sorted_entries(entries);
    let written = backend(repo).write_tree(RepoPath::root(), &tree);
    written.await.unwrap()
}

fn plain_file(id: FileId, executable: bool) -> TreeValue {
    TreeValue::File {
        id,
        executable,
        copy_id: CopyId::placeholder(),
    }
}

/// A Reef-backend repository with `main` on a commit with one file.
struct Reef {
    dir: tempfile::TempDir,
    repo: Repo,
    base: jj_lib::commit::Commit,
}

/// What a test's commit is, besides its parent.
struct Spec {
    tree: Option<TreeId>,
    author: Signature,
    description: &'static str,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            tree: None,
            author: person("A", 1_700_000_000_000, 0),
            description: "a change\n",
        }
    }
}

fn with_tree(tree: TreeId) -> Spec {
    Spec {
        tree: Some(tree),
        ..Spec::default()
    }
}

fn by(author: Signature) -> Spec {
    Spec {
        author,
        ..Spec::default()
    }
}

impl Reef {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init_reef(dir.path(), &settings()).await.unwrap();
        let head = repo.readonly();
        let file = write_file(&head, b"base\n").await;
        let tree = write_tree(&head, vec![("base", plain_file(file, false))]).await;
        let mut tx = head.start_transaction();
        let parents = vec![head.store().root_commit_id().clone()];
        let tree = MergedTree::resolved(head.store().clone(), tree);
        let base = tx
            .repo_mut()
            .new_commit(parents, tree)
            .set_description("base\n")
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
        repo.set_head(tx.commit("base").await.unwrap());
        Reef { dir, repo, base }
    }

    async fn commit(&mut self, parent: &CommitId, spec: Spec) -> jj_lib::commit::Commit {
        let head = self.repo.readonly();
        let parent = head.store().get_commit_async(parent).await.unwrap();
        let tree = match spec.tree {
            Some(tree) => MergedTree::resolved(head.store().clone(), tree),
            None => parent.tree(),
        };
        let mut tx = head.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![parent.id().clone()], tree)
            .set_description(spec.description)
            .set_author(spec.author)
            .write()
            .await
            .unwrap();
        self.repo.set_head(tx.commit("a change").await.unwrap());
        commit
    }

    /// Stores `commit` and makes it visible, as a peer's commit comes.
    async fn add(&mut self, commit: &Commit<'_>) -> jj_lib::commit::Commit {
        let head = self.repo.readonly();
        let mut encoding = Vec::new();
        Object::Commit(commit.clone()).encode(&mut encoding);
        let cache = backend(&head).cache();
        let id = cache.insert_local(&encoding, false).unwrap();
        cache.flush().unwrap();
        let id = CommitId::from_bytes(id.as_bytes());
        let commit = head.store().get_commit_async(&id).await.unwrap();
        let mut tx = head.start_transaction();
        tx.repo_mut().add_head(&commit).await.unwrap();
        self.repo.set_head(tx.commit("a peer's").await.unwrap());
        commit
    }

    async fn land(&mut self, commits: &[&jj_lib::commit::Commit]) -> Result<(), LandError> {
        let members = commits
            .iter()
            .map(|commit| PlannedMember {
                target: target(commit),
                tree: None,
                summary: None,
            })
            .collect();
        let plan = LandPlan {
            bookmark: "main".into(),
            destination: hex_id(self.base.id()),
            members,
            trials: Vec::new(),
        };
        let meta = OpMeta::new(OpKind::Land, "land");
        self.repo.land_chain(&plan, &meta).await.map(drop)
    }

    async fn git_id(&self, commit: &CommitId) -> Result<gix::ObjectId, ExportError> {
        let head = self.repo.readonly();
        let mut exporter = Exporter::new(&head, GitHash::Sha1).unwrap();
        exporter.id(commit).await
    }

    /// The Reef tree of the base commit.
    fn base_tree(&self) -> ObjectId {
        reef_commit(&encoding(&self.repo.readonly(), self.base.id())).trees[0]
    }
}

fn refusal(result: Result<(), LandError>) -> (CommitIdHex, NotExportable) {
    match result {
        Err(LandError::NotExportable { commit, why }) => (commit, *why),
        other => panic!("not refused as NOT_EXPORTABLE: {other:?}"),
    }
}

#[tokio::test]
async fn a_name_that_injects_a_git_header_does_not_land() {
    let mut reef = Reef::new().await;
    let injected = "A <x@y> 1 +0000\nparent 1111111111111111111111111111111111111111\nx";
    let base = reef.base.id().clone();
    let spec = by(person(injected, 1_700_000_000_000, 0));
    let bad = reef.commit(&base, spec).await;
    let error = reef.land(&[&bad]).await.unwrap_err().to_string();
    assert!(error.contains("NOT_EXPORTABLE"), "{error}");
    assert!(error.contains(&bad.id().hex()), "{error}");
    assert!(error.contains("author name or email has '<'"), "{error}");
}

/// Each kind of refusal, each as the second of a chain of three whose third has a fault of
/// its own: the gate names the second, both when it previews and when it lands, and lands
/// nothing.
#[tokio::test]
async fn the_gate_refuses_each_kind_and_names_the_first() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let file = write_file(&head, b"x\n").await;
    let link = backend(&head)
        .write_symlink(RepoPath::root(), "x")
        .await
        .unwrap();
    let inner = write_tree(&head, vec![("config", plain_file(file, false))]).await;
    let dot_git = write_tree(&head, vec![(".GIT", TreeValue::Tree(inner.clone()))]).await;
    let nested = write_tree(&head, vec![("git~1", TreeValue::Tree(inner))]).await;
    let nested = write_tree(&head, vec![("dir", TreeValue::Tree(nested))]).await;
    let modules = write_tree(&head, vec![(".gitmodules", TreeValue::Symlink(link))]).await;
    let long = TreeValue::GitSubmodule(CommitId::new(vec![7; 32]));
    let long = write_tree(&head, vec![("sub", long)]).await;

    let name = |path: &str, why| NotExportable::Name {
        path: path.into(),
        why,
    };
    let fault = |why| NotExportable::Person {
        who: Who::Author,
        why,
    };
    let nul = Spec {
        description: "a\0b\n",
        ..Spec::default()
    };
    let cases = [
        (
            by(person("A\nB", 1_700_000_000_000, 0)),
            fault(PersonFault::Character('\n')),
        ),
        (by(person("A", -1_000, 0)), fault(PersonFault::BeforeEpoch)),
        (by(person("A", 0, 100_000)), fault(PersonFault::Zone)),
        (nul, NotExportable::NulInMessage),
        (with_tree(dot_git), name(".GIT", NameFault::DotGit)),
        (with_tree(nested), name("dir/git~1", NameFault::DotGit)),
        (
            with_tree(modules),
            name(".gitmodules", NameFault::SymlinkedGitModules),
        ),
        (
            with_tree(long),
            NotExportable::SubmoduleHash { path: "sub".into() },
        ),
    ];
    for (spec, expected) in cases {
        let first = reef.commit(&base, Spec::default()).await;
        let second = reef.commit(first.id(), spec).await;
        let third = Spec {
            description: "\0\n",
            ..Spec::default()
        };
        let third = reef.commit(second.id(), third).await;
        let expected = (hex_id(second.id()), expected);

        let head = reef.repo.readonly();
        let below = [target(&first)];
        let preview = land::preview_above(&head, &below, &target(&second)).await;
        assert_eq!(refusal(preview.map(drop)), expected);
        assert_eq!(
            refusal(reef.land(&[&first, &second, &third]).await),
            expected
        );
        let head = reef.repo.readonly();
        let main = land::destination_head(&head, "main").unwrap();
        assert_eq!(main, hex_id(&base));
    }

    let allowed = reef.commit(&base, Spec::default()).await;
    reef.land(&[&allowed]).await.unwrap();
}

/// A commit on `parent` that says it is the git commit `origin`, with the tree `tree`.
fn claiming<'a>(change: u8, parent: &CommitId, tree: ObjectId, origin: &'a [u8]) -> Commit<'a> {
    Commit {
        parents: vec![reef_id(parent.as_bytes())],
        predecessors: vec![],
        trees: vec![tree],
        labels: vec![],
        change_id: [change; 16],
        description: "m\n",
        author: a(1_700_000_000_000, 0),
        committer: a(1_700_000_000_000, 0),
        git_origin: origin,
        signature: b"",
    }
}

fn origin(tree: &str, parent: gix::ObjectId, header: &str) -> Vec<u8> {
    let by = "A <a@example.com> 1700000000 +0000";
    format!("tree {tree}\nparent {parent}\nauthor {by}\ncommitter {by}\n{header}\nm\n").into_bytes()
}

const PUBLIC_TREE: &str = "1234567890123456789012345678901234567890";

/// A commit that says it is a git commit and is not: one with another tree, the flattened
/// copy of a conflict, and an honest child on the liar.
#[tokio::test]
async fn an_origin_that_lies_does_not_land() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let tree = reef.base_tree();
    let shown = {
        let head = reef.repo.readonly();
        let git = backend(&head).cache().exported(MapKind::Tree, &tree);
        hex(&git.unwrap().unwrap())
    };
    let jj_trees = format!("jj:trees {shown} {shown} {shown}\n");
    let cases = [
        (origin(PUBLIC_TREE, base_git, ""), OriginField::Tree),
        (origin(&shown, base_git, &jj_trees), OriginField::Conflict),
    ];
    for ((bytes, field), change) in cases.into_iter().zip(9..) {
        let lie = reef.add(&claiming(change, &base, tree, &bytes)).await;
        let expected = NotExportable::OriginDiffers {
            git_id: git_oid(&commit_id(GitHash::Sha1, &bytes).unwrap()),
            field,
        };
        let expected = (hex_id(lie.id()), expected);
        assert_eq!(refusal(reef.land(&[&lie]).await), expected);
        match reef.git_id(lie.id()).await {
            Err(ExportError::Refused { commit, why }) => {
                assert_eq!((commit, why), expected);
            }
            other => panic!("{other:?}"),
        }

        // The child's own bytes are honest: its parent's id is the hash of the parent's
        // origin. It does not land while the liar lands with it.
        let child = reef.commit(lie.id(), Spec::default()).await;
        reef.git_id(child.id()).await.unwrap();
        assert_eq!(refusal(reef.land(&[&lie, &child]).await), expected);
    }
}

/// An origin can match its commit and still carry what no git host takes, since a peer writes
/// both. The export gives such history back as it is, but it does not land.
#[tokio::test]
async fn an_origin_git_cannot_hold_does_not_land() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let tree = reef.base_tree();
    let shown = {
        let head = reef.repo.readonly();
        let git = backend(&head).cache().exported(MapKind::Tree, &tree);
        hex(&git.unwrap().unwrap())
    };
    let mut bytes = origin(&shown, base_git, "");
    bytes.extend_from_slice(b"\0\n");
    let mut commit = claiming(9, &base, tree, &bytes);
    commit.description = "m\n\0\n";
    let forged = reef.add(&commit).await;
    reef.git_id(forged.id()).await.unwrap();
    let expected = (hex_id(forged.id()), NotExportable::NulInMessage);
    assert_eq!(refusal(reef.land(&[&forged]).await), expected);
}

/// `git_exports` is a cache. A row that is wrong can mislead an export on this machine, but
/// the gate does not read it, and no export pairs a commit in `git_map`, which approvals
/// read.
#[tokio::test]
async fn the_gate_does_not_read_git_exports() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let tree = reef.base_tree();
    let bytes = origin(PUBLIC_TREE, base_git, "");
    let lie = reef.add(&claiming(9, &base, tree, &bytes)).await;
    let head = reef.repo.readonly();
    backend(&head)
        .cache()
        .remember_exports(&[(MapKind::Tree, tree, raw(PUBLIC_TREE))])
        .unwrap();
    // The export believes its own cache.
    reef.git_id(lie.id()).await.unwrap();
    let (commit, why) = refusal(reef.land(&[&lie]).await);
    assert_eq!(commit, hex_id(lie.id()));
    let NotExportable::OriginDiffers { field, .. } = why else {
        panic!("{why}");
    };
    assert_eq!(field, OriginField::Tree);
    let head = reef.repo.readonly();
    let map = backend(&head).cache().git_map();
    let id = reef_id(lie.id().as_bytes());
    assert_eq!(
        map.to_git(MapKind::Commit, &id).unwrap(),
        Vec::<Vec<u8>>::new()
    );
}

/// A row that calls a tree exportable does not let it land, in this process or the next.
#[tokio::test]
async fn a_remembered_tree_is_still_checked() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let file = write_file(&head, b"x\n").await;
    let bad = write_tree(&head, vec![(".git", plain_file(file, false))]).await;
    let commit = reef.commit(&base, with_tree(bad.clone())).await;
    let head = reef.repo.readonly();
    backend(&head)
        .cache()
        .remember_exports(&[(MapKind::Tree, reef_id(bad.as_bytes()), vec![1; 20])])
        .unwrap();
    refusal(reef.land(&[&commit]).await);
    reef.repo = Repo::open(reef.dir.path(), &settings()).await.unwrap();
    refusal(reef.land(&[&commit]).await);
}

/// A pair in `git_map` says nothing about a tree's names: the migrator pairs trees without
/// asking, so an export that read the pair would answer where a clone refuses.
#[tokio::test]
async fn an_export_does_not_read_a_paired_tree() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let file = write_file(&head, b"x\n").await;
    let bad = write_tree(&head, vec![(".git", plain_file(file, false))]).await;
    let commit = reef.commit(&base, with_tree(bad.clone())).await;
    let head = reef.repo.readonly();
    let map = backend(&head).cache().git_map();
    map.record_checked(MapKind::Tree, &[2; 20], &reef_id(bad.as_bytes()))
        .unwrap();
    let export = reef.git_id(commit.id()).await;
    assert!(
        matches!(export, Err(ExportError::Refused { .. })),
        "{export:?}"
    );
}

#[tokio::test]
async fn a_repository_with_no_origin_exports_under_either_hash() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let first = reef.commit(&base, Spec::default()).await;
    let head = reef.repo.readonly();
    for (hash, length) in [(GitHash::Sha1, 40), (GitHash::Sha256, 64)] {
        let mut exporter = Exporter::new(&head, hash).unwrap();
        let id = exporter.id(first.id()).await.unwrap();
        assert_eq!(id.to_string().len(), length);
    }
}

/// The blobs and the tree of [`TREE`], made from their contents by the exporter.
#[tokio::test]
async fn the_exporter_hashes_content_as_git_does() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let hello = write_file(&head, HELLO).await;
    let pointer = write_file(&head, POINTER).await;
    let link = backend(&head)
        .write_symlink(RepoPath::root(), TARGET)
        .await
        .unwrap();
    for (hash, [hello_git, target_git, pointer_git], expected) in TREE {
        let empty = backend(&head).empty_tree_id().clone();
        let submodule = CommitId::new(vec![0x11; hash.id_len()]);
        let entries = vec![
            ("a", TreeValue::Tree(empty)),
            ("a.b", plain_file(hello.clone(), false)),
            ("a0", plain_file(pointer.clone(), false)),
            ("link", TreeValue::Symlink(link.clone())),
            ("run", plain_file(hello.clone(), true)),
            ("sub", TreeValue::GitSubmodule(submodule)),
        ];
        let tree = write_tree(&head, entries).await;
        let commit = reef.commit(&base, with_tree(tree.clone())).await;
        let head = reef.repo.readonly();
        let mut exporter = Exporter::new(&head, hash).unwrap();
        exporter.id(commit.id()).await.unwrap();
        let remembered = |kind, id: &[u8]| {
            let git = backend(&head).cache().exported(kind, &reef_id(id));
            hex(&git.unwrap().unwrap())
        };
        assert_eq!(remembered(MapKind::Tree, tree.as_bytes()), expected);
        assert_eq!(remembered(MapKind::File, hello.as_bytes()), hello_git);
        assert_eq!(remembered(MapKind::File, pointer.as_bytes()), pointer_git);
        assert_eq!(remembered(MapKind::Symlink, link.as_bytes()), target_git);
    }
}

// ---------------------------------------------------------------- history jj wrote in git

/// A git repository whose history jj's git backend wrote, migrated to the Reef backend.
struct Migrated {
    hash: GitHash,
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// jj's commits, parents first: the git id, the bytes, and whether jj wrote its
    /// `change-id` header.
    history: Vec<(gix::ObjectId, Vec<u8>, bool)>,
}

fn jj_git_backend(dir: &Path, git: &Path, header: bool) -> GitBackend {
    let store = dir.join(format!("store-{header}"));
    std::fs::create_dir(&store).unwrap();
    let settings = GitBackendSettings {
        git_executable: "git".into(),
        write_change_id_header: header,
        user_name: "Reef Test".into(),
        user_email: "reef-test@example.com".into(),
    };
    GitBackend::init_external(&settings, &store, git).unwrap()
}

/// jj's tree of a file, an executable in a directory, a symlink and a submodule, and one of
/// the file alone.
async fn jj_trees(backend: &GitBackend, hash: GitHash) -> (TreeId, TreeId) {
    let mut contents = Cursor::new(b"a file\n".to_vec());
    let file = backend.write_file(RepoPath::root(), &mut contents).await;
    let file = file.unwrap();
    let link = backend.write_symlink(RepoPath::root(), "file").await;
    let tree = async |entries: Vec<(&str, TreeValue)>| {
        let entries = entries
            .into_iter()
            .map(|(name, value)| (RepoPathComponentBuf::new(name).unwrap(), value))
            .collect();
        let tree = JjTree::from_sorted_entries(entries);
        backend.write_tree(RepoPath::root(), &tree).await.unwrap()
    };
    let inner = tree(vec![("run", plain_file(file.clone(), true))]).await;
    let small = tree(vec![("file", plain_file(file.clone(), false))]).await;
    let submodule = TreeValue::GitSubmodule(CommitId::new(vec![0x22; hash.id_len()]));
    let full = tree(vec![
        ("dir", TreeValue::Tree(inner)),
        ("file", plain_file(file, false)),
        ("link", TreeValue::Symlink(link.unwrap())),
        ("sub", submodule),
    ])
    .await;
    (small, full)
}

async fn migrated(hash: GitHash) -> Migrated {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let format = if hash == GitHash::Sha1 {
        "sha1"
    } else {
        "sha256"
    };
    let init = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["init", "-q", "--initial-branch=main"])
        .arg(format!("--object-format={format}"))
        .arg(&root)
        .status()
        .unwrap();
    assert!(init.success());
    let on = jj_git_backend(dir.path(), &root.join(".git"), true);
    let off = jj_git_backend(dir.path(), &root.join(".git"), false);
    let (small, full) = jj_trees(&on, hash).await;

    let mut history = Vec::new();
    let mut write = async |header: bool,
                           parents: &[&CommitId],
                           tree: &TreeId,
                           by: Signature,
                           description: &str| {
        let change = u8::try_from(history.len() + 1).unwrap();
        let commit = JjCommit {
            parents: parents.iter().map(|id| (*id).clone()).collect(),
            predecessors: vec![],
            root_tree: Merge::resolved(tree.clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![change; 16]),
            description: description.to_owned(),
            author: by.clone(),
            committer: by,
            secure_sig: None,
        };
        let backend = if header { &on } else { &off };
        let (id, _) = backend.write_commit(commit, None).await.unwrap();
        let git = git_oid(id.as_bytes());
        let repo = gix::open(&root).unwrap();
        history.push((git, repo.find_object(git).unwrap().data.clone(), header));
        id
    };
    let at = |name: &str, second: i64, zone| person(name, 1_700_000_000_000 + second * 1000, zone);
    let none = on.root_commit_id().clone();
    let first = write(true, &[&none], &small, at("A", 0, 60), "first\n").await;
    let odd = at("A", 1, -210);
    let odd = write(false, &[&first], &full, odd, "no header, no newline").await;
    let nameless = at("", 2, 345);
    let nameless = write(true, &[&first], &small, nameless, "empty name\n").await;
    let merge = at("A", 3, -30);
    let merge = write(true, &[&odd, &nameless], &full, merge, "a merge\n").await;
    let last = write(false, &[&merge], &small, at("A", 4, 0), "last, no header\n").await;
    let head = format!("{}\n", last.hex());
    std::fs::write(root.join(".git/refs/heads/main"), head).unwrap();

    let mut repo = Repo::init_in_git_repo(&root, &settings(), None)
        .await
        .unwrap();
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import"))
        .await
        .unwrap();
    let cancel = AtomicBool::new(false);
    let options = MigrateOptions {
        min_free_bytes: 0,
        cancel: &cancel,
    };
    migrate(&root, &settings(), options, &mut |_| {})
        .await
        .unwrap();
    std::fs::rename(root.join(".jj/repo"), root.join(".jj/repo.git-backend")).unwrap();
    std::fs::rename(root.join(STAGING_DIR), root.join(".jj/repo")).unwrap();
    Migrated {
        hash,
        _dir: dir,
        root,
        history,
    }
}

async fn load(repo_path: &Path) -> Arc<ReadonlyRepo> {
    let factories = store_factories(Arc::new(NoSources));
    let loader = RepoLoader::init_from_file_system(&settings(), repo_path, &factories).unwrap();
    loader.load_at_head(None).await.unwrap()
}

impl Migrated {
    fn repo_path(&self) -> PathBuf {
        self.root.join(".jj/repo")
    }

    /// The Reef commit of each of jj's, from the migration's pairs.
    fn reef_ids(&self, repo: &ReadonlyRepo) -> Vec<CommitId> {
        let map = backend(repo).cache().git_map();
        self.history
            .iter()
            .map(|(git, ..)| {
                let reef = map.to_reef(MapKind::Commit, git.as_bytes()).unwrap();
                CommitId::from_bytes(reef.expect("the migrator paired it").as_bytes())
            })
            .collect()
    }

    fn git_ids(&self) -> Vec<gix::ObjectId> {
        self.history.iter().map(|(git, ..)| *git).collect()
    }
}

/// Commits Reef writes on top of the migrated history: one with a new file, a merge with an
/// old commit, and two on it that differ only in milliseconds.
async fn native_commits(root: &Path, on: &CommitId, old: &CommitId) -> Vec<CommitId> {
    let head = load(&root.join(".jj/repo")).await;
    let file = write_file(&head, b"new\n").await;
    let tree = write_tree(&head, vec![("new", plain_file(file, false))]).await;
    let mut tx = head.start_transaction();
    let mut write = async |parents: Vec<CommitId>, change, description: &str, millis| {
        let tree = MergedTree::resolved(head.store().clone(), tree.clone());
        let commit = tx
            .repo_mut()
            .new_commit(parents, tree)
            .set_change_id(ChangeId::new(vec![change; 16]))
            .set_description(description)
            .set_author(person("A", millis, 0))
            .set_committer(person("A", millis, 0))
            .write()
            .await
            .unwrap();
        commit.id().clone()
    };
    let native = write(vec![on.clone()], 0x41, "native\n", 1_000).await;
    let merge = write(vec![native.clone(), old.clone()], 0x42, "a merge\n", 2_000).await;
    let twin = write(vec![merge.clone()], 0x43, "twin\n", 5_001).await;
    let other = write(vec![merge.clone()], 0x43, "twin\n", 5_999).await;
    assert_ne!(twin, other);
    tx.commit("native").await.unwrap();
    vec![native, merge, twin, other]
}

async fn ids_of(repo_path: &Path, commits: &[CommitId]) -> Vec<gix::ObjectId> {
    let repo = load(repo_path).await;
    let mut exporter = Exporter::new(&repo, GitHash::Sha1).unwrap();
    let mut ids = Vec::new();
    // The newest first, so that the walk has the whole history to work out.
    for commit in commits.iter().rev() {
        ids.push(exporter.id(commit).await.unwrap());
    }
    ids.reverse();
    ids
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// A copy of the repository whose store holds the objects `commits` reach and nothing else,
/// as a clone from a store does: no pairs and no remembered ids.
fn clone_of(migrated: &Migrated, commits: &[CommitId], to: &Path) {
    copy_dir(&migrated.repo_path(), to);
    std::fs::remove_dir_all(to.join("store/reef")).unwrap();
    let from = ObjectCache::open(&migrated.repo_path().join("store/reef")).unwrap();
    let into = ObjectCache::init(&to.join("store/reef")).unwrap();
    let mut pending: Vec<ObjectId> = commits.iter().map(|id| reef_id(id.as_bytes())).collect();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE || !seen.insert(id) {
            continue;
        }
        let bytes = from.get(&id).unwrap().unwrap();
        into.insert(&bytes, false).unwrap();
        pending.extend(decode(&bytes).unwrap().references());
    }
    into.flush().unwrap();
}

/// jj's history comes out byte for byte, and with its origins taken away the rule for
/// Reef's own commits writes the same bytes.
#[tokio::test]
async fn jjs_history_comes_out_byte_for_byte() {
    for hash in [GitHash::Sha1, GitHash::Sha256] {
        byte_for_byte(hash).await;
    }
}

async fn byte_for_byte(hash: GitHash) {
    let migrated = migrated(hash).await;
    let repo = load(&migrated.repo_path()).await;
    let mut exporter = Exporter::new(&repo, migrated.hash).unwrap();
    let kind = match hash {
        GitHash::Sha1 => gix::hash::Kind::Sha1,
        GitHash::Sha256 => gix::hash::Kind::Sha256,
    };
    for ((git, bytes, header), reef) in migrated.history.iter().zip(migrated.reef_ids(&repo)) {
        assert_eq!(exporter.id(&reef).await.unwrap(), *git);
        let encoded = encoding(&repo, &reef);
        let mut commit = reef_commit(&encoded);
        let origin = gix::objs::CommitRef::from_bytes(bytes, kind).unwrap();
        let parents: Vec<_> = origin.parents().collect();
        let tree = origin.tree();
        let body = commit_body(hash, &commit, &parents, &tree).unwrap();
        assert_eq!((body.from, &body.bytes[..]), (BodyFrom::Origin, &bytes[..]));

        commit.git_origin = b"";
        let body = commit_body(hash, &commit, &parents, &tree).unwrap();
        let mut written = String::from_utf8(body.bytes.into_owned()).unwrap();
        if !header {
            let change = ChangeId::new(commit.change_id.to_vec()).reverse_hex();
            written = written.replace(&format!("change-id {change}\n"), "");
        }
        assert_eq!(written.as_bytes(), bytes, "{git}");
    }
}

/// The landing gate holds a submodule to the hash of the history it lands on.
#[tokio::test]
async fn the_gate_takes_the_hash_from_the_history() {
    for hash in [GitHash::Sha1, GitHash::Sha256] {
        let migrated = migrated(hash).await;
        let repo = Repo::open(&migrated.root, &settings()).await.unwrap();
        let head = repo.readonly();
        let main = land::destination_head(&head, "main").unwrap();
        let main = CommitId::try_from_hex(main.as_str()).unwrap();
        let main = head.store().get_commit_async(&main).await.unwrap();
        for length in [20, 32] {
            let submodule = TreeValue::GitSubmodule(CommitId::new(vec![7; length]));
            let tree = write_tree(&head, vec![("sub", submodule)]).await;
            let tree = MergedTree::resolved(head.store().clone(), tree);
            let mut tx = head.start_transaction();
            let commit = tx
                .repo_mut()
                .new_commit(vec![main.id().clone()], tree)
                .set_description("a submodule\n")
                .write()
                .await
                .unwrap();
            let next = tx.commit("a change").await.unwrap();
            let preview = land::preview(&next, &target(&commit)).await;
            if length == hash.id_len() {
                preview.unwrap();
            } else {
                let refused = NotExportable::SubmoduleHash { path: "sub".into() };
                assert_eq!(refusal(preview.map(drop)), (hex_id(commit.id()), refused));
            }
        }
    }
}

/// The migrating machine, a clone with an empty index, a restored backup and a rebuilt
/// index give one id for every commit, the old ones and Reef's own.
#[tokio::test]
async fn every_machine_gives_one_id() {
    let migrated = migrated(GitHash::Sha1).await;
    // Closed at once: the index is rebuilt below, which takes the store for itself.
    let old = {
        let repo = load(&migrated.repo_path()).await;
        migrated.reef_ids(&repo)
    };
    let native = native_commits(&migrated.root, &old[4], &old[1]).await;
    let all: Vec<CommitId> = old.iter().chain(&native).cloned().collect();
    let first = ids_of(&migrated.repo_path(), &all).await;
    assert_eq!(first[..5], migrated.git_ids());
    assert_eq!(first[7], first[8], "milliseconds are not in git's bytes");

    let store = migrated.repo_path().join("store/reef");
    let dir = tempfile::tempdir().unwrap();

    let clone = dir.path().join("clone");
    clone_of(&migrated, &all, &clone);
    {
        let empty = ObjectCache::open(&clone.join("store/reef")).unwrap();
        let paired = empty
            .git_map()
            .to_reef(MapKind::Commit, first[0].as_bytes());
        assert_eq!(paired.unwrap(), None);
    }
    assert_eq!(ids_of(&clone, &all).await, first, "a clone");

    let restored = dir.path().join("restored");
    copy_dir(&migrated.repo_path(), &restored);
    std::fs::remove_dir_all(restored.join("store/reef")).unwrap();
    ObjectCache::open(&store)
        .unwrap()
        .backup_to(&restored.join("store/reef"))
        .unwrap();
    assert_eq!(ids_of(&restored, &all).await, first, "a restored backup");

    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(store.join(format!("index.sqlite3{suffix}")));
    }
    ObjectCache::rebuild_index(&store).unwrap();
    let rebuilt = ids_of(&migrated.repo_path(), &all).await;
    assert_eq!(rebuilt, first, "a rebuilt index");
}

/// `recognize` finds every commit that `id` names, on a machine that never exported, and
/// nothing when one byte differs.
#[tokio::test]
async fn recognize_finds_every_commit_id_names() {
    let migrated = migrated(GitHash::Sha1).await;
    let repo = load(&migrated.repo_path()).await;
    let old = migrated.reef_ids(&repo);
    let native = native_commits(&migrated.root, &old[4], &old[1]).await;
    let all: Vec<CommitId> = old.iter().chain(&native).cloned().collect();
    let ids = ids_of(&migrated.repo_path(), &all).await;

    // Each commit's git bytes, tree and parents, as a git host would send them.
    let mut sent = Vec::new();
    let repo = load(&migrated.repo_path()).await;
    for id in &all {
        let encoded = encoding(&repo, id);
        let commit = reef_commit(&encoded);
        let parents: Vec<CommitId> = commit
            .parents
            .iter()
            .map(|id| CommitId::from_bytes(id.as_bytes()))
            .collect();
        let git_parents: Vec<gix::ObjectId> = parents
            .iter()
            .filter_map(|parent| all.iter().position(|id| id == parent))
            .map(|at| ids[at])
            .collect();
        let tree = commit.trees[0];
        let git_tree = backend(&repo)
            .cache()
            .git_map()
            .to_git(MapKind::Tree, &tree);
        let git_tree = git_tree.unwrap().pop().unwrap_or_else(|| {
            let cached = backend(&repo).cache().exported(MapKind::Tree, &tree);
            cached.unwrap().unwrap()
        });
        let tree_oid = git_oid(&git_tree);
        let body = commit_body(GitHash::Sha1, &commit, &git_parents, &tree_oid).unwrap();
        let tree = TreeId::from_bytes(tree.as_bytes());
        sent.push((body.bytes.into_owned(), tree, parents));
    }
    drop(repo);

    // The other machine: the same objects, no pairs and no remembered ids.
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    clone_of(&migrated, &all, &other);
    let repo = load(&other).await;
    let mut exporter = Exporter::new(&repo, GitHash::Sha1).unwrap();
    for (n, (body, tree, parents)) in sent.iter().enumerate() {
        let mut found = exporter.recognize(body, tree, parents).await.unwrap();
        found.sort();
        let mut expected: Vec<CommitId> = all
            .iter()
            .zip(&ids)
            .filter(|(_, id)| **id == ids[n])
            .map(|(commit, _)| commit.clone())
            .collect();
        expected.sort();
        assert_eq!(found, expected, "commit {n}");

        let mut other = body.clone();
        *other.last_mut().unwrap() ^= 1;
        let found = exporter.recognize(&other, tree, parents).await.unwrap();
        assert_eq!(found, [], "commit {n} with another last byte");
    }
    assert_eq!(ids[7], ids[8]);
}
