//! `ReefBackend` (R4.03 PR 6, ADR 0128 decision 7): commits keep everything they
//! were given, a tree write after GC reads a file's root object for its size,
//! copy records are exact renames, and reads run without an async runtime.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::Path;

use futures::AsyncReadExt as _;
use jj_lib::backend::{
    Backend as _, BackendError, ChangeId, Commit, CommitId, CopyId, CopyRecord, FileId,
    MillisSinceEpoch, SecureSig, Signature, SigningFn, Timestamp, Tree, TreeId, TreeValue,
};
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponentBuf};
use reef_lib::jj::reef_backend::ReefBackend;
use reef_objects::git::GitHash;
use reef_objects::id::ObjectId;
use reef_objects::{EntryValue, Object, decode};

fn signature(name: &str, email: &str, millis: i64, tz_offset: i32) -> Signature {
    Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(millis),
            tz_offset,
        },
    }
}

fn change_id(seed: u8) -> ChangeId {
    ChangeId::new(vec![seed; 16])
}

fn commit(
    parents: Vec<CommitId>,
    predecessors: Vec<CommitId>,
    tree: TreeId,
    change: ChangeId,
    description: &str,
) -> Commit {
    Commit {
        parents,
        predecessors,
        root_tree: Merge::resolved(tree),
        conflict_labels: Merge::resolved(String::new()),
        change_id: change,
        description: description.to_owned(),
        author: signature("Author", "author@example.com", 1_700_000_000_123, 90),
        committer: signature(
            "Committer",
            "committer@example.com",
            1_700_000_000_456,
            -300,
        ),
        secure_sig: None,
    }
}

/// The total size of the packs in `reef_dir`.
fn pack_bytes(reef_dir: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(reef_dir.join("packs")) else {
        return 0;
    };
    for entry in entries {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|ext| ext == "pack") {
            total += entry.metadata().unwrap().len();
        }
    }
    total
}

fn tree(entries: Vec<(&str, TreeValue)>) -> Tree {
    let entries = entries
        .into_iter()
        .map(|(name, value)| (RepoPathComponentBuf::new(name).unwrap(), value))
        .collect();
    Tree::from_sorted_entries(entries)
}

fn file(content: FileId, executable: bool) -> TreeValue {
    TreeValue::File {
        id: content,
        executable,
        copy_id: CopyId::placeholder(),
    }
}

fn content(len: usize) -> Vec<u8> {
    // Deterministic pseudo-random bytes, so the chunker makes several chunks.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push(u8::try_from((state >> 33) & 0xff).unwrap());
    }
    out
}

#[test]
fn write_commit_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let reef_dir = dir.path().join("reef");
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let empty = backend.empty_tree_id().clone();
    let root_id = backend.root_commit_id().clone();

    let parent = commit(
        vec![root_id.clone()],
        vec![],
        empty.clone(),
        change_id(1),
        "parent",
    );
    let (parent_id, parent_written) =
        pollster::block_on(backend.write_commit(parent.clone(), None)).unwrap();
    assert_eq!(parent_written, parent, "milliseconds and offsets are kept");
    assert_eq!(parent_written.committer.timestamp.timestamp.0 % 1000, 456);
    assert_eq!(parent_written.author.timestamp.timestamp.0 % 1000, 123);

    let child = commit(
        vec![parent_id.clone()],
        vec![parent_id.clone()],
        empty.clone(),
        change_id(2),
        "child",
    );
    let (child_id, child_written) =
        pollster::block_on(backend.write_commit(child.clone(), None)).unwrap();
    assert_eq!(child_written, child);
    assert_eq!(
        pollster::block_on(backend.read_commit(&child_id)).unwrap(),
        child
    );

    // Writing the same commit again is one object: the pack holds one record
    // and the index one row, not a second copy.
    let object_id = ObjectId::from_bytes(child_id.as_bytes()).unwrap();
    assert!(backend.cache().stat(&object_id).unwrap().is_some());
    let before = pack_bytes(&reef_dir);
    let (again_id, _) = pollster::block_on(backend.write_commit(child.clone(), None)).unwrap();
    assert_eq!(again_id, child_id);
    assert_eq!(
        pack_bytes(&reef_dir),
        before,
        "a second write of the same commit adds no record"
    );

    // Predecessors are in the hashed bytes: two commits differing only in
    // them have different ids.
    let other_parent = commit(
        vec![root_id.clone()],
        vec![],
        empty.clone(),
        change_id(3),
        "other",
    );
    let (other_id, _) = pollster::block_on(backend.write_commit(other_parent, None)).unwrap();
    let one = commit(
        vec![parent_id.clone()],
        vec![other_id.clone()],
        empty.clone(),
        change_id(4),
        "same",
    );
    let two = commit(vec![parent_id], vec![], empty, change_id(4), "same");
    let (one_id, _) = pollster::block_on(backend.write_commit(one, None)).unwrap();
    let (two_id, _) = pollster::block_on(backend.write_commit(two, None)).unwrap();
    assert_ne!(one_id, two_id, "predecessors are in the hashed bytes");

    // Signing sets `secure_sig` over the prefix and nothing else changes.
    let signed_input = commit(
        vec![root_id],
        vec![],
        backend.empty_tree_id().clone(),
        change_id(5),
        "signed",
    );
    let sig_bytes = b"reef-test-signature".to_vec();
    let mut captured: Option<Vec<u8>> = None;
    let mut sign = |data: &[u8]| -> jj_lib::signing::SignResult<Vec<u8>> {
        captured = Some(data.to_vec());
        Ok(sig_bytes.clone())
    };
    let signer: &mut SigningFn<'_> = &mut sign;
    let (signed_id, signed_written) =
        pollster::block_on(backend.write_commit(signed_input.clone(), Some(signer))).unwrap();
    let secure_sig = signed_written.secure_sig.clone().expect("a signature");
    assert_eq!(secure_sig.data, captured.unwrap());
    assert_eq!(secure_sig.sig, sig_bytes);
    let mut expected = signed_written.clone();
    expected.secure_sig = None;
    assert_eq!(expected, signed_input, "signing changes only secure_sig");
    let read = pollster::block_on(backend.read_commit(&signed_id)).unwrap();
    assert_eq!(read.secure_sig, Some(secure_sig.clone()));
    let signed_object = ObjectId::from_bytes(signed_id.as_bytes()).unwrap();
    let encoding = backend.cache().get(&signed_object).unwrap().unwrap();
    assert!(encoding.starts_with(&secure_sig.data));
    assert_eq!(
        reef_objects::Commit::signed_prefix_len(&encoding).unwrap(),
        secure_sig.data.len()
    );
}

#[test]
fn write_tree_after_gc_reads_the_root_object() {
    let dir = tempfile::tempdir().unwrap();
    let reef_dir = dir.path().join("reef");
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let small_bytes = b"hello\n";
    let large_bytes = content(700_000);
    let small_id =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &small_bytes[..])).unwrap();
    let large_id =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &large_bytes[..])).unwrap();
    let tree_contents = tree(vec![
        ("a-small", file(small_id.clone(), false)),
        ("b-large", file(large_id.clone(), true)),
    ]);
    let tree_id = pollster::block_on(backend.write_tree(RepoPath::root(), &tree_contents)).unwrap();
    // File sizes buffer until a flush; commit them before inspecting the index directly.
    backend.cache().flush().unwrap();

    let tree_object = ObjectId::from_bytes(tree_id.as_bytes()).unwrap();
    let small_object = ObjectId::from_bytes(small_id.as_bytes()).unwrap();
    let large_object = ObjectId::from_bytes(large_id.as_bytes()).unwrap();
    assert!(backend.cache().file_size(&small_object).unwrap().is_some());
    assert!(backend.cache().file_size(&large_object).unwrap().is_some());

    // reef-pack's GC keeps a present object's `file_sizes` row: it drops a row
    // only with its object, or for a file id no marked tree named after a
    // partial walk where the object is absent. A live object missing only its
    // size row is therefore not reachable through `ObjectCache::gc` in PR 6;
    // that dropped-row state is made directly in the index, and the second
    // `write_tree` must read both root objects for their lengths.
    let connection = rusqlite::Connection::open(reef_dir.join("index.sqlite3")).unwrap();
    for id in [&small_object, &large_object] {
        let removed = connection
            .execute(
                "DELETE FROM file_sizes WHERE id = ?1",
                rusqlite::params![id.as_bytes().as_slice()],
            )
            .unwrap();
        assert_eq!(removed, 1, "one size row for {id:?}");
    }
    drop(connection);
    assert!(backend.cache().file_size(&small_object).unwrap().is_none());
    assert!(backend.cache().file_size(&large_object).unwrap().is_none());
    assert!(backend.cache().get(&small_object).unwrap().is_some());

    let written_again =
        pollster::block_on(backend.write_tree(RepoPath::root(), &tree_contents)).unwrap();
    assert_eq!(written_again, tree_id);

    let encoding = backend.cache().get(&tree_object).unwrap().unwrap();
    let Object::Tree(decoded) = decode(&encoding).unwrap() else {
        panic!("a tree object");
    };
    assert_eq!(decoded.entries.len(), 2);
    assert!(matches!(
        &decoded.entries[0].value,
        EntryValue::File { id, executable: false, size }
            if *id == small_object && *size == small_bytes.len() as u64
    ));
    assert!(matches!(
        &decoded.entries[1].value,
        EntryValue::File { id, executable: true, size }
            if *id == large_object && *size == large_bytes.len() as u64
    ));
}

#[test]
fn copy_records_are_exact_renames() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let root_id = backend.root_commit_id().clone();
    let keep =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &b"keep\n"[..])).unwrap();
    let moved =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &b"same content\n"[..]))
            .unwrap();
    let before =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &b"before\n"[..])).unwrap();
    let after =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &b"after\n"[..])).unwrap();

    let root_tree = tree(vec![
        ("a-old", file(moved.clone(), false)),
        ("edited-old", file(before, false)),
        ("keep", file(keep.clone(), false)),
    ]);
    let head_tree = tree(vec![
        ("b-new", file(moved.clone(), false)),
        ("edited-new", file(after, false)),
        ("keep", file(keep, false)),
    ]);
    let root_tree_id =
        pollster::block_on(backend.write_tree(RepoPath::root(), &root_tree)).unwrap();
    let head_tree_id =
        pollster::block_on(backend.write_tree(RepoPath::root(), &head_tree)).unwrap();
    let root_commit = commit(vec![root_id], vec![], root_tree_id, change_id(1), "root");
    let (root_commit_id, _) = pollster::block_on(backend.write_commit(root_commit, None)).unwrap();
    let head_commit = commit(
        vec![root_commit_id.clone()],
        vec![],
        head_tree_id,
        change_id(2),
        "head",
    );
    let (head_commit_id, _) = pollster::block_on(backend.write_commit(head_commit, None)).unwrap();

    let records = |paths: Option<&[RepoPathBuf]>| {
        let stream = backend
            .get_copy_records(paths, &root_commit_id, &head_commit_id)
            .unwrap();
        futures::executor::block_on_stream(stream)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let found = records(None);
    assert_eq!(
        found.len(),
        1,
        "one exact rename, none for the edit: {found:?}"
    );
    let record = &found[0];
    assert_eq!(record.target.as_internal_file_string(), "b-new");
    assert_eq!(record.source.as_internal_file_string(), "a-old");
    assert_eq!(record.source_file, moved);
    assert_eq!(record.target_commit, head_commit_id);
    assert_eq!(record.source_commit, root_commit_id);

    let only_new = [RepoPathBuf::from_internal_string("b-new").unwrap()];
    assert_eq!(records(Some(&only_new)).len(), 1);
    let other = [RepoPathBuf::from_internal_string("keep").unwrap()];
    assert_eq!(records(Some(&other)).len(), 0);
}

#[test]
fn reads_run_on_any_executor() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let bytes = content(1_048_576);
    let file_id =
        pollster::block_on(backend.write_file(RepoPath::root(), &mut &bytes[..])).unwrap();
    let target = "some/target";
    let symlink_id = pollster::block_on(backend.write_symlink(RepoPath::root(), target)).unwrap();
    let tree_contents = tree(vec![("big", file(file_id.clone(), false))]);
    let tree_id = pollster::block_on(backend.write_tree(RepoPath::root(), &tree_contents)).unwrap();
    let input_commit = commit(
        vec![backend.root_commit_id().clone()],
        vec![],
        tree_id.clone(),
        change_id(1),
        "read me",
    );
    let mut sign = |_: &[u8]| -> jj_lib::signing::SignResult<Vec<u8>> { Ok(vec![1]) };
    let signer: &mut SigningFn<'_> = &mut sign;
    let (commit_id, _) =
        pollster::block_on(backend.write_commit(input_commit.clone(), Some(signer))).unwrap();

    // The futures are created here and polled to completion by pollster on
    // another thread, with no async runtime involved.
    let file_future = backend.read_file(RepoPath::root(), &file_id);
    let tree_future = backend.read_tree(RepoPath::root(), &tree_id);
    let commit_future = backend.read_commit(&commit_id);
    let symlink_future = backend.read_symlink(RepoPath::root(), &symlink_id);
    let (read_bytes, read_tree, read_commit, read_target) = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                pollster::block_on(async move {
                    let mut reader = file_future.await.unwrap();
                    let mut read_bytes = Vec::new();
                    reader.read_to_end(&mut read_bytes).await.unwrap();
                    let read_tree = tree_future.await.unwrap();
                    let read_commit = commit_future.await.unwrap();
                    let read_target = symlink_future.await.unwrap();
                    (read_bytes, read_tree, read_commit, read_target)
                })
            })
            .join()
            .unwrap()
    });
    assert_eq!(read_bytes, bytes);
    assert_eq!(read_tree, tree_contents);
    assert_eq!(read_target, target);
    assert_eq!(read_commit.description, "read me");
    assert_eq!(read_commit.parents, input_commit.parents);
    assert_eq!(read_commit.change_id, input_commit.change_id);
    assert_eq!(read_commit.root_tree, input_commit.root_tree);
    assert_eq!(read_commit.author, input_commit.author);
    assert_eq!(read_commit.committer, input_commit.committer);
}

fn write_content(backend: &ReefBackend, bytes: &[u8]) -> FileId {
    pollster::block_on(backend.write_file(RepoPath::root(), &mut &bytes[..])).unwrap()
}

fn commit_pair(
    backend: &ReefBackend,
    root_tree: &Tree,
    head_tree: &Tree,
    seed: u8,
) -> (CommitId, CommitId) {
    let root_tree_id = pollster::block_on(backend.write_tree(RepoPath::root(), root_tree)).unwrap();
    let head_tree_id = pollster::block_on(backend.write_tree(RepoPath::root(), head_tree)).unwrap();
    let root_commit = commit(
        vec![backend.root_commit_id().clone()],
        vec![],
        root_tree_id,
        change_id(seed),
        "root",
    );
    let (root_id, _) = pollster::block_on(backend.write_commit(root_commit, None)).unwrap();
    let head_commit = commit(
        vec![root_id.clone()],
        vec![],
        head_tree_id,
        change_id(seed.wrapping_add(1)),
        "head",
    );
    let (head_id, _) = pollster::block_on(backend.write_commit(head_commit, None)).unwrap();
    (root_id, head_id)
}

fn copy_records(backend: &ReefBackend, root: &CommitId, head: &CommitId) -> Vec<CopyRecord> {
    let stream = backend.get_copy_records(None, root, head).unwrap();
    futures::executor::block_on_stream(stream)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn write_tree_does_not_store_the_empty_tree() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let id = pollster::block_on(backend.write_tree(RepoPath::root(), &Tree::default())).unwrap();
    assert_eq!(&id, backend.empty_tree_id());
    let empty = ObjectId::from_bytes(id.as_bytes()).unwrap();
    assert!(backend.cache().stat(&empty).unwrap().is_none());
    assert!(backend.cache().get(&empty).unwrap().is_none());
    assert_eq!(
        pollster::block_on(backend.read_tree(RepoPath::root(), &id)).unwrap(),
        Tree::default()
    );
}

#[test]
fn write_tree_refuses_invalid_entry_names() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let id = write_content(&backend, b"content\n");
    for bad in [".", "..", "a\0b"] {
        let name = RepoPathComponentBuf::new(bad).unwrap();
        let contents = Tree::from_sorted_entries(vec![(name, file(id.clone(), false))]);
        let error =
            pollster::block_on(backend.write_tree(RepoPath::root(), &contents)).unwrap_err();
        match error {
            BackendError::WriteObject {
                object_type: "tree",
                source,
            } => assert!(
                source.to_string().contains(&format!("{bad:?}")),
                "the message names the entry: {source}"
            ),
            other => panic!("expected WriteObject for {bad:?}, got {other:?}"),
        }
    }
}

#[test]
fn write_commit_refuses_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let root = backend.root_commit_id().clone();
    let empty = backend.empty_tree_id().clone();

    let mut labelled = commit(
        vec![root.clone()],
        vec![],
        empty.clone(),
        change_id(1),
        "label",
    );
    labelled.conflict_labels = Merge::resolved("x".to_owned());
    let error = pollster::block_on(backend.write_commit(labelled, None)).unwrap_err();
    assert!(matches!(error, BackendError::Other(_)), "{error:?}");

    let mut preset = commit(
        vec![root.clone()],
        vec![],
        empty.clone(),
        change_id(2),
        "sig",
    );
    preset.secure_sig = Some(SecureSig {
        data: vec![1],
        sig: vec![2],
    });
    let error = pollster::block_on(backend.write_commit(preset, None)).unwrap_err();
    assert!(matches!(error, BackendError::Other(_)), "{error:?}");

    let no_parents = commit(vec![], vec![], empty.clone(), change_id(3), "orphan");
    let error = pollster::block_on(backend.write_commit(no_parents, None)).unwrap_err();
    assert!(matches!(error, BackendError::Other(_)), "{error:?}");

    let mut huge = commit(vec![root], vec![], empty, change_id(4), "huge");
    huge.description = "x".repeat(reef_objects::MAX_OBJECT + 1);
    let error = pollster::block_on(backend.write_commit(huge, None)).unwrap_err();
    assert!(
        matches!(&error, BackendError::Other(message) if message.to_string().contains("16 MiB")),
        "{error:?}"
    );
}

#[test]
fn write_commit_round_trips_extreme_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let root = backend.root_commit_id().clone();
    let empty = backend.empty_tree_id().clone();
    for (index, (author_ms, author_tz, committer_ms, committer_tz)) in
        [(i64::MIN, i32::MIN, i64::MAX, i32::MAX), (-1, -1, 0, 0)]
            .into_iter()
            .enumerate()
    {
        let seed = u8::try_from(index).unwrap() + 1;
        let mut input = commit(
            vec![root.clone()],
            vec![],
            empty.clone(),
            change_id(seed),
            "extreme",
        );
        input.author.timestamp = Timestamp {
            timestamp: MillisSinceEpoch(author_ms),
            tz_offset: author_tz,
        };
        input.committer.timestamp = Timestamp {
            timestamp: MillisSinceEpoch(committer_ms),
            tz_offset: committer_tz,
        };
        let (id, written) = pollster::block_on(backend.write_commit(input.clone(), None)).unwrap();
        assert_eq!(written, input);
        assert_eq!(pollster::block_on(backend.read_commit(&id)).unwrap(), input);
    }
}

#[test]
fn copy_records_cover_file_directory_changes_and_nested_renames() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let x = write_content(&backend, b"x\n");
    let y = write_content(&backend, b"y\n");
    let z = write_content(&backend, b"z\n");
    let w = write_content(&backend, b"w\n");
    let other = write_content(&backend, b"other\n");

    // A file becomes a directory: a -> a/b.
    let subtree = tree(vec![("b", file(x.clone(), false))]);
    let subtree_id = pollster::block_on(backend.write_tree(RepoPath::root(), &subtree)).unwrap();
    let (root, head) = commit_pair(
        &backend,
        &tree(vec![("a", file(x.clone(), false))]),
        &tree(vec![("a", TreeValue::Tree(subtree_id))]),
        1,
    );
    let found = copy_records(&backend, &root, &head);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].source.as_internal_file_string(), "a");
    assert_eq!(found[0].target.as_internal_file_string(), "a/b");
    assert_eq!(found[0].source_file, x);

    // A directory becomes a file, and the first root-only source in byte
    // order wins: d/f -> g, and q takes m rather than z.
    let subtree = tree(vec![("f", file(y.clone(), false))]);
    let subtree_id = pollster::block_on(backend.write_tree(RepoPath::root(), &subtree)).unwrap();
    let (root, head) = commit_pair(
        &backend,
        &tree(vec![
            ("d", TreeValue::Tree(subtree_id)),
            ("m", file(z.clone(), false)),
            ("z", file(z.clone(), false)),
        ]),
        &tree(vec![
            ("d", file(other, false)),
            ("g", file(y.clone(), false)),
            ("q", file(z.clone(), false)),
        ]),
        3,
    );
    let found = copy_records(&backend, &root, &head);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].source.as_internal_file_string(), "d/f");
    assert_eq!(found[0].target.as_internal_file_string(), "g");
    assert_eq!(found[0].source_file, y);
    assert_eq!(found[1].source.as_internal_file_string(), "m");
    assert_eq!(found[1].target.as_internal_file_string(), "q");
    assert_eq!(found[1].source_file, z);

    // A nested directory rename: old/dir/file -> new/place/file.
    let old_leaf = tree(vec![("file", file(w.clone(), false))]);
    let old_leaf_id = pollster::block_on(backend.write_tree(RepoPath::root(), &old_leaf)).unwrap();
    let old_dir = tree(vec![("dir", TreeValue::Tree(old_leaf_id))]);
    let old_dir_id = pollster::block_on(backend.write_tree(RepoPath::root(), &old_dir)).unwrap();
    let new_leaf = tree(vec![("file", file(w, false))]);
    let new_leaf_id = pollster::block_on(backend.write_tree(RepoPath::root(), &new_leaf)).unwrap();
    let new_place = tree(vec![("place", TreeValue::Tree(new_leaf_id))]);
    let new_place_id =
        pollster::block_on(backend.write_tree(RepoPath::root(), &new_place)).unwrap();
    let (root, head) = commit_pair(
        &backend,
        &tree(vec![("old", TreeValue::Tree(old_dir_id))]),
        &tree(vec![("new", TreeValue::Tree(new_place_id))]),
        5,
    );
    let found = copy_records(&backend, &root, &head);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].source.as_internal_file_string(), "old/dir/file");
    assert_eq!(found[0].target.as_internal_file_string(), "new/place/file");
}

#[test]
fn tree_round_trips_a_20_byte_submodule_id() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let contents = tree(vec![(
        "sub",
        TreeValue::GitSubmodule(CommitId::new(vec![0xab; 20])),
    )]);
    let id = pollster::block_on(backend.write_tree(RepoPath::root(), &contents)).unwrap();
    assert_eq!(
        pollster::block_on(backend.read_tree(RepoPath::root(), &id)).unwrap(),
        contents
    );
}

#[test]
fn write_tree_refuses_an_encoding_over_16_mib() {
    let dir = tempfile::tempdir().unwrap();
    let backend = ReefBackend::init(dir.path(), None, GitHash::Sha1).unwrap();
    let id = write_content(&backend, b"x\n");
    let name = RepoPathComponentBuf::new("a".repeat(reef_objects::MAX_OBJECT)).unwrap();
    let contents = Tree::from_sorted_entries(vec![(name, file(id, false))]);
    let error = pollster::block_on(backend.write_tree(RepoPath::root(), &contents)).unwrap_err();
    assert!(
        matches!(
            &error,
            BackendError::WriteObject {
                object_type: "tree",
                source
            } if source.to_string().contains("16 MiB")
        ),
        "{error:?}"
    );
}
