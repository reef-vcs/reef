//! `export_to_dir` (R4.16): a migrated repository written out as a bare git repository, with
//! git itself as the judge of the result. Each history is made with the `git` binary,
//! migrated, and exported; its ids must be git's own.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
#![allow(clippy::too_many_lines, reason = "one scenario to a function")]

mod export_fixtures;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use reef_lib::jj::Repo;
use reef_lib::jj::git_export::{
    DirExport, ExportDirError, ExportError, ExportRequest, NotExportable, OriginField,
    export_to_dir,
};
use reef_pack::MapKind;

use self::export_fixtures::*;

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
    };
    export_to_dir(&repo, dir, &request).await
}

async fn tag(migrated: &Migrated, name: &str, target: RefTarget) {
    let mut repo = Repo::open(&migrated.root, &settings()).await.unwrap();
    let mut tx = repo.readonly().start_transaction();
    tx.repo_mut()
        .set_local_tag_target(RefName::new(name), target);
    repo.set_head(tx.commit("a tag").await.unwrap());
}

impl Migrated {
    /// An export of the bookmarks `names` alone.
    async fn export_to_branches(&self, names: &[&str]) -> DirExport {
        let repo = load(&self.root).await;
        let branches: Vec<(String, CommitId)> = names
            .iter()
            .map(|name| ((*name).to_owned(), bookmark(&repo, name)))
            .collect();
        let request = ExportRequest {
            branches: &branches,
            originals: None,
            min_free_bytes: 0,
        };
        export_to_dir(&repo, &self.out(), &request).await.unwrap()
    }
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
        assert_eq!(export.missing_tags, Vec::<String>::new());
        assert_eq!(export.left_out_tags, Vec::<String>::new());
        // v1, v2 and v3 and its target, the key's tag and blob, and the snapshot's three
        // trees and blobs not in the history.
        assert!(export.tag_objects >= 6, "{}", export.tag_objects);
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
        assert_eq!(refs(&migrated.out()), BTreeMap::new());
        assert_eq!(packs(&migrated.out()), Vec::<PathBuf>::new());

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
        export(&migrated).await;
        let tree = git(&migrated.out(), &["ls-tree", "-r", "-t", "main"]);
        assert!(tree.contains("unsorted/a"), "{tree}");
        let listed = git(&migrated.out(), &["cat-file", "-p", "main:unsorted"]);
        let names: Vec<&str> = listed
            .lines()
            .filter_map(|line| line.split('\t').nth(1))
            .collect();
        assert_eq!(names, ["a", "z"]);
        let said = fsck(&migrated.out());
        assert!(
            !said.iter().any(|line| line.contains("missing")),
            "{said:?}"
        );

        // Without the repository, the trees an earlier run wrote serve the next one.
        let repo = load(&migrated.root).await;
        let main = bookmark(&repo, "main");
        migrated.commit(&main, "newer", b"newer\n", "main").await;
        export_to(&migrated, &migrated.out(), None).await.unwrap();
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

// ---------------------------------------------------------------- again

#[tokio::test]
async fn a_second_run_adds_what_is_new() {
    let migrated = migrated("sha1").await;
    let first = export(&migrated).await;
    let again = export(&migrated).await;
    assert_eq!(
        again.history.commits + again.history.trees + again.history.blobs,
        0
    );
    assert_eq!((again.pack_bytes, again.tag_objects), (0, 0));
    assert_eq!(again.refs, first.refs);
    assert_eq!(packs(&migrated.out()).len(), 1);

    // A loose ref somebody's git wrote over the packed one, with the same value.
    let loose = format!("{}\n", refs(&migrated.out())["refs/heads/main"]);
    std::fs::write(migrated.out().join("refs/heads/main"), loose).unwrap();

    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let next = migrated.commit(&main, "new", b"new\n", "main").await;
    migrated.commit(&next, "other", b"other\n", "later").await;
    let grown = export(&migrated).await;
    let written = &grown.history;
    // The two commits, each its root tree and its one new file.
    assert_eq!((written.commits, written.trees, written.blobs), (2, 2, 2));
    assert_eq!(packs(&migrated.out()).len(), 2);
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
    let mut expected = refs(&migrated.git());
    for (name, id) in &grown.refs {
        if name == "refs/heads/main" || name == "refs/heads/later" {
            expected.insert(name.clone(), id.to_string());
        }
    }
    assert_eq!(refs(&migrated.out()), expected);
    assert_eq!(
        git(&migrated.out(), &["rev-parse", "main^"]),
        git(&migrated.git(), &["rev-parse", "refs/heads/main"])
    );

    // A tag written as a tag object stays one when the git repository is gone.
    let v1 = refs(&migrated.out())["refs/tags/v1"].clone();
    let without = export_to(&migrated, &migrated.out(), None).await.unwrap();
    assert_eq!(refs(&migrated.out())["refs/tags/v1"], v1);
    assert_eq!(without.plain_tags, ["light"]);
}

#[tokio::test]
async fn a_ref_somebody_moved_is_refused_and_nothing_changes() {
    let migrated = migrated("sha1").await;
    export(&migrated).await;
    let out = migrated.out();
    let originals = migrated.git();
    // Somebody moves, deletes, and makes refs there.
    let cases: [(&[&str], &[&str], &str); 3] = [
        (
            &["update-ref", "refs/heads/main", "main~1"],
            &["update-ref", "refs/heads/main", "refs/tags/made"],
            "refs/heads/main",
        ),
        (
            &["update-ref", "-d", "refs/tags/v1"],
            &["update-ref", "refs/tags/v1", "refs/tags/made"],
            "refs/tags/v1",
        ),
        (
            &["update-ref", "refs/heads/later", "main"],
            &["update-ref", "-d", "refs/heads/later"],
            "refs/heads/later",
        ),
    ];
    let before = refs(&out);
    git(&out, &["update-ref", "refs/tags/made", "main"]);
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    migrated.commit(&main, "new", b"new\n", "later").await;
    for (change, _, name) in cases {
        let v1 = git(&out, &["rev-parse", "refs/tags/v1"]);
        let main = git(&out, &["rev-parse", "main"]);
        git(&out, change);
        let there = snapshot(&out);
        let result = export_to(&migrated, &out, Some(&originals)).await;
        assert!(
            matches!(&result, Err(ExportDirError::Moved(moved)) if moved == name),
            "{name}: {result:?}"
        );
        let mut now = snapshot(&out);
        now.remove(Path::new("reef-export.lock"));
        let mut there = there;
        there.remove(Path::new("reef-export.lock"));
        assert_eq!(now, there, "{name}");
        // Put back as it was.
        if name == "refs/heads/later" {
            git(&out, &["update-ref", "-d", name]);
        } else {
            let old = if name == "refs/heads/main" {
                &main
            } else {
                &v1
            };
            git(&out, &["update-ref", name, old]);
        }
    }
    let export = export(&migrated).await;
    assert_eq!(export.history.commits, 1);
    let mut now = refs(&out);
    now.remove("refs/tags/made");
    now.remove("refs/heads/later");
    assert_eq!(now, before);
}

#[tokio::test]
async fn a_rewritten_branch_or_a_moved_tag_is_not_forced() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let one = migrated.commit(&main, "one", b"one\n", "work").await;
    export(&migrated).await;
    let before = refs(&migrated.out());

    // Rewritten: another child of the same parent.
    migrated.commit(&main, "two", b"two\n", "work").await;
    let result = export_to(&migrated, &migrated.out(), None).await;
    assert!(
        matches!(&result, Err(ExportDirError::NotFastForward(name)) if name == "refs/heads/work"),
        "{result:?}"
    );
    migrated.point("work", &one).await;

    tag(&migrated, "v1", RefTarget::normal(one.clone())).await;
    let result = export_to(&migrated, &migrated.out(), None).await;
    assert!(
        matches!(&result, Err(ExportDirError::NotFastForward(name)) if name == "refs/tags/v1"),
        "{result:?}"
    );
    assert_eq!(refs(&migrated.out()), before);
}

/// What the directory held for a branch is not taken to be there once that ref is gone:
/// git may have collected it.
#[tokio::test]
async fn a_branch_dropped_there_and_collected_is_written_again() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let work = migrated.commit(&main, "work", b"work\n", "work").await;
    migrated.export_to_branches(&["main", "work"]).await;
    git(&migrated.out(), &["update-ref", "-d", "refs/heads/work"]);
    git(&migrated.out(), &["gc", "-q", "--prune=now"]);

    migrated.point("main", &work).await;
    migrated.export_to_branches(&["main"]).await;
    assert_eq!(
        git(&migrated.out(), &["cat-file", "-p", "main:work"]),
        "work"
    );
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
}

/// The annotated tag the git repository holds is of the commit it was made on.
#[tokio::test]
async fn a_tag_moved_since_the_migration_is_plain_and_named() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let nothing = bookmark(&repo, "nothing");
    tag(&migrated, "v1", RefTarget::normal(nothing)).await;
    let export = export(&migrated).await;
    assert_eq!(export.plain_tags, ["v1"]);
    assert_eq!(
        refs(&migrated.out())["refs/tags/v1"],
        git(&migrated.git(), &["rev-parse", "nothing"])
    );
}

/// An object some ref reaches that is not there: nothing is reported as done.
#[tokio::test]
async fn an_export_that_does_not_read_back_changes_no_ref() {
    let migrated = migrated("sha1").await;
    export(&migrated).await;
    let missing = "1234567890123456789012345678901234567890\n";
    std::fs::write(migrated.out().join("refs/heads/broken"), missing).unwrap();
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    migrated.commit(&main, "new", b"new\n", "main").await;
    let packed = std::fs::read(migrated.out().join("packed-refs")).unwrap();
    let originals = migrated.git();
    let result = export_to(&migrated, &migrated.out(), Some(&originals)).await;
    assert!(
        matches!(result, Err(ExportDirError::ReadBack(_))),
        "{result:?}"
    );
    let now = std::fs::read(migrated.out().join("packed-refs")).unwrap();
    assert_eq!(now, packed);
}

// ---------------------------------------------------------------- the directory

#[tokio::test]
async fn a_directory_that_is_not_an_export_s_is_left_alone() {
    let migrated = migrated("sha1").await;
    let dir = migrated.dir.path();
    let full = dir.join("full");
    write(&full, "mine", "mine\n");
    let file = dir.join("file");
    std::fs::write(&file, "mine\n").unwrap();
    let empty = dir.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let link = dir.join("link");
    symlink(&empty, &link).unwrap();
    // A repository git made, and one with a marker that is a link.
    let bare = dir.join("bare.git");
    git(dir, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    let marked = dir.join("marked");
    std::fs::create_dir(&marked).unwrap();
    symlink(&file, marked.join("reef-export")).unwrap();

    let before = snapshot(dir);
    for path in [
        full,
        file,
        link.clone(),
        dir.join("link/"),
        dir.join("link/."),
        empty.join(".."),
        bare,
        marked,
    ] {
        let result = export_to(&migrated, &path, None).await;
        assert!(
            matches!(&result, Err(ExportDirError::Occupied { .. })),
            "{}: {result:?}",
            path.display()
        );
    }
    let changed: Vec<_> = snapshot(dir)
        .into_iter()
        .filter(|(path, contents)| before.get(path) != Some(contents))
        .map(|(path, _)| path)
        .filter(|path| !path.starts_with("repo"))
        .collect();
    assert_eq!(changed, Vec::<PathBuf>::new());

    export_to(&migrated, &empty, None).await.unwrap();
}

#[tokio::test]
async fn a_link_planted_in_an_export_is_not_followed() {
    let migrated = migrated("sha1").await;
    export(&migrated).await;
    let out = migrated.out();
    let elsewhere = migrated.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let originals = migrated.git();
    for name in ["objects/pack", "refs/heads", "HEAD", "packed-refs"] {
        let path = out.join(name);
        let aside = migrated.dir.path().join("aside");
        std::fs::rename(&path, &aside).unwrap();
        symlink(&elsewhere, &path).unwrap();
        let result = export_to(&migrated, &out, Some(&originals)).await;
        assert!(
            matches!(&result, Err(ExportDirError::Occupied { .. })),
            "{name}: {result:?}"
        );
        assert_eq!(snapshot(&elsewhere), BTreeMap::new(), "{name}");
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
    }
}

/// A repository that borrows objects from another does not stand by itself.
#[tokio::test]
async fn an_export_that_borrows_objects_is_refused() {
    let migrated = migrated("sha1").await;
    let originals = migrated.git();
    export(&migrated).await;
    let borrowed = format!("{}\n", originals.join("objects").display());
    std::fs::write(migrated.out().join("objects/info/alternates"), borrowed).unwrap();
    let result = export_to(&migrated, &migrated.out(), Some(&originals)).await;
    assert!(
        matches!(&result, Err(ExportDirError::Occupied { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn one_export_writes_a_directory_at_a_time() {
    let migrated = migrated("sha1").await;
    export(&migrated).await;
    let lock = std::fs::File::open(migrated.out().join("reef-export.lock")).unwrap();
    lock.lock().unwrap();
    let result = export_to(&migrated, &migrated.out(), None).await;
    assert!(matches!(result, Err(ExportDirError::Busy(_))), "{result:?}");
}

#[tokio::test]
async fn a_full_disk_leaves_no_ref_and_no_pack() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &branches(&repo),
        originals: None,
        min_free_bytes: u64::MAX,
    };
    let result = export_to_dir(&repo, &migrated.out(), &request).await;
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
    assert_eq!(refs(&migrated.out()), BTreeMap::new());
    let left = std::fs::read_dir(migrated.out().join("objects/pack")).unwrap();
    assert_eq!(left.count(), 0);
}

#[tokio::test]
async fn tags_outside_the_history_asked_for_are_named() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let nothing = bookmark(&repo, "nothing");
    let main = bookmark(&repo, "main");
    let conflicted = RefTarget::from_legacy_form([nothing.clone()], [main, nothing.clone()]);
    tag(&migrated, "torn", conflicted).await;
    let repo = load(&migrated.root).await;
    let request = ExportRequest {
        branches: &[("nothing".to_owned(), nothing)],
        originals: Some(&migrated.git()),
        min_free_bytes: 0,
    };
    let export = export_to_dir(&repo, &migrated.out(), &request)
        .await
        .unwrap();
    assert_eq!(export.left_out_tags, ["light", "v1", "v2", "v3"]);
    assert_eq!(export.missing_tags, ["torn"]);
    // The tags of no commit are only there, so they go.
    let names: Vec<&str> = export.refs.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["refs/heads/nothing", "refs/tags/key", "refs/tags/snapshot"]
    );
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
}

#[tokio::test]
async fn a_tag_of_a_file_that_is_gone_is_named_as_missing() {
    let migrated = migrated("sha1").await;
    let key = git(&migrated.git(), &["rev-parse", "key^{}"]);
    // The snapshot's tree holds the key too.
    let path = format!("objects/{}/{}", &key[..2], &key[2..]);
    std::fs::remove_file(migrated.git().join(path)).unwrap();
    let export = export(&migrated).await;
    assert_eq!(export.missing_tags, ["key", "snapshot"]);
    assert!(!refs(&migrated.out()).contains_key("refs/tags/key"));
    assert_eq!(fsck(&migrated.out()), BTreeSet::new());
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
        };
        let out = migrated.dir.path().join(expected);
        let result = export_to_dir(&repo, &out, &request).await;
        let error = result.expect_err(expected);
        assert!(format!("{error:?}").starts_with(expected), "{error:?}");
        assert!(!out.join("packed-refs").exists(), "{expected}");
    }
}

// ---------------------------------------------------------------- a run that is killed

#[tokio::test]
#[ignore = "the child of a_killed_run_leaves_no_ref_to_a_missing_object"]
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
    };
    let out = root.parent().unwrap().join("out.git");
    export_to_dir(&repo, &out, &request).await.unwrap();
}

const POINTS: [&str; 7] = [
    "DirectoryMade",
    "Writing",
    "PackSynced",
    "PackNamed",
    "PackInstalled",
    "ReadBack",
    "RefsWritten",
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

/// No ref of `out` leads to an object that is not there.
fn assert_whole(out: &Path, point: &str) {
    if out.join("config").exists() {
        let said = fsck(out);
        let broken = said.iter().any(|line| {
            line.contains("missing") || line.contains("broken") || line.contains("bad ")
        });
        assert!(!broken, "{point}: {said:?}");
    }
}

#[tokio::test]
async fn a_killed_run_leaves_no_ref_to_a_missing_object() {
    let migrated = migrated("sha1").await;
    let out = migrated.out();
    // The first run into a directory, and then one that adds to it.
    for point in POINTS {
        let _ = std::fs::remove_dir_all(&out);
        kill_at(&migrated.root, point);
        assert_whole(&out, point);
        let found = refs_if_any(&out);
        assert_eq!(
            found.is_empty(),
            point != "RefsWritten",
            "{point}: {found:?}"
        );
        export(&migrated).await;
        assert_same(&migrated.git(), &out);
        assert_eq!(fsck(&out), BTreeSet::new(), "{point}");
        assert_eq!(packs(&out).len(), 1, "{point}");
        let left = std::fs::read_dir(out.join("objects/pack")).unwrap();
        assert_eq!(left.count(), 2, "{point}: a pack and its index");
    }

    let repo = load(&migrated.root).await;
    let mut main = bookmark(&repo, "main");
    let mut count = 1;
    for point in &POINTS[1..] {
        main = migrated
            .commit(&main, "new", point.as_bytes(), "main")
            .await;
        let before = refs(&out);
        kill_at(&migrated.root, point);
        assert_whole(&out, point);
        assert_eq!(refs(&out) == before, *point != "RefsWritten", "{point}");
        export(&migrated).await;
        count += 1;
        assert_eq!(packs(&out).len(), count, "{point}");
        assert_eq!(fsck(&out), BTreeSet::new(), "{point}");
        let tip = git(&out, &["cat-file", "-p", "main:new"]);
        assert_eq!(tip, *point);
    }
}

fn refs_if_any(out: &Path) -> BTreeMap<String, String> {
    if out.join("config").exists() {
        refs(out)
    } else {
        BTreeMap::new()
    }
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
        };
        let result = export_to_dir(&repo, &out, &request).await;
        assert_eq!(refs(&out), BTreeMap::new(), "{name}");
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
