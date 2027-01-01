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
    ExportError, Exporter, NameFault, NotExportable, OriginField, PersonFault, Who, check_entry,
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

fn signed(
    change: u8,
    name: &'static str,
    email: &'static str,
    message: &'static str,
) -> Commit<'static> {
    let by = Person {
        name,
        email,
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    fields(change, message, by)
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
        vector(
            "spaces around and inside a name and email",
            signed(14, " A  B ", " a@example.com ", "x\n"),
            &[0x11],
            "49b09b57503e8cea030ccb33659b6f10f84bcc38",
            "0da741b4a69309dde1e69e7849682ff9ce2df855fc742d322516de9485b76a5d",
        ),
        vector(
            "a name and email outside ASCII",
            signed(15, "Zoë 李雷", "zoë@例え.jp", "x\n"),
            &[0x11],
            "a2fc0b8885e66c5b890191422175b34a1ac8d39c",
            "13f4202190725611ca337d368b7c9debad72f0789b2947a46db371719bc31efe",
        ),
        vector(
            "control characters in a name and email",
            signed(16, "A\r\tB\u{1}", "a\u{7f}", "x\n"),
            &[0x11],
            "6340bf606850daf2ee6d18519da2c7ee92a300c5",
            "561f338055fe42c0cc39776edcfca13462ae53f055d31d1f817b6a797335f932",
        ),
        vector(
            "a message outside ASCII",
            signed(17, "A", "a@example.com", "é 李雷 \u{fffd}\u{feff}\u{1}\n"),
            &[0x11],
            "3ac64cf2cd1d18b293feeca4dd1eddf350863cf1",
            "10baee399a1b091f93beea1c6755afdc175ca75a6be60443897ebb057ffe6780",
        ),
        vector(
            "one parent twice",
            signed(18, "A", "a@example.com", "x\n"),
            &[0x11, 0x11],
            "90bacedef0953935f5f31b4cbc6101b18e37ded1",
            "091dc59fd17c92a1af0916cf0d30fc9a0cefb152e3a1b64a6a00c7ec14f853f0",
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
    hex(&commit_id(hash, &body).unwrap())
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
/// `.gitmodules` and `.gitattributes`), and names beside them that it takes.
#[test]
fn names_git_reads_as_its_own_are_refused() {
    let refused = |name: &str, value: EntryValue<'static>| match check_entry(
        GitHash::Sha1,
        &entry(name, value),
    ) {
        Ok(()) => None,
        Err(NotExportable::Name { path, why, .. }) => {
            assert_eq!(path, name);
            Some(why)
        }
        Err(other) => panic!("{name:?}: {other}"),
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
    let directory = || EntryValue::Tree(ObjectId::EMPTY_TREE);
    let submodule = || EntryValue::GitSubmodule(&[1; 20]);
    for name in [
        ".gitmodules",
        ".GITMODULES",
        "gitmod~1",
        "gitmod~4",
        "gi7eba~1",
        ".gitmodules .",
        ".gitm\u{200c}odules",
        "a\\.gitmodules",
    ] {
        for value in [link(), directory(), submodule()] {
            let why = refused(name, value);
            assert_eq!(why, Some(NameFault::GitModules), "{name:?}");
        }
        assert_eq!(refused(name, file(false)), None, "{name:?} as a file");
    }
    // As `git fsck --strict` of git 2.54 answers for a directory of each name.
    for name in [
        ".gitattributes",
        ".GITATTRIBUTES",
        ".gitattributes ",
        ".gitattributes.",
        ".gitattributes:x",
        ".gitattributes . ",
        "gitatt~1",
        "GITATT~4",
        "gitatt~1 .",
        "gitatt~1:s",
        "gi7d29~1",
        "GI7D29~9",
        "gi7d2~12",
        ".git\u{200c}attributes",
        "\u{feff}.gitattributes",
        ".gitattributes\u{200c}",
    ] {
        for value in [directory(), submodule()] {
            let why = refused(name, value);
            assert_eq!(why, Some(NameFault::GitAttributes), "{name:?}");
        }
        for value in [file(false), link()] {
            assert_eq!(refused(name, value), None, "{name:?}");
        }
    }
    // Short names that git cannot tell from either of the two.
    for name in ["gi7~1234", "gi~12345", "g~123456", "~1234567"] {
        assert!(refused(name, directory()).is_some(), "{name:?}");
    }
    for name in [
        ".gitx",
        "git~2",
        ".git0",
        "git",
        "a\\.g\u{200c}it",
        "gitatt~5",
        "gi7d29~",
        "gi7d29~0",
        "gi7d29~1x",
        ".gitattributesx",
        ".gitattributes .x",
        "a\\.gitattributes",
        ".gitattributes\\a",
        "gitattributes",
        "gitatt~1x",
        "gitmod~5",
        "gitmodules",
    ] {
        for value in [file(false), directory()] {
            assert_eq!(refused(name, value), None, "{name:?}");
        }
    }
    assert_eq!(refused(".gitignore", link()), None);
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
            check_entry(hash, &sub).unwrap_err(),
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
                assert_eq!(&body[..], bytes);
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
    let repository = GitHash::Sha256;
    assert_eq!(refused, Err(NotExportable::OtherHash { repository }));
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
    /// [`Reef::new`] with the git ids of `hash`, as a migration from such a repository
    /// records it.
    async fn of(hash: GitHash) -> Self {
        let mut reef = Reef::new().await;
        if hash == GitHash::Sha256 {
            let path = reef.dir.path().join(".jj/repo/store/reef/git-hash");
            std::fs::write(path, "sha256\n").unwrap();
            reef.repo = Repo::open(reef.dir.path(), &settings()).await.unwrap();
        }
        reef
    }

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
        let mut exporter = Exporter::new(&head).unwrap();
        exporter.id(commit).await
    }

    /// The Reef tree of the base commit.
    fn base_tree(&self) -> ObjectId {
        reef_commit(&encoding(&self.repo.readonly(), self.base.id())).trees[0]
    }
}

fn refusal(result: Result<(), LandError>) -> (CommitIdHex, NotExportable) {
    match result {
        Err(LandError::NotExportable { commit, why, .. }) => (commit, *why),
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
        submodule: false,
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
            name(".gitmodules", NameFault::GitModules),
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

/// The gate keeps what it works out in memory, so a landing writes no row to `git_exports`.
#[tokio::test]
async fn a_landing_stores_no_id() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let tree = reef.base_tree();
    let shown = {
        let head = reef.repo.readonly();
        let git = backend(&head).cache().exported(MapKind::Tree, &tree);
        hex(&git.unwrap().unwrap())
    };
    let bytes = origin(&shown, base_git, "");
    let imported = reef.add(&claiming(9, &base, tree, &bytes)).await;
    reef.land(&[&imported]).await.unwrap();
    let head = reef.repo.readonly();
    let row = backend(&head)
        .cache()
        .exported(MapKind::Commit, &reef_id(imported.id().as_bytes()));
    assert_eq!(row.unwrap(), None);
}

impl Reef {
    /// The gate's answer about landing `commit` on `bookmark`, above `below`.
    async fn judge(
        &self,
        below: &[&jj_lib::commit::Commit],
        commit: &jj_lib::commit::Commit,
        bookmark: &str,
    ) -> Result<(), LandError> {
        let on = |commit: &jj_lib::commit::Commit| LandTarget {
            bookmark: bookmark.into(),
            ..target(commit)
        };
        let below: Vec<LandTarget> = below.iter().map(|commit| on(commit)).collect();
        let head = self.repo.readonly();
        land::preview_above(&head, &below, &on(commit))
            .await
            .map(drop)
    }
}

/// History that came from git can hold what a strict host refuses as new. It goes out as it
/// is, and the gate refuses such an entry only in the commit that brings it in.
#[tokio::test]
async fn the_gate_refuses_an_entry_only_where_it_is_brought_in() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let head = reef.repo.readonly();
    let file = write_file(&head, b"x\n").await;
    let changed = write_file(&head, b"y\n").await;
    let link = backend(&head)
        .write_symlink(RepoPath::root(), "x")
        .await
        .unwrap();
    let text = |id: &FileId| plain_file(id.clone(), false);
    let no_commit = || TreeValue::GitSubmodule(CommitId::new(vec![0; 20]));
    // `d/git~1`, a submodule of the null id beside it, and a symlinked `.gitmodules`.
    let d = vec![
        ("f", text(&file)),
        ("git~1", text(&file)),
        ("sub", no_commit()),
    ];
    let d = write_tree(&head, d).await;
    let modules = || (".gitmodules", TreeValue::Symlink(link.clone()));
    let all = write_tree(&head, vec![modules(), ("d", TreeValue::Tree(d.clone()))]).await;

    // It came from git: the id of its tree is learned from an export of one that lies.
    let tree = reef_id(all.as_bytes());
    let bytes = origin(PUBLIC_TREE, base_git, "");
    let lie = reef.add(&claiming(8, &base, tree, &bytes)).await;
    reef.git_id(lie.id()).await.unwrap_err();
    let head = reef.repo.readonly();
    let shown = backend(&head).cache().exported(MapKind::Tree, &tree);
    let bytes = origin(&hex(&shown.unwrap().unwrap()), base_git, "");
    let history = reef.add(&claiming(9, &base, tree, &bytes)).await;
    let its_own = git_oid(&commit_id(GitHash::Sha1, &bytes).unwrap());
    assert_eq!(reef.git_id(history.id()).await.unwrap(), its_own);
    let name = |path: &str, why| NotExportable::Name {
        path: path.into(),
        why,
        submodule: false,
    };
    let expected = name(".gitmodules", NameFault::GitModules);
    let refused = refusal(reef.land(&[&history]).await);
    assert_eq!(refused, (hex_id(history.id()), expected));

    // Made `main`, as a migration leaves it.
    let head = reef.repo.readonly();
    let mut tx = head.start_transaction();
    let on_history = RefTarget::normal(history.id().clone());
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), on_history);
    reef.repo.set_head(tx.commit("main").await.unwrap());

    let head = reef.repo.readonly();
    let on = history.id().clone();
    // A change elsewhere in `d`, and one that removes what `d` and the root held.
    let kept = vec![
        ("f", text(&changed)),
        ("git~1", text(&file)),
        ("sub", no_commit()),
    ];
    let kept = write_tree(&head, kept).await;
    let removed = write_tree(&head, vec![("f", text(&file))]).await;
    let dir = |tree: &TreeId| TreeValue::Tree(tree.clone());
    let allowed = [
        vec![modules(), ("d", dir(&kept))],
        vec![("d", dir(&removed))],
    ];
    for entries in allowed {
        let tree = write_tree(&head, entries).await;
        let commit = reef.commit(&on, with_tree(tree)).await;
        reef.judge(&[], &commit, "main").await.unwrap();
        // It goes out too.
        reef.git_id(commit.id()).await.unwrap();
    }

    // Moved, copied, changed or new is brought in.
    let renamed = write_tree(&head, vec![("git~1", text(&changed))]).await;
    let other_link = backend(&head)
        .write_symlink(RepoPath::root(), "y")
        .await
        .unwrap();
    let git = |path: &str| name(path, NameFault::DotGit);
    let refused = [
        // `kept` was judged at `d`, where two of its entries were history's.
        (
            vec![modules(), ("d", dir(&d)), ("e", dir(&kept))],
            git("e/git~1"),
        ),
        (vec![modules(), ("e", dir(&d))], git("e/git~1")),
        // One tree twice: at `d`, where history had its entry, and new at `a`.
        (
            vec![modules(), ("a", dir(&kept)), ("d", dir(&kept))],
            git("a/git~1"),
        ),
        (
            vec![modules(), ("d", dir(&d)), ("git~1", text(&file))],
            git("git~1"),
        ),
        (vec![modules(), ("d", dir(&renamed))], git("d/git~1")),
        (
            vec![
                (".gitmodules", TreeValue::Symlink(other_link)),
                ("d", dir(&d)),
            ],
            name(".gitmodules", NameFault::GitModules),
        ),
    ];
    for (entries, expected) in refused {
        let tree = write_tree(&head, entries).await;
        let commit = reef.commit(&on, with_tree(tree)).await;
        let expected = (hex_id(commit.id()), expected);
        assert_eq!(refusal(reef.judge(&[], &commit, "main").await), expected);
        match reef.git_id(commit.id()).await {
            Err(ExportError::Refused { commit, why }) => assert_eq!((commit, why), expected),
            other => panic!("{other:?}"),
        }
    }

    // A merge with one parent that has the entries and one that does not.
    let side = write_tree(&head, vec![("side", text(&file))]).await;
    let side = reef.commit(&base, with_tree(side)).await;
    let head = reef.repo.readonly();
    let merged = vec![modules(), ("d", dir(&d)), ("side", text(&file))];
    let merged = write_tree(&head, merged).await;
    let merged = MergedTree::resolved(head.store().clone(), merged);
    for parents in [
        vec![on.clone(), side.id().clone()],
        vec![side.id().clone(), on.clone()],
    ] {
        let head = reef.repo.readonly();
        let mut tx = head.start_transaction();
        let merge = tx
            .repo_mut()
            .new_commit(parents, merged.clone())
            .set_description("a merge\n")
            .write()
            .await
            .unwrap();
        reef.repo.set_head(tx.commit("a merge").await.unwrap());
        reef.judge(&[&side], &merge, "main").await.unwrap();
        reef.git_id(merge.id()).await.unwrap();
    }
}

/// A commit with an origin keeps its git id whatever its change id, so a peer can write
/// others that answer to it: the one this machine paired comes first. One that says another
/// thing is left out, whatever a row says of it.
#[tokio::test]
async fn recognize_gives_the_paired_commit_first() {
    let migrated = migrated(GitHash::Sha1).await;
    let repo = load(&migrated.repo_path()).await;
    let old = migrated.reef_ids(&repo);
    let encoded = encoding(&repo, &old[1]);
    let paired = reef_commit(&encoded);
    let cache = backend(&repo).cache();
    let add = |commit: &Commit<'_>| {
        let mut bytes = Vec::new();
        Object::Commit(commit.clone()).encode(&mut bytes);
        let id = cache.insert_local(&bytes, false).unwrap();
        CommitId::from_bytes(id.as_bytes())
    };
    for change in 1..=8 {
        let mut copy = paired.clone();
        copy.change_id = [change; 16];
        add(&copy);
    }
    let mut lie = paired.clone();
    lie.description = "another message\n";
    let lie = add(&lie);
    let (git, body, _) = &migrated.history[1];
    cache
        .remember_exports(&[(
            MapKind::Commit,
            reef_id(lie.as_bytes()),
            git.as_bytes().to_vec(),
        )])
        .unwrap();

    let tree = TreeId::from_bytes(paired.trees[0].as_bytes());
    let parents: Vec<CommitId> = paired
        .parents
        .iter()
        .map(|id| CommitId::from_bytes(id.as_bytes()))
        .collect();
    let mut exporter = Exporter::new(&repo).unwrap();
    let found = exporter.recognize(body, &tree, &parents).await.unwrap();
    assert_eq!(found.len(), 9, "{found:?}");
    assert_eq!(found[0], old[1]);
    assert!(!found.contains(&lie));
}

/// Neither a workspace nor `edit_files` takes a submodule at a reserved name out of a
/// change, so the refusal gives only how to drop it. Another submodule is `edit_files`' to
/// remove.
#[tokio::test]
async fn a_submodule_is_told_only_what_works_for_its_name() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let to = |byte| TreeValue::GitSubmodule(CommitId::new(vec![byte; 20]));
    for (name, target, removable) in [
        (".git", to(7), false),
        ("git~1", to(7), false),
        ("GIT~1", to(0), false),
        (".jj", to(0), false),
        ("sub", to(0), true),
        (".gitmodules", to(7), true),
    ] {
        let tree = write_tree(&head, vec![(name, target)]).await;
        let commit = reef.commit(&base, with_tree(tree)).await;
        let said = reef.land(&[&commit]).await.unwrap_err().to_string();
        let id = commit.id().hex();
        let drop = format!("`reef proposal withdraw {id}`, then `reef abandon {id}`");
        assert!(said.contains(&drop), "{name}: {said}");
        let tool = "the `edit_files` tool, which `reef mcp` serves";
        assert_eq!(said.contains(tool), removable, "{name}: {said}");
        assert_eq!(said.contains("edit_files"), removable, "{name}: {said}");
    }
}

/// A path with a control character goes into no command: it would reach the terminal as it
/// is.
#[tokio::test]
async fn a_path_with_a_control_character_is_in_no_command() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let file = write_file(&head, b"x\n").await;
    let link = backend(&head)
        .write_symlink(RepoPath::root(), "x")
        .await
        .unwrap();
    // One that would be renamed and one that would be removed.
    for (name, value) in [
        ("git~1", plain_file(file, false)),
        (".gitmodules", TreeValue::Symlink(link)),
    ] {
        let below = write_tree(&head, vec![(name, value)]).await;
        let directory = "a\u{1b}[2J\nb";
        let tree = write_tree(&head, vec![(directory, TreeValue::Tree(below))]).await;
        let commit = reef.commit(&base, with_tree(tree)).await;
        let said = reef.land(&[&commit]).await.unwrap_err().to_string();
        assert!(said.contains("control character"), "{said}");
        assert!(!said.contains("`reef "), "{said}");
        assert!(!said.contains(char::is_control), "{said:?}");
    }
}

/// Recognizing git's bytes as a commit of ours stores no id: an export still refuses what it
/// refused before.
#[tokio::test]
async fn recognizing_a_commit_does_not_export_it() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let base_git = reef.git_id(&base).await.unwrap();
    let head = reef.repo.readonly();
    let text = write_file(&head, HELLO).await;
    let tree = write_tree(&head, vec![("git~1", plain_file(text, false))]).await;
    let bad = reef.commit(&base, with_tree(tree.clone())).await;
    // git's bytes of it, as a host would send them.
    let (_, [hello, ..], _) = TREE[0];
    let entries = [(entry("git~1", file(false)), git_oid(&raw(hello)))];
    let git_tree = tree_body(GitHash::Sha1, &entries).unwrap();
    let git_tree = git_oid(&tree_body_id(GitHash::Sha1, &git_tree).unwrap());
    let head = reef.repo.readonly();
    let encoded = encoding(&head, bad.id());
    let commit = reef_commit(&encoded);
    let body = commit_body(GitHash::Sha1, &commit, &[base_git], &git_tree).unwrap();
    let mut exporter = Exporter::new(&head).unwrap();
    let found = exporter
        .recognize(&body, &tree, std::slice::from_ref(&base))
        .await
        .unwrap();
    assert_eq!(found, [bad.id().clone()]);
    reef.git_id(bad.id()).await.unwrap_err();
}

/// A pair in `git_map` says nothing about a tree's names: the migrator pairs trees without
/// asking, so a paired tree is still checked when a commit brings it in.
#[tokio::test]
async fn a_paired_tree_is_still_checked() {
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
async fn a_repository_exports_under_the_hash_its_store_records() {
    for (hash, length) in [(GitHash::Sha1, 40), (GitHash::Sha256, 64)] {
        let mut reef = Reef::of(hash).await;
        let base = reef.base.id().clone();
        let first = reef.commit(&base, Spec::default()).await;
        let id = reef.git_id(first.id()).await.unwrap();
        assert_eq!(id.to_string().len(), length);
    }
}

/// The hash is written once, when the store is made, and read from nowhere else: a store
/// without it does not open.
#[tokio::test]
async fn a_store_without_its_git_hash_does_not_open() {
    let reef = Reef::new().await;
    let store = reef.dir.path().join(".jj/repo/store");
    let path = store.join("reef/git-hash");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "sha1\n");
    let again = ReefBackend::init(&store, None, GitHash::Sha256).unwrap_err();
    let again = format!("{again:?}");
    assert!(again.contains("another git hash"), "{again}");
    ReefBackend::init(&store, None, GitHash::Sha1).unwrap();

    for text in [Some("sha-1\n"), None] {
        match text {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        let error = ReefBackend::load(&store, None).unwrap_err();
        let error = format!("{error:?}");
        assert!(error.contains("git-hash"), "{error}");
        assert!(error.contains("SHA-1 or SHA-256"), "{error}");
        assert!(Repo::open(reef.dir.path(), &settings()).await.is_err());
    }
}

fn other_hash(
    commit: &jj_lib::commit::Commit,
    repository: GitHash,
) -> (CommitIdHex, NotExportable) {
    let why = NotExportable::OtherHash { repository };
    (hex_id(commit.id()), why)
}

/// A commit's own origin does not say what hash the repository is: one of the other hash is
/// refused, though nothing below it came from git, and what is below keeps its id.
#[tokio::test]
async fn a_commit_does_not_set_the_repository_hash() {
    let mut reef = Reef::new().await;
    let base = reef.base.id().clone();
    let bytes = origin(&"12".repeat(32), git_oid(&[1; 32]), "");
    let tree = reef.base_tree();
    let forged = reef.add(&claiming(9, &base, tree, &bytes)).await;
    let expected = other_hash(&forged, GitHash::Sha1);
    assert_eq!(refusal(reef.land(&[&forged]).await), expected);
    assert_eq!(reef.git_id(&base).await.unwrap().to_string().len(), 40);
}

/// In a SHA-256 repository a branch with nothing below it is held to SHA-256 as `main` is, and
/// a tree judged there is judged the same on `main`.
#[tokio::test]
async fn a_new_root_branch_is_held_to_the_repository_hash() {
    let mut reef = Reef::of(GitHash::Sha256).await;
    let base = reef.base.id().clone();
    let head = reef.repo.readonly();
    let root = head.store().root_commit_id().clone();
    let empty = reef.commit(&root, Spec::default()).await;
    let head = reef.repo.readonly();
    let mut tx = head.start_transaction();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("other"), RefTarget::normal(empty.id().clone()));
    reef.repo
        .set_head(tx.commit("a root branch").await.unwrap());

    for (length, held) in [(20, false), (32, true)] {
        let head = reef.repo.readonly();
        let target = TreeValue::GitSubmodule(CommitId::new(vec![7; length]));
        let below = write_tree(&head, vec![("sub", target)]).await;
        let tree = write_tree(&head, vec![("d", TreeValue::Tree(below))]).await;
        // The new root branch first, then `main`.
        for (parent, bookmark) in [(empty.id(), "other"), (&base, "main")] {
            let commit = reef.commit(parent, with_tree(tree.clone())).await;
            let judged = reef.judge(&[], &commit, bookmark).await;
            if held {
                judged.unwrap();
            } else {
                let path = "d/sub".into();
                let expected = (hex_id(commit.id()), NotExportable::SubmoduleHash { path });
                assert_eq!(refusal(judged), expected, "{bookmark}");
            }
        }
    }
}

/// The blobs and the tree of [`TREE`], made from their contents by the exporter.
#[tokio::test]
async fn the_exporter_hashes_content_as_git_does() {
    for (hash, [hello_git, target_git, pointer_git], expected) in TREE {
        let mut reef = Reef::of(hash).await;
        let base = reef.base.id().clone();
        let head = reef.repo.readonly();
        let hello = write_file(&head, HELLO).await;
        let pointer = write_file(&head, POINTER).await;
        let link = backend(&head)
            .write_symlink(RepoPath::root(), TARGET)
            .await
            .unwrap();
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
        let mut exporter = Exporter::new(&head).unwrap();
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
    let mut exporter = Exporter::new(&repo).unwrap();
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
    // A real clone learns the repository's git hash from its store (R4.03 PR 11).
    let hash = Path::new("store/reef/git-hash");
    std::fs::copy(migrated.repo_path().join(hash), to.join(hash)).unwrap();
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
    let mut exporter = Exporter::new(&repo).unwrap();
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
        assert_eq!(&body[..], &bytes[..]);

        commit.git_origin = b"";
        let body = commit_body(hash, &commit, &parents, &tree).unwrap();
        let mut written = String::from_utf8(body.into_owned()).unwrap();
        if !header {
            let change = ChangeId::new(commit.change_id.to_vec()).reverse_hex();
            written = written.replace(&format!("change-id {change}\n"), "");
        }
        assert_eq!(written.as_bytes(), bytes, "{git}");
    }
}

/// A migrated repository records its source's hash, and the landing gate holds a submodule
/// to it.
#[tokio::test]
async fn the_gate_takes_the_hash_the_migration_recorded() {
    for hash in [GitHash::Sha1, GitHash::Sha256] {
        let migrated = migrated(hash).await;
        let repo = Repo::open(&migrated.root, &settings()).await.unwrap();
        let head = repo.readonly();
        assert_eq!(backend(&head).git_hash(), hash);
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
    // The daemon's backup copies the git hash beside the cache.
    std::fs::copy(store.join("git-hash"), restored.join("store/reef/git-hash")).unwrap();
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
        sent.push((body.into_owned(), tree, parents));
    }
    drop(repo);

    // The other machine: the same objects, no pairs and no remembered ids.
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    clone_of(&migrated, &all, &other);
    let repo = load(&other).await;
    let mut exporter = Exporter::new(&repo).unwrap();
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
