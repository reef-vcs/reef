//! `export_to_dir` (R4.16): a migrated repository written out as a bare git repository, with
//! git itself as the judge of the result. Each history is made with the `git` binary,
//! migrated, and exported; its ids must be git's own.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
#![allow(clippy::too_many_lines, reason = "one scenario to a function")]

mod export_fixtures;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{GitRefName, RefName, RemoteName, WorkspaceName};
use jj_lib::repo::ReadonlyRepo;
use reef_lib::jj::Repo;
use reef_lib::jj::git_export::{
    DirExport, ExportDirError, ExportError, ExportRequest, LeftOut, NotExportable, OriginField,
    Why, export_to_dir,
};
use reef_objects::{Entry, EntryValue, Object, ObjectId, decode};
use reef_pack::MapKind;

use self::export_fixtures::*;

/// Set by no one.
static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Every bookmark's commit: the history of a repository in which nothing waits to land.
fn heads(repo: &ReadonlyRepo) -> Vec<CommitId> {
    branches(repo).into_iter().map(|(_, id)| id).collect()
}

async fn export_to(
    migrated: &Migrated,
    dir: &Path,
    originals: Option<&Path>,
) -> Result<DirExport, ExportDirError> {
    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &branches(&repo),
        originals,
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    export_to_dir(&repo, dir, &request, &mut |_| {}).await
}

async fn tag(migrated: &Migrated, name: &str, target: RefTarget) {
    let mut repo = Repo::open(&migrated.root, &settings()).await.unwrap();
    let mut tx = repo.readonly().start_transaction();
    tx.repo_mut()
        .set_local_tag_target(RefName::new(name), target);
    repo.set_head(tx.commit("a tag").await.unwrap());
}

/// An export of the bookmarks `names`, with the kept repository.
async fn export_branches(
    migrated: &Migrated,
    dir: &Path,
    names: &[&str],
) -> Result<DirExport, ExportDirError> {
    let repo = load(&migrated.root).await;
    let chosen: Vec<(String, CommitId)> = names
        .iter()
        .map(|name| ((*name).to_owned(), bookmark(&repo, name)))
        .collect();
    let originals = migrated.git();
    let request = ExportRequest {
        branches: &chosen,
        originals: Some(&originals),
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    export_to_dir(&repo, dir, &request, &mut |_| {}).await
}

/// The directories of unfinished exports in `dir`.
fn unfinished(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("reef-export-unfinished")
        })
        .collect();
    found.sort();
    found
}

async fn export(migrated: &Migrated) -> DirExport {
    let originals = migrated.git();
    export_to(migrated, &migrated.out(), Some(&originals))
        .await
        .unwrap()
}

// ---------------------------------------------------------------- judging

/// Every branch and tag of the repository at `git_dir`, with what it points to.
fn refs(git_dir: &Path) -> BTreeMap<String, String> {
    let format = "--format=%(refname) %(objectname)";
    let listed = git(
        git_dir,
        &["for-each-ref", format, "refs/heads", "refs/tags"],
    );
    listed
        .lines()
        .map(|line| {
            let (name, id) = line.split_once(' ').unwrap();
            (name.to_owned(), id.to_owned())
        })
        .collect()
}

/// Every object the refs `names` of `git_dir` reach.
fn objects(git_dir: &Path, names: &[&String]) -> BTreeSet<String> {
    let mut args = vec!["rev-list", "--objects", "--no-object-names"];
    args.extend(names.iter().map(|name| name.as_str()));
    git(git_dir, &args).lines().map(str::to_owned).collect()
}

/// What `git fsck --strict` says is wrong, without what is merely unreferenced.
fn fsck(git_dir: &Path) -> BTreeSet<String> {
    let output = git_command(git_dir)
        .args([
            "fsck",
            "--strict",
            "--full",
            "--no-dangling",
            "--no-progress",
        ])
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    String::from_utf8_lossy(&text)
        .lines()
        .filter(|line| !line.starts_with("notice:"))
        .map(str::to_owned)
        .collect()
}

/// The export holds every branch and tag of the git repository under its id, and under
/// them the same objects.
fn assert_same(source: &Path, out: &Path) {
    let expected = refs(source);
    assert_eq!(refs(out), expected);
    let names: Vec<&String> = expected.keys().collect();
    assert_eq!(objects(out, &names), objects(source, &names));
}

/// Every file of `dir` and what it holds.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(dir).unwrap().to_owned();
            let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                files.insert(relative, target.into_os_string().into_encoded_bytes());
            } else if kind.is_dir() {
                files.insert(relative, b"dir".to_vec());
                dirs.push(path);
            } else {
                files.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// No pack of `out` holds an object twice, which `git index-pack --strict` refuses.
fn assert_no_twice(out: &Path) {
    for pack in packs(out) {
        let index = pack.with_extension("idx");
        let listed = git(out, &["verify-pack", "-v", index.to_str().unwrap()]);
        let ids: Vec<&str> = listed
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|word| word.len() >= 40)
            .collect();
        let once: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(
            ids.len(),
            once.len(),
            "an object is in {} twice",
            pack.display()
        );
    }
}

fn packs(out: &Path) -> Vec<PathBuf> {
    let mut packs: Vec<PathBuf> = std::fs::read_dir(out.join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension() == Some("pack".as_ref()))
        .collect();
    packs.sort();
    packs
}

fn refused(result: Result<DirExport, ExportDirError>) -> NotExportable {
    match result {
        Err(ExportDirError::Export(ExportError::Refused { why, .. })) => why,
        other => panic!("not refused: {other:?}"),
    }
}

// ---------------------------------------------------------------- the ids

#[tokio::test]
async fn every_id_is_the_one_git_had() {
    for format in ["sha1", "sha256"] {
        let migrated = migrated(format).await;
        let export = export(&migrated).await;
        assert_same(&migrated.git(), &migrated.out());
        assert_eq!(fsck(&migrated.out()), BTreeSet::new(), "{format}");
        assert_no_twice(&migrated.out());
        assert_eq!(export.history.lfs_pointers, 1);
        assert_eq!(export.history.changed_change_ids, 0);
        assert_eq!(export.plain_tags, Vec::<String>::new());
        // Only what jj keeps its commits by: the history has no other ref.
        let [kept] = export.left_out.as_slice() else {
            panic!("{:?}", export.left_out);
        };
        assert!(matches!(kept.why, Why::KeptByJj(n) if n > 0), "{kept:?}");
        assert_eq!(kept.name, "refs/jj/keep/*");
        // v1, v2 and v3 and its target, the key's tag and blob, and the snapshot's three
        // trees and blobs not in the history.
        assert_eq!(export.tag_objects, 7);
        assert_eq!(export.unfinished, Vec::<PathBuf>::new());
        assert_eq!(unfinished(migrated.dir.path()), Vec::<PathBuf>::new());
        let listed: BTreeMap<String, String> = export
            .refs
            .iter()
            .map(|(name, id)| (name.clone(), id.to_string()))
            .collect();
        assert_eq!(listed, refs(&migrated.git()));
        assert_eq!(
            git(&migrated.out(), &["symbolic-ref", "HEAD"]),
            "refs/heads/main"
        );
        // Plain git takes it from here.
        let clone = migrated.dir.path().join("clone");
        let from = migrated.out();
        git(
            migrated.dir.path(),
            &[
                "clone",
                "-q",
                from.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        assert_eq!(
            git(&clone, &["rev-parse", "HEAD"]),
            git(&migrated.git(), &["rev-parse", "refs/heads/main"])
        );
    }
}

#[tokio::test]
async fn a_machine_without_the_git_repository_gives_the_same_ids() {
    let migrated = migrated("sha1").await;
    let mut expected = refs(&migrated.git());
    // What only that repository holds: whether a tag was annotated, and tags of no commit.
    for (tag, commit) in [("v1", "v1^{}"), ("v2", "v2^{}"), ("v3", "v3^{}")] {
        let commit = git(&migrated.git(), &["rev-parse", commit]);
        expected.insert(format!("refs/tags/{tag}"), commit);
    }
    expected.remove("refs/tags/key");
    expected.remove("refs/tags/snapshot");
    // The pairs the migration recorded are this machine's alone.
    let index = migrated.root.join(".jj/repo/store/reef/index.sqlite3");
    let connection = rusqlite::Connection::open(index).unwrap();
    connection
        .execute_batch("DELETE FROM git_map; DELETE FROM git_exports;")
        .unwrap();
    drop(connection);

    let export = export_to(&migrated, &migrated.out(), None).await.unwrap();
    assert_eq!(refs(&migrated.out()), expected);
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
    assert_eq!(export.plain_tags, ["light", "v1", "v2", "v3"]);
    // Nothing here pairs a commit with a git id.
    let repo = load(&migrated.root).await;
    let main = git(&migrated.git(), &["rev-parse", "refs/heads/main"]);
    let main = gix::ObjectId::from_hex(main.as_bytes()).unwrap();
    let paired = backend(&repo)
        .cache()
        .git_map()
        .to_reef(MapKind::Commit, main.as_bytes());
    assert_eq!(paired.unwrap(), None);
}

#[tokio::test]
async fn old_trees_come_from_the_git_repository_that_has_them() {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        history(&source, format);
        let brought = odd_trees(&source);
        let migrated = migrate_git(dir).await;

        let without = export_to(&migrated, &migrated.out(), None).await;
        let NotExportable::TreeDiffers { git_id, paths } = refused(without) else {
            panic!("another refusal");
        };
        assert_eq!(git_id.to_string(), brought);
        assert!(paths.contains(&"unsorted".to_owned()), "{paths:?}");
        assert!(!migrated.out().exists());

        export(&migrated).await;
        assert_same(&migrated.git(), &migrated.out());
        // git's own complaints about those trees, and no other.
        let said = fsck(&migrated.out());
        let source_said = fsck(&migrated.git());
        assert!(!said.is_empty() && said.is_subset(&source_said), "{said:?}");

        // A commit of Reef's own on them is written from its content, trees and all.
        let repo = load(&migrated.root).await;
        let main = bookmark(&repo, "main");
        migrated.commit(&main, "new", b"new\n", "main").await;
        let next = migrated.dir.path().join("next.git");
        let originals = migrated.git();
        export_to(&migrated, &next, Some(&originals)).await.unwrap();
        let tree = git(&next, &["ls-tree", "-r", "-t", "main"]);
        assert!(tree.contains("unsorted/a"), "{tree}");
        let listed = git(&next, &["cat-file", "-p", "main:unsorted"]);
        let names: Vec<&str> = listed
            .lines()
            .filter_map(|line| line.split('\t').nth(1))
            .collect();
        assert_eq!(names, ["a", "z"]);
        let said = fsck(&next);
        assert!(
            !said.iter().any(|line| line.contains("missing")),
            "{said:?}"
        );
    }
}

#[tokio::test]
async fn many_merges_and_versions_are_written_as_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "--initial-branch=main"]);
    write(&source, "a.txt", text(400, 0));
    commit_all(&source, "first");
    // Each merge brings a branch from well before it.
    for n in 1..60 {
        let from = format!("main~{}", (n % 7).min(n - 1));
        git(&source, &["checkout", "-qb", "topic", &from]);
        write(&source, &format!("topic-{}.txt", n % 5), text(100, n));
        commit_all(&source, "topic");
        git(&source, &["checkout", "-q", "main"]);
        write(&source, "a.txt", text(400, n));
        commit_all(&source, "main");
        git(
            &source,
            &[
                "merge", "-q", "--no-ff", "-X", "theirs", "-m", "merge", "topic",
            ],
        );
        git(&source, &["branch", "-qD", "topic"]);
    }
    let migrated = migrate_git(dir).await;
    let export = export(&migrated).await;
    assert_same(&migrated.git(), &migrated.out());
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
    let count = git(&migrated.git(), &["rev-list", "--count", "main"]);
    assert_eq!(export.history.commits.to_string(), count);

    let index = packs(&migrated.out())[0].with_extension("idx");
    let listed = git(
        &migrated.out(),
        &["verify-pack", "-v", index.to_str().unwrap()],
    );
    let depths: Vec<u32> = listed
        .lines()
        .filter(|line| line.starts_with("chain length = "))
        .map(|line| line[15..line.find(':').unwrap()].parse().unwrap())
        .collect();
    assert!(depths.len() > 10, "{depths:?}");
    assert!(depths.iter().all(|depth| *depth <= 50), "{depths:?}");
}

/// Sixty versions of one file: one chain would be 59 long.
#[tokio::test]
async fn a_chain_of_deltas_stops_at_git_s_depth() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "--initial-branch=main"]);
    for n in 0..60 {
        write(&source, "a.txt", text(400, n));
        commit_all(&source, "a version");
    }
    let migrated = migrate_git(dir).await;
    export(&migrated).await;
    assert_same(&migrated.git(), &migrated.out());
    let index = packs(&migrated.out())[0].with_extension("idx");
    let listed = git(
        &migrated.out(),
        &["verify-pack", "-v", index.to_str().unwrap()],
    );
    let deepest = listed
        .lines()
        .filter_map(|line| line.strip_prefix("chain length = "))
        .map(|line| line.split(':').next().unwrap().parse::<u32>().unwrap())
        .max();
    assert_eq!(deepest, Some(50));
}

/// A file too large to keep in memory as a base is streamed, in and back.
#[tokio::test]
async fn a_large_file_is_written_whole() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "--initial-branch=main"]);
    let mut large: Vec<u8> = (0..(17u32 << 18)).flat_map(u32::to_le_bytes).collect();
    write(&source, "large", &large);
    commit_all(&source, "first");
    large[9] ^= 1;
    write(&source, "large", &large);
    commit_all(&source, "second");
    let migrated = migrate_git(dir).await;
    export(&migrated).await;
    assert_same(&migrated.git(), &migrated.out());
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
}

// ---------------------------------------------------------------- the target

/// An export makes its target and writes into nothing that is there, an earlier export or
/// an empty directory included: a host or a clone is brought up to date with `git push`.
#[tokio::test]
async fn a_target_that_exists_is_refused() {
    let migrated = migrated("sha1").await;
    let dir = migrated.dir.path();
    export(&migrated).await;
    let full = dir.join("full");
    write(&full, "mine", "mine\n");
    let file = dir.join("file");
    std::fs::write(&file, "mine\n").unwrap();
    // One only its owner may read, as somebody makes it for a private history.
    let empty = dir.join("empty");
    std::fs::create_dir(&empty).unwrap();
    std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.join("link");
    symlink(&empty, &link).unwrap();
    let dangling = dir.join("dangling");
    symlink(dir.join("nowhere"), &dangling).unwrap();

    let before = snapshot(dir);
    let there = "something is there already, and not even an empty directory is replaced";
    for (path, reason) in [
        (migrated.out(), there),
        (full, there),
        (empty.clone(), there),
        (file, there),
        (link.clone(), there),
        (dir.join("link/"), there),
        (dir.join("link/."), there),
        (dangling, there),
        // With the slash, `mkdir` would make what the link names.
        (dir.join("dangling/"), there),
        (empty.join(".."), "name the directory itself"),
    ] {
        let result = export_to(&migrated, &path, None).await;
        let error = result.expect_err(reason);
        assert!(
            matches!(&error, ExportDirError::Occupied { why, .. } if why == reason),
            "{}: {error:?}",
            path.display()
        );
        assert!(
            error
                .to_string()
                .contains("name a path that is not there yet"),
            "{error}"
        );
    }
    let changed: Vec<PathBuf> = snapshot(dir)
        .into_iter()
        .filter(|(path, contents)| before.get(path) != Some(contents))
        .map(|(path, _)| path)
        .filter(|path| !path.starts_with("repo"))
        .collect();
    assert_eq!(changed, Vec::<PathBuf>::new());
    let mode = std::fs::metadata(&empty).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert_eq!(unfinished(dir), Vec::<PathBuf>::new());
}

/// The remembered ids only save time, so an export that cannot write them goes on: somebody
/// who wants to leave must not be kept by a locked index.
#[tokio::test]
async fn an_export_goes_on_when_its_ids_cannot_be_saved() {
    let migrated = migrated("sha1").await;
    let free = export(&migrated).await;
    let index = migrated.root.join(".jj/repo/store/reef/index.sqlite3");
    let connection = rusqlite::Connection::open(index).unwrap();
    connection.execute_batch("DELETE FROM git_exports").unwrap();

    let repo = load(&migrated.root).await;
    let timeout = std::time::Duration::from_millis(50);
    backend(&repo).cache().set_busy_timeout(timeout).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    let originals = migrated.git();
    let request = ExportRequest {
        branches: &branches(&repo),
        originals: Some(&originals),
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    let locked = migrated.dir.path().join("locked.git");
    let made = export_to_dir(&repo, &locked, &request, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(made.refs, free.refs);
    assert_same(&migrated.git(), &locked);
    connection.execute_batch("ROLLBACK").unwrap();
    let saved: u32 = connection
        .query_row("SELECT count(*) FROM git_exports", [], |row| row.get(0))
        .unwrap();
    assert_eq!(saved, 0);
}

/// A refused export leaves nothing behind, so `HEAD` is the branch of the one that is made.
#[tokio::test]
async fn a_refused_export_leaves_nothing() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (tree, ..) = fields(&repo, &main);
    let mut bad = peer(reef_id(main.as_bytes()), tree, 7, b"");
    bad.author.name = "a\nb";
    migrated.add(&bad, "bad").await;

    let before = snapshot(migrated.dir.path());
    let result = export_branches(&migrated, &migrated.out(), &["bad"]).await;
    assert!(matches!(refused(result), NotExportable::Person { .. }));
    assert!(!migrated.out().exists());
    assert_eq!(unfinished(migrated.dir.path()), Vec::<PathBuf>::new());
    let after = snapshot(migrated.dir.path());
    let new: Vec<&PathBuf> = after
        .keys()
        .filter(|path| !before.contains_key(*path) && !path.starts_with("repo"))
        .collect();
    assert_eq!(new, Vec::<&PathBuf>::new());

    export_branches(&migrated, &migrated.out(), &["main"])
        .await
        .unwrap();
    assert_eq!(
        git(&migrated.out(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
}

/// Several at once: one rename gives the target, and the others are refused and remove what
/// they wrote.
#[tokio::test(flavor = "multi_thread")]
async fn exports_to_one_target_at_once_leave_one_whole_repository() {
    let migrated = Arc::new(migrated("sha1").await);
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let migrated = Arc::clone(&migrated);
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let originals = migrated.git();
                runtime.block_on(export_to(&migrated, &migrated.out(), Some(&originals)))
            })
        })
        .collect();
    let results: Vec<_> = runs.into_iter().map(|run| run.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for result in results.iter().filter(|result| result.is_err()) {
        assert!(
            matches!(result, Err(ExportDirError::Occupied { .. })),
            "{result:?}"
        );
    }
    assert_same(&migrated.git(), &migrated.out());
    assert_eq!(unfinished(migrated.dir.path()), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_full_disk_leaves_nothing() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &branches(&repo),
        originals: None,
        min_free_bytes: u64::MAX,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    let result = export_to_dir(&repo, &migrated.out(), &request, &mut |_| {}).await;
    assert!(
        matches!(
            result,
            Err(ExportDirError::LowDiskSpace {
                floor: u64::MAX,
                ..
            })
        ),
        "{result:?}"
    );
    assert!(!migrated.out().exists());
    assert_eq!(unfinished(migrated.dir.path()), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn names_git_cannot_hold_are_refused() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    for (names, expected) in [
        (vec!["a..b"], "RefName"),
        (vec!["a", "a/b"], "RefClash"),
        (vec![], "NoCommit"),
    ] {
        let named: Vec<(String, CommitId)> = names
            .iter()
            .map(|name| ((*name).to_owned(), main.clone()))
            .collect();
        let request = ExportRequest {
            branches: &named,
            originals: None,
            min_free_bytes: 0,
            history: &heads(&repo),
            cancel: &NOT_CANCELLED,
        };
        let out = migrated.dir.path().join(expected);
        let result = export_to_dir(&repo, &out, &request, &mut |_| {}).await;
        let error = result.expect_err(expected);
        assert!(format!("{error:?}").starts_with(expected), "{error:?}");
        assert!(!out.exists(), "{expected}");
    }
}

// ---------------------------------------------------------------- what is left out

#[tokio::test]
async fn every_ref_the_export_lacks_is_named() {
    let migrated = migrated("sha1").await;
    let git_dir = migrated.git();
    let head = git(&git_dir, &["rev-parse", "main"]);
    git(&git_dir, &["update-ref", "refs/heads/gone", &head]);
    git(&git_dir, &["update-ref", "refs/notes/commits", &head]);
    git(&git_dir, &["update-ref", "refs/stash", &head]);
    git(&git_dir, &["update-ref", "refs/remotes/origin/main", &head]);
    // Made in the git repository after the migration.
    git(&git_dir, &["update-ref", "refs/tags/later", &head]);
    git(
        &git_dir,
        &["symbolic-ref", "refs/tags/alias", "refs/tags/snapshot"],
    );
    // A name that is not UTF-8, which only `packed-refs` can hold on every file system.
    let packed = git_dir.join("packed-refs");
    let mut text = std::fs::read(&packed)
        .unwrap_or_else(|_| b"# pack-refs with: peeled fully-peeled \n".to_vec());
    text.extend_from_slice(format!("{head} refs/tags/z").as_bytes());
    text.extend_from_slice(b"\xff\n");
    std::fs::write(&packed, text).unwrap();
    let repo = load(&migrated.root).await;
    let nothing = bookmark(&repo, "nothing");
    let main = bookmark(&repo, "main");
    let conflicted = RefTarget::from_legacy_form([nothing.clone()], [main, nothing]);
    tag(&migrated, "torn", conflicted).await;
    // A branch made in the repository after the migration, which git never had.
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    migrated.commit(&main, "new", b"new\n", "since").await;

    let made = export_branches(&migrated, &migrated.out(), &["nothing"])
        .await
        .unwrap();
    let named: BTreeMap<&str, Why> = made
        .left_out
        .iter()
        .map(|left| (left.name.as_str(), left.why))
        .collect();
    assert_eq!(named.len(), made.left_out.len(), "a ref is named twice");
    for (name, why) in [
        ("refs/heads/main", Why::NotAsked),
        ("refs/heads/topic-0", Why::NotAsked),
        ("refs/heads/since", Why::NotInOriginals),
        ("refs/heads/gone", Why::NotAsked),
        ("refs/notes/commits", Why::NotBranchOrTag),
        ("refs/stash", Why::NotBranchOrTag),
        ("refs/remotes/origin/main", Why::NotBranchOrTag),
        ("refs/tags/v1", Why::OutsideHistory),
        ("refs/tags/light", Why::OutsideHistory),
        ("refs/tags/torn", Why::Conflicted),
        ("refs/tags/later", Why::NoTag),
        ("refs/tags/alias", Why::Symbolic),
        ("refs/tags/z\u{fffd}", Why::NotUtf8),
    ] {
        assert_eq!(named.get(name), Some(&why), "{name}");
    }
    // Every ref git has is in the export or on the list.
    let listed = git(&git_dir, &["for-each-ref", "--format=%(refname)"]);
    let have = refs(&migrated.out());
    let silent: Vec<&str> = listed
        .lines()
        .filter(|name| !name.starts_with("refs/jj/keep/") && !name.contains('\u{fffd}'))
        .filter(|name| !have.contains_key(*name) && !named.contains_key(name))
        .collect();
    assert_eq!(silent, Vec::<&str>::new());
    // The tags of no commit are only there, so they go.
    let written: Vec<&str> = made.refs.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        written,
        ["refs/heads/nothing", "refs/tags/key", "refs/tags/snapshot"]
    );
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());

    // Without the originals nothing says which branches they have.
    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &[("nothing".to_owned(), bookmark(&repo, "nothing"))],
        originals: None,
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    let bare = migrated.dir.path().join("alone.git");
    let made = export_to_dir(&repo, &bare, &request, &mut |_| {})
        .await
        .unwrap();
    let since = LeftOut {
        name: "refs/heads/since".to_owned(),
        why: Why::NotAsked,
    };
    assert!(made.left_out.contains(&since), "{:?}", made.left_out);
}

/// One of each kind of ref a view can hold, and the conflicted one of each, exported with
/// and without the originals, and the whole of what is left out.
#[tokio::test]
async fn each_kind_of_ref_the_repository_holds_is_named_or_exported() {
    let migrated = migrated("sha1").await;
    let git_dir = migrated.git();
    // The originals know one of the remote's branches too, and one of its tags, under the
    // name jj gives a remote's tag in git.
    git(
        &git_dir,
        &["update-ref", "refs/remotes/origin/feature", "main"],
    );
    git(
        &git_dir,
        &["update-ref", "refs/jj/remote-tags/origin/far", "main"],
    );
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let nothing = bookmark(&repo, "nothing");
    // A commit of Reef's own, off `main`, on a branch git never had.
    let side = migrated.commit(&main, "new", b"new\n", "side").await;

    let mut repo = Repo::open(&migrated.root, &settings()).await.unwrap();
    let mut tx = repo.readonly().start_transaction();
    let view = tx.repo_mut();
    let plain = RefTarget::normal(side.clone());
    let torn = RefTarget::from_legacy_form([nothing.clone()], [main.clone(), side.clone()]);
    // Local branches: one more with a name git does not take, and a conflicted one.
    view.set_local_bookmark_target(RefName::new("sp ace"), plain.clone());
    view.set_local_bookmark_target(RefName::new("torn"), torn.clone());
    // Local tags: one off every branch asked for, and a conflicted one.
    view.set_local_tag_target(RefName::new("outside"), plain.clone());
    view.set_local_tag_target(RefName::new("torn-tag"), torn.clone());
    // A remote's branches and tags, and those of jj's own `git` remote.
    let remote = |target: &RefTarget| RemoteRef {
        target: target.clone(),
        state: RemoteRefState::New,
    };
    for name in ["origin", "git"] {
        let from = RemoteName::new(name);
        let at = |name: &'static str| RefName::new(name).to_remote_symbol(from);
        view.set_remote_bookmark(at("feature"), remote(&plain));
        view.set_remote_bookmark(at("split"), remote(&torn));
        view.set_remote_tag(at("far"), remote(&plain));
        view.set_remote_tag(at("far-split"), remote(&torn));
        // A tag of a branch's name, and of the two only the tag is conflicted.
        view.set_remote_tag(at("feature"), remote(&torn));
    }
    // What jj notes of a git repository beside it.
    view.set_git_ref_target(GitRefName::new("refs/heads/noted"), plain.clone());
    view.set_git_ref_target(GitRefName::new("refs/tags/noted"), torn);
    view.set_git_head_target(WorkspaceName::DEFAULT, plain);
    repo.set_head(tx.commit("one of each").await.unwrap());
    drop(repo);

    let own = [
        ("refs/heads/nothing", Why::NotAsked),
        ("refs/heads/side", Why::NotAsked),
        ("refs/heads/sp ace", Why::NotAsked),
        ("refs/heads/topic-0", Why::NotAsked),
        ("refs/heads/topic-1", Why::NotAsked),
        ("refs/heads/topic-2", Why::NotAsked),
        ("refs/heads/topic-3", Why::NotAsked),
        ("refs/heads/torn", Why::Conflicted),
        ("refs/jj/remote-tags/origin/far", Why::NotBranchOrTag),
        ("refs/jj/remote-tags/origin/far-split", Why::Conflicted),
        ("refs/jj/remote-tags/origin/feature", Why::Conflicted),
        ("refs/remotes/origin/feature", Why::NotBranchOrTag),
        ("refs/remotes/origin/split", Why::Conflicted),
        ("refs/tags/outside", Why::OutsideHistory),
        ("refs/tags/torn-tag", Why::Conflicted),
    ];
    let listed = |made: &DirExport| {
        made.left_out
            .iter()
            .map(|left| (left.name.clone(), left.why))
            .collect::<Vec<_>>()
    };
    let expected = |changed: &[(&str, Why)]| {
        let mut all: BTreeMap<String, Why> = own
            .iter()
            .map(|(name, why)| ((*name).to_owned(), *why))
            .collect();
        all.extend(changed.iter().map(|(name, why)| ((*name).to_owned(), *why)));
        all.into_iter().collect::<Vec<_>>()
    };

    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &[("main".to_owned(), bookmark(&repo, "main"))],
        originals: None,
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    let alone = export_to_dir(
        &repo,
        &migrated.dir.path().join("alone.git"),
        &request,
        &mut |_| {},
    )
    .await
    .unwrap();
    assert_eq!(listed(&alone), expected(&[]));

    let made = export_branches(&migrated, &migrated.out(), &["main"])
        .await
        .unwrap();
    let kept = git(&git_dir, &["for-each-ref", "refs/jj/keep"])
        .lines()
        .count() as u64;
    assert_eq!(
        listed(&made),
        expected(&[
            ("refs/heads/side", Why::NotInOriginals),
            ("refs/heads/sp ace", Why::NotInOriginals),
            ("refs/jj/keep/*", Why::KeptByJj(kept)),
        ])
    );
}

#[tokio::test]
async fn a_tag_of_a_file_that_is_gone_is_named() {
    let migrated = migrated("sha1").await;
    let key = git(&migrated.git(), &["rev-parse", "key^{}"]);
    // The snapshot's tree holds the key too.
    let path = format!("objects/{}/{}", &key[..2], &key[2..]);
    std::fs::remove_file(migrated.git().join(path)).unwrap();
    let export = export(&migrated).await;
    let unreadable: Vec<&str> = export
        .left_out
        .iter()
        .filter(|left| left.why == Why::Unreadable)
        .map(|left| left.name.as_str())
        .collect();
    assert_eq!(unreadable, ["refs/tags/key", "refs/tags/snapshot"]);
    assert!(!refs(&migrated.out()).contains_key("refs/tags/key"));
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
}

/// The kept repository proves a tag plain by holding it as a plain one, and by nothing else.
#[tokio::test]
async fn a_tag_nothing_proves_plain_is_named() {
    let migrated = migrated("sha1").await;
    let git_dir = migrated.git();
    // The annotated tag is gone from the kept repository; another was moved since.
    git(&git_dir, &["update-ref", "-d", "refs/tags/v1"]);
    let repo = load(&migrated.root).await;
    let nothing = bookmark(&repo, "nothing");
    tag(&migrated, "v2", RefTarget::normal(nothing)).await;
    let export = export(&migrated).await;
    assert_eq!(export.plain_tags, ["v1", "v2"]);
    let out = refs(&migrated.out());
    assert_eq!(
        out["refs/tags/v2"],
        git(&git_dir, &["rev-parse", "nothing"])
    );
    assert_eq!(git(&migrated.out(), &["cat-file", "-t", "v1"]), "commit");
}

/// A tree that names one subtree many times over is walked once for it, not once a path.
#[tokio::test]
async fn a_tagged_tree_is_walked_once_for_each_object() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "--initial-branch=main"]);
    write(&source, "a.txt", "a\n");
    commit_all(&source, "first");
    let mut below = object(&source, "blob", b"only under the tag\n");
    let mut mode = "100644";
    // Four levels, ten names for the one thing each holds: 11,111 paths, 5 objects.
    for _ in 0..4 {
        let names: Vec<String> = (0..10).map(|n| format!("n{n}")).collect();
        let entries: Vec<(&str, &str, &str)> = names
            .iter()
            .map(|name| (mode, name.as_str(), below.as_str()))
            .collect();
        below = raw_tree(&source, &entries);
        mode = "40000";
    }
    git(&source, &["update-ref", "refs/tags/wide", &below]);
    let migrated = migrate_git(dir).await;
    let export = export(&migrated).await;
    assert_eq!(export.tag_objects, 5);
    assert_same(&migrated.git(), &migrated.out());
}

/// git answers for the empty tree whether or not it holds it, and `git fsck` does not.
#[tokio::test]
async fn an_empty_tree_only_a_tag_reaches_is_written() {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        std::fs::create_dir_all(&source).unwrap();
        let init = format!("--object-format={format}");
        git(&source, &["init", "-q", "--initial-branch=main", &init]);
        write(&source, "a.txt", "a\n");
        commit_all(&source, "first");
        let empty = raw_tree(&source, &[]);
        let holder = raw_tree(&source, &[("40000", "nothing", &empty)]);
        git(&source, &["update-ref", "refs/tags/holder", &holder]);
        let migrated = migrate_git(dir).await;
        export(&migrated).await;
        assert_eq!(fsck(&migrated.out()), BTreeSet::new(), "{format}");
    }
}

/// A file and a directory whose ids a parent names as submodules, which hold neither.
#[tokio::test]
async fn what_a_parent_names_as_a_submodule_is_written() {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        history(&source, format);
        behind_submodules(&source);
        let migrated = migrate_git(dir).await;
        export(&migrated).await;
        assert_same(&migrated.git(), &migrated.out());
        assert_eq!(fsck(&migrated.out()), BTreeSet::new(), "{format}");
    }
}

// ---------------------------------------------------------------- a run that is killed

#[tokio::test]
#[ignore = "the child of a_killed_run_leaves_the_target_as_it_was"]
async fn child_export() {
    let Some(root) = std::env::var_os("REEF_EXPORT_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let repo = load(&root).await;
    let originals = root.join(".git");
    let request = ExportRequest {
        branches: &branches(&repo),
        originals: Some(&originals),
        min_free_bytes: 0,
        history: &heads(&repo),
        cancel: &NOT_CANCELLED,
    };
    let out = root.parent().unwrap().join("out.git");
    let result = export_to_dir(&repo, &out, &request, &mut |_| {}).await;
    if std::env::var_os("REEF_EXPORT_FAIL").is_none() {
        result.unwrap();
        return;
    }
    let error = result.expect_err("the write did not fail");
    println!("FAILED {error:?}: {error}");
}

const POINTS: [&str; 7] = [
    "Made",
    "Writing",
    "PackSynced",
    "Written",
    "ReadBack",
    "Claimed",
    "Published",
];

fn kill_at(root: &Path, point: &str) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_export", "--ignored", "--nocapture"])
        .env("REEF_EXPORT_ROOT", root)
        .env("REEF_EXPORT_ABORT", point)
        .output()
        .unwrap();
    assert!(
        std::os::unix::process::ExitStatusExt::signal(&child.status).is_some(),
        "{point}: the child was not killed: {}",
        String::from_utf8_lossy(&child.stdout)
    );
}

#[tokio::test]
async fn a_killed_run_leaves_the_target_as_it_was() {
    let migrated = migrated("sha1").await;
    let dir = migrated.dir.path();
    let out = migrated.out();
    for point in POINTS {
        kill_at(&migrated.root, point);
        let left = unfinished(dir);
        assert_eq!(left.len(), 1, "{point}");
        match point {
            "Published" => {
                assert_same(&migrated.git(), &out);
                assert_eq!(fsck(&out), BTreeSet::new());
            }
            // Between the two steps of the last: an empty directory, which the next run
            // to it refuses.
            "Claimed" => {
                assert_eq!(snapshot(&out), BTreeMap::new());
                let again = export_to(&migrated, &out, None).await;
                assert!(
                    matches!(again, Err(ExportDirError::Occupied { .. })),
                    "{again:?}"
                );
            }
            _ => assert!(!out.exists(), "{point}"),
        }
        // The next export beside it names what was left and leaves it.
        let before = snapshot(&left[0]);
        let next = dir.join("next.git");
        let export = export_to(&migrated, &next, None).await.unwrap();
        assert_eq!(export.unfinished, left, "{point}");
        assert_eq!(snapshot(&left[0]), before, "{point}");
        std::fs::remove_dir_all(&left[0]).unwrap();
        std::fs::remove_dir_all(&next).unwrap();
        let _ = std::fs::remove_dir_all(&out);
    }
}

/// A write that fails, part way or as the pack is completed, is told by its file and what to
/// do, and leaves nothing behind.
#[tokio::test]
async fn a_write_that_fails_leaves_nothing_and_names_the_file() {
    let migrated = migrated("sha1").await;
    for point in ["Writing", "Finishing"] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_export", "--ignored", "--nocapture"])
            .env("REEF_EXPORT_ROOT", &migrated.root)
            .env("REEF_EXPORT_FAIL", point)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success(), "{point}: {said}");
        assert!(said.contains("FAILED NoSpace"), "{point}: {said}");
        assert!(said.contains("objects/pack/tmp_pack"), "{point}: {said}");
        assert!(said.contains("make room"), "{point}: {said}");
        assert!(!migrated.out().exists(), "{point}");
        assert_eq!(unfinished(migrated.dir.path()), Vec::<PathBuf>::new());
    }
}

/// An export removes only what it made: what is named like an unfinished one may be another
/// machine's, running, or a copy somebody keeps.
#[tokio::test]
async fn what_looks_like_an_unfinished_export_is_named_and_left() {
    let migrated = migrated("sha1").await;
    let dir = migrated.dir.path();
    // A run's own, left by a kill.
    kill_at(&migrated.root, "Written");
    let ended = unfinished(dir).pop().unwrap();
    let mut name = ended.clone().into_os_string();
    name.push(" copy");
    let copy = PathBuf::from(name);
    write(&copy, "repository/my-notes", "mine\n");
    let note = std::fs::read(ended.join("reef-export-unfinished")).unwrap();
    std::fs::write(copy.join("reef-export-unfinished"), note).unwrap();
    let aside = dir.join("aside");
    write(&aside, "repository/mine", "mine\n");
    let link = dir.join("reef-export-unfinished-link");
    symlink(&aside, &link).unwrap();

    let kept = [snapshot(&ended), snapshot(&copy), snapshot(&aside)];
    let export = export_to(&migrated, &migrated.out(), None).await.unwrap();
    let mut expected = vec![ended.clone(), copy.clone(), link.clone()];
    expected.sort();
    assert_eq!(export.unfinished, expected);
    assert_eq!([snapshot(&ended), snapshot(&copy), snapshot(&aside)], kept);
    assert_eq!(std::fs::read_link(&link).unwrap(), aside);
}

// ---------------------------------------------------------------- lies

#[tokio::test]
async fn a_commit_that_lies_does_not_leave() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (tree, origin, parent) = fields(&repo, &main);
    let nothing = bookmark(&repo, "nothing");
    let (other_tree, ..) = fields(&repo, &nothing);
    drop(repo);
    let originals = migrated.git();
    let export = async |name: &str, with: Option<&Path>| {
        let out = migrated.dir.path().join(name);
        let repo = load(&migrated.root).await;
        let request = ExportRequest {
            branches: &[(name.to_owned(), bookmark(&repo, name))],
            originals: with,
            min_free_bytes: 0,
            history: &heads(&repo),
            cancel: &NOT_CANCELLED,
        };
        let result = export_to_dir(&repo, &out, &request, &mut |_| {}).await;
        assert!(!out.exists(), "{name}");
        refused(result)
    };

    // A public commit's origin on other content.
    let mut lie = peer(parent, other_tree, 1, &origin);
    lie.description = "caf\u{fffd}\n";
    let lie = migrated.add(&lie, "lie").await;
    for with in [None, Some(originals.as_path())] {
        let why = export("lie", with).await;
        assert!(matches!(why, NotExportable::TreeDiffers { .. }), "{why:?}");
    }

    // An honest child on that lying parent.
    let lying = reef_id(lie.as_bytes());
    let child = peer(lying, tree, 2, b"");
    migrated.add(&child, "child").await;
    let why = export("child", Some(&originals)).await;
    assert!(matches!(why, NotExportable::TreeDiffers { .. }), "{why:?}");

    // A copy of a conflict under the conflict's id.
    let git_tree = git(&originals, &["rev-parse", "main^{tree}"]);
    let parent_git = git(&originals, &["rev-parse", "main^"]);
    let headers = format!("jj:trees {git_tree} {git_tree} {git_tree}\n");
    let flat = commit_body(&git_tree, &[&parent_git], &headers, "signed\n");
    let flat = peer(parent, tree, 3, &flat);
    migrated.add(&flat, "flat").await;
    let why = export("flat", Some(&originals)).await;
    let conflict = OriginField::Conflict;
    assert!(
        matches!(why, NotExportable::OriginDiffers { field, .. } if field == conflict),
        "{why:?}"
    );

    // A name that would write a git header of its own.
    let mut inject = peer(parent, tree, 4, b"");
    inject.author.name = "A\nparent 1111111111111111111111111111111111111111";
    migrated.add(&inject, "inject").await;
    let why = export("inject", Some(&originals)).await;
    assert!(matches!(why, NotExportable::Person { .. }), "{why:?}");
}

/// An object the repository does not hold is an error that names it, and no repository is
/// left with a hole.
#[tokio::test]
async fn a_missing_object_is_named_and_nothing_is_made() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (tree, ..) = fields(&repo, &main);
    let bytes = backend(&repo).cache().get(&tree).unwrap().unwrap();
    let Ok(Object::Tree(mut tree)) = decode(&bytes) else {
        panic!("not a tree");
    };
    let gone = ObjectId::from_bytes(&[7; 32]).unwrap();
    tree.entries.push(Entry {
        name: "zz-lost.txt",
        value: EntryValue::File {
            id: gone,
            executable: false,
            size: 2,
        },
        git_mode: None,
    });
    tree.entries.sort_by_key(|entry| entry.name);
    let mut encoding = Vec::new();
    Object::Tree(tree).encode(&mut encoding);
    let tree = backend(&repo)
        .cache()
        .insert_local(&encoding, false)
        .unwrap();
    backend(&repo).cache().flush().unwrap();
    let parent = reef_id(main.as_bytes());
    migrated.add(&peer(parent, tree, 7, b""), "hole").await;

    let error = export_branches(&migrated, &migrated.out(), &["hole"])
        .await
        .unwrap_err();
    let mut said = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(next) = source {
        said = format!("{said}: {next}");
        source = next.source();
    }
    assert!(said.contains(&gone.hex()), "{said}");
    assert!(!migrated.out().exists());
}
