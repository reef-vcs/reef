//! Test 9 of R4.03 PR 4: git ids for SHA-1 and SHA-256 equal `git hash-object`'s for a fixture
//! committed as bytes (no `git` binary at test time). The expected ids were produced by git
//! 2.54 from the same fixture bytes.

#![cfg(feature = "git")]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test binary: a failed expectation is the failure report"
)]

use reef_objects::git::{
    GitEntry, GitHash, TreeError, blob_id, commit_id, hex, origin_signature, origin_tree,
    parse_hex, tree_id,
};

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2));
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect()
}

fn read(bytes: &[u8]) -> impl std::io::Read + '_ {
    std::io::Cursor::new(bytes)
}

const ROOT_COMMIT_BODY_SHA1: &[u8] = b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nroot commit\n";

const ROOT_COMMIT_BODY_SHA256: &[u8] =
    b"tree 26b302c107f0bbf87ba998fb23d39934e449ce3c8fcb1b65edf1152e9956f09b\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nroot commit\n";

struct Expected {
    hello: &'static str,
    world: &'static str,
    script: &'static str,
    link: &'static str,
    odd: &'static str,
    subtree: &'static str,
    root_tree: &'static str,
    root_commit: &'static str,
    child_commit: &'static str,
    commit_body: &'static [u8],
    padded_body: &'static str,
    padded_tree: &'static str,
}

const SHA1: Expected = Expected {
    hello: "ce013625030ba8dba906f756967f9e9ca394464a",
    world: "cc628ccd10742baea8241c5924df992b5c019f71",
    script: "4163036efa65bd4a469e752267498f01ea36a55c",
    link: "1de565933b05f74c75ff9a6520af5f9f8a5a2f1d",
    odd: "994e126d270f6ab080f20051254741652e2bc726",
    subtree: "721eea743f274b162a059c0032155c36a62cd740",
    root_tree: "81b4bbd2786da91739f452417516181ba7a54e93",
    root_commit: "f71c95c548099388ca7f700262a1668730b0eb1f",
    child_commit: "b9160532886943b8059725394fea754a9f3e2677",
    commit_body: ROOT_COMMIT_BODY_SHA1,
    padded_body: "3031303036343420612e74787400ce013625030ba8dba906f756967f9e9ca394464a\
                  303430303030206100e31a96220fbfbe7601ecc086a36b96dc27a8867e",
    padded_tree: "1833680f6e6be61b1e2edd7117fa9a14167730e5",
};

const SHA256: Expected = Expected {
    hello: "2cf8d83d9ee29543b34a87727421fdecb7e3f3a183d337639025de576db9ebb4",
    world: "e00c50e16a2df38f8d6bf809e181ad0248da6e6719f35f9f7e65d6f606199f7f",
    script: "55832c1f0df1086af83cc3c15359e9537e7dd5c52fbe1a772a3d96583b04d2dd",
    link: "fed183069fe19669f65384b7a5d87b447abf0a29591abf6800df208a55af5b02",
    odd: "5c309e17df27a32f1e9d870a19d4ea71faff46749a6c1d15035e591087f96eaa",
    subtree: "863b36268aa83c8864ed84a1b45785e70fb8fec24a95a36fde2f8f9c61afa5ca",
    root_tree: "26b302c107f0bbf87ba998fb23d39934e449ce3c8fcb1b65edf1152e9956f09b",
    root_commit: "abed4001755127026c707cd389b88ce5c74a3b4013409988e02668dd5c91fe41",
    child_commit: "0606d219ab5fe9c1f02d4acc78d543a4d371fd1c1f14c1101f63395046ba91ec",
    commit_body: ROOT_COMMIT_BODY_SHA256,
    padded_body: "3031303036343420612e747874002cf8d83d9ee29543b34a87727421fdecb7e3f3a1\
                  83d337639025de576db9ebb43034303030302061\
                  0061fba3f21d5bd4b757298674dee23839e6758743b64675ecc771c93efc12a21b",
    padded_tree: "a70ac3cdaa954d5034d72d66ca03ef230d3977385519d38da2831ad95c42d72d",
};

fn check(kind: GitHash, expected: &Expected) {
    let ids = [
        blob_id(kind, read(b"")).expect("empty blob"),
        blob_id(kind, read(b"hello\n")).expect("hello"),
        blob_id(kind, read(b"world\n")).expect("world"),
        blob_id(kind, read(b"#!/bin/sh\necho hi\n")).expect("script"),
        blob_id(kind, read(b"target")).expect("link"),
        blob_id(kind, read(b"odd\n")).expect("odd"),
    ];
    let empty_blob = if kind == GitHash::Sha1 {
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    } else {
        "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
    };
    assert_eq!(hex(&ids[0]), empty_blob);
    assert_eq!(hex(&ids[1]), expected.hello);
    assert_eq!(hex(&ids[2]), expected.world);
    assert_eq!(hex(&ids[3]), expected.script);
    assert_eq!(hex(&ids[4]), expected.link);
    assert_eq!(hex(&ids[5]), expected.odd);

    let submodule: Vec<u8> = match kind {
        GitHash::Sha1 => vec![0x11; 20],
        GitHash::Sha256 => vec![0x11; 32],
    };
    let subtree = tree_id(
        kind,
        &[GitEntry {
            name: b"b.txt",
            mode: b"100644",
            id: &ids[2],
        }],
    )
    .expect("subtree");
    assert_eq!(hex(&subtree), expected.subtree);

    let root_entries = [
        GitEntry {
            name: b"dir",
            mode: b"40000",
            id: &subtree,
        },
        GitEntry {
            name: b"file.txt",
            mode: b"100644",
            id: &ids[1],
        },
        GitEntry {
            name: b"link",
            mode: b"120000",
            id: &ids[4],
        },
        GitEntry {
            name: b"odd.txt",
            mode: b"100664",
            id: &ids[5],
        },
        GitEntry {
            name: b"run.sh",
            mode: b"100755",
            id: &ids[3],
        },
        GitEntry {
            name: b"sub",
            mode: b"160000",
            id: &submodule,
        },
    ];
    let root = tree_id(kind, &root_entries).expect("root tree");
    assert_eq!(hex(&root), expected.root_tree);
    // Tree order is git's: a submitted permutation gives the same id.
    let mut reversed = root_entries;
    reversed.reverse();
    assert_eq!(tree_id(kind, &reversed).expect("root tree"), root);

    let root_commit = commit_id(kind, expected.commit_body).expect("root commit");
    assert_eq!(hex(&root_commit), expected.root_commit);
    let child_body = {
        let mut body = Vec::new();
        body.extend_from_slice(b"tree ");
        body.extend_from_slice(expected.root_tree.as_bytes());
        body.extend_from_slice(b"\nparent ");
        body.extend_from_slice(hex(&root_commit).as_bytes());
        body.extend_from_slice(
            b"\nauthor Test Author <author@example.com> 1700000000 +0000\n\
              committer Test Committer <committer@example.com> 1700000001 -0500\n\nchild commit\n",
        );
        body
    };
    let child_commit = commit_id(kind, &child_body).expect("child commit");
    assert_eq!(hex(&child_commit), expected.child_commit);

    // origin_tree reads the raw id from the `tree` header.
    assert_eq!(
        origin_tree(expected.commit_body).expect("origin tree"),
        unhex(expected.root_tree)
    );
}

/// A raw git tree body as entries.
fn entries_of(kind: GitHash, mut body: &[u8]) -> Vec<GitEntry<'_>> {
    let mut entries = Vec::new();
    while !body.is_empty() {
        let space = body.iter().position(|&byte| byte == b' ').expect("space");
        let nul = body.iter().position(|&byte| byte == 0).expect("NUL");
        let (id, rest) = body[nul + 1..].split_at(kind.id_len());
        entries.push(GitEntry {
            mode: &body[..space],
            name: &body[space + 1..nul],
            id,
        });
        body = rest;
    }
    entries
}

/// The fixture is a tree git itself stored from these bytes, with `git hash-object -t tree -w
/// --literally`, which `git fsck` reports as `zeroPaddedFilemode`: the file `a.txt` as
/// `0100644` and the directory `a` as `040000`. Git compares the directory's name as `a/`, so
/// it sorts second.
fn check_padded(kind: GitHash, expected: &Expected) {
    let body = unhex(expected.padded_body);
    let mut entries = entries_of(kind, &body);
    let modes: Vec<&[u8]> = entries.iter().map(|entry| entry.mode).collect();
    assert_eq!(modes, [&b"0100644"[..], b"040000"]);
    entries.reverse();
    assert_eq!(
        hex(&tree_id(kind, &entries).expect("padded tree")),
        expected.padded_tree
    );
}

#[test]
fn ids_match_git() {
    check(GitHash::Sha1, &SHA1);
    check(GitHash::Sha256, &SHA256);
    check_padded(GitHash::Sha1, &SHA1);
    check_padded(GitHash::Sha256, &SHA256);
}

#[test]
fn a_mode_that_is_not_octal_has_no_tree_id() {
    let empty_tree = unhex("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    for mode in [&b""[..], b"10064x", b"100648"] {
        let entry = GitEntry {
            name: b"a",
            mode,
            id: &empty_tree,
        };
        assert!(
            matches!(tree_id(GitHash::Sha1, &[entry]), Err(TreeError::BadMode(_))),
            "{mode:?}"
        );
    }
}

#[test]
fn non_canonical_directory_mode_sorts_like_git() {
    // git mktree of `a` (mode 40755, the empty tree) and `a.txt` (mode 100644, "hello\n").
    let empty_tree = unhex("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    let hello = unhex("ce013625030ba8dba906f756967f9e9ca394464a");
    let entries = [
        GitEntry {
            name: b"a",
            mode: b"40755",
            id: &empty_tree,
        },
        GitEntry {
            name: b"a.txt",
            mode: b"100644",
            id: &hello,
        },
    ];
    let id = tree_id(GitHash::Sha1, &entries).expect("tree id");
    assert_eq!(hex(&id), "3435fbaec96bb7ef694c4fc1796a0cd25ab44d72");
    let mut reversed = entries;
    reversed.reverse();
    assert_eq!(tree_id(GitHash::Sha1, &reversed).expect("tree id"), id);
}

#[test]
fn origin_parses_the_tree_and_gpgsig_headers() {
    let body = b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
parent f71c95c548099388ca7f700262a1668730b0eb1f\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\
gpgsig -----BEGIN PGP SIGNATURE-----\n \n abcdef\n -----END PGP SIGNATURE-----\n\nroot commit\n";
    let (signature, signed_data) = origin_signature(GitHash::Sha1, body).expect("a gpgsig header");
    assert_eq!(
        signature,
        b"-----BEGIN PGP SIGNATURE-----\n\nabcdef\n-----END PGP SIGNATURE-----\n"
    );
    assert_eq!(
        signed_data,
        b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
parent f71c95c548099388ca7f700262a1668730b0eb1f\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nroot commit\n"
    );
    assert_eq!(origin_signature(GitHash::Sha1, ROOT_COMMIT_BODY_SHA1), None);
    assert_eq!(origin_signature(GitHash::Sha256, body), None);
    assert!(origin_tree(b"no tree header\n").is_err());
}

#[test]
fn origin_signature_edge_cases_match_gix() {
    // A single-line gpgsig value has no trailing newline, as gix's any_header_field returns it.
    let single = b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\
gpgsig single-line-sig\n\nmsg\n";
    let (signature, signed_data) = origin_signature(GitHash::Sha1, single).expect("single line");
    assert_eq!(signature, b"single-line-sig");
    assert_eq!(
        signed_data,
        b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nmsg\n"
    );

    // A body whose message has no final newline keeps it that way in the signed data.
    let unterminated_message = b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\
gpgsig sig\n line2\n\nmsg without newline";
    let (signature, signed_data) =
        origin_signature(GitHash::Sha1, unterminated_message).expect("unterminated message");
    assert_eq!(signature, b"sig\nline2\n");
    assert_eq!(
        signed_data,
        b"tree 81b4bbd2786da91739f452417516181ba7a54e93\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nmsg without newline"
    );

    // A gpgsig run whose last continuation line lacks a newline falls back to single-line
    // handling: the signature is the first line's value and every continuation line stays in
    // the signed data, as gix's any_header_field_multi_line fails and falls back.
    let unterminated_continuation = concat!(
        "tree 81b4bbd2786da91739f452417516181ba7a54e93\n",
        "author Test Author <author@example.com> 1700000000 +0000\n",
        "committer Test Committer <committer@example.com> 1700000001 -0500\n",
        "gpgsig sig\n",
        " cont1\n",
        " cont2",
    )
    .as_bytes();
    let (signature, signed_data) = origin_signature(GitHash::Sha1, unterminated_continuation)
        .expect("unterminated continuation");
    assert_eq!(signature, b"sig");
    assert_eq!(
        signed_data,
        concat!(
            "tree 81b4bbd2786da91739f452417516181ba7a54e93\n",
            "author Test Author <author@example.com> 1700000000 +0000\n",
            "committer Test Committer <committer@example.com> 1700000001 -0500\n",
            " cont1\n",
            " cont2",
        )
        .as_bytes()
    );

    // CRLF terminators on the gpgsig lines (the tree, author and committer lines are LF)
    // stay in the signature and the signed data as they are.
    let crlf = concat!(
        "tree 81b4bbd2786da91739f452417516181ba7a54e93\n",
        "author Test Author <author@example.com> 1700000000 +0000\n",
        "committer Test Committer <committer@example.com> 1700000001 -0500\n",
        "gpgsig -----BEGIN PGP SIGNATURE-----\r\n",
        " \r\n",
        " abcdef\r\n",
        " -----END PGP SIGNATURE-----\r\n",
        "\n",
        "root commit\n",
    )
    .as_bytes();
    let (signature, signed_data) = origin_signature(GitHash::Sha1, crlf).expect("crlf");
    assert_eq!(
        signature,
        b"-----BEGIN PGP SIGNATURE-----\r\n\r\nabcdef\r\n-----END PGP SIGNATURE-----\r\n"
    );
    assert_eq!(
        signed_data,
        concat!(
            "tree 81b4bbd2786da91739f452417516181ba7a54e93\n",
            "author Test Author <author@example.com> 1700000000 +0000\n",
            "committer Test Committer <committer@example.com> 1700000001 -0500\n",
            "\n",
            "root commit\n",
        )
        .as_bytes()
    );
}

#[test]
fn origin_signature_reads_gpgsig_sha256_for_sha256() {
    let body = b"tree 26b302c107f0bbf87ba998fb23d39934e449ce3c8fcb1b65edf1152e9956f09b\n\
parent abed4001755127026c707cd389b88ce5c74a3b4013409988e02668dd5c91fe41\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\
gpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n line2\n -----END SSH SIGNATURE-----\n\nsha256 commit\n";
    let (signature, signed_data) =
        origin_signature(GitHash::Sha256, body).expect("a gpgsig-sha256 header");
    assert_eq!(
        signature,
        b"-----BEGIN SSH SIGNATURE-----\nline2\n-----END SSH SIGNATURE-----\n"
    );
    assert_eq!(
        signed_data,
        b"tree 26b302c107f0bbf87ba998fb23d39934e449ce3c8fcb1b65edf1152e9956f09b\n\
parent abed4001755127026c707cd389b88ce5c74a3b4013409988e02668dd5c91fe41\n\
author Test Author <author@example.com> 1700000000 +0000\n\
committer Test Committer <committer@example.com> 1700000001 -0500\n\nsha256 commit\n"
    );
    assert_eq!(origin_signature(GitHash::Sha1, body), None);
}

#[test]
fn hex_and_tree_header_are_strict() {
    assert!(parse_hex(&"+0".repeat(20)).is_err());
    assert!(parse_hex(&"A".repeat(40)).is_err());
    let plus_tree = format!("tree {}", "+0".repeat(20));
    assert!(origin_tree(plus_tree.as_bytes()).is_err());
    let uppercase_tree = format!("tree {}", "A".repeat(40));
    assert!(origin_tree(uppercase_tree.as_bytes()).is_err());
    let later_tree = b"parent f71c95c548099388ca7f700262a1668730b0eb1f\n\
tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\nlate tree header\n";
    assert!(origin_tree(later_tree).is_err());
    assert!(origin_tree(ROOT_COMMIT_BODY_SHA1).is_ok());
}
