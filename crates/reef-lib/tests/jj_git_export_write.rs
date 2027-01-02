//! `Exporter::write` (R4.16): what a migrated repository sends to a sink, held against what
//! git itself lists for the same history. The sink here hashes every object anew.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

mod export_fixtures;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read};
use std::path::Path;

use gix::objs::{Kind, Write as _};
use jj_lib::backend::{Backend as _, CommitId, TreeId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::{RepoPath, RepoPathComponentBuf};
use reef_lib::jj::git_export::{ExportError, Exported, Exporter, GitObjectSink, NotExportable};

use self::export_fixtures::*;

/// Writes each object loose into a bare git repository, and notes what it was given.
struct Loose {
    repo: gix::Repository,
    written: Vec<String>,
    kinds: HashMap<gix::ObjectId, Kind>,
}

impl Loose {
    fn new(at: &Path, format: &str) -> Self {
        std::fs::create_dir_all(at).unwrap();
        let format = format!("--object-format={format}");
        git(at, &["init", "-q", "--bare", &format]);
        Loose {
            repo: gix::open(at).unwrap(),
            written: Vec::new(),
            kinds: HashMap::new(),
        }
    }

    fn set(&self) -> BTreeSet<String> {
        self.written.iter().cloned().collect()
    }
}

impl GitObjectSink for Loose {
    fn put(
        &mut self,
        kind: Kind,
        id: gix::ObjectId,
        size: u64,
        body: &mut dyn Read,
        base: Option<gix::ObjectId>,
    ) -> io::Result<()> {
        let mut data = Vec::new();
        body.read_to_end(&mut data)?;
        assert_eq!(data.len() as u64, size, "{id}");
        let stored = self.repo.write_buf(kind, &data).map_err(io::Error::other)?;
        assert_eq!(stored, id, "the bytes are not the object named");
        if let Some(base) = base {
            assert_eq!(self.kinds.get(&base), Some(&kind), "the base of {id}");
        }
        self.kinds.insert(id, kind);
        self.written.push(id.to_string());
        Ok(())
    }
}

async fn write_to(
    repo: &ReadonlyRepo,
    heads: &[CommitId],
    have: &[CommitId],
    originals: Option<&Path>,
    sink: &mut Loose,
) -> Result<Exported, ExportError> {
    let mut exporter = Exporter::new(repo).unwrap();
    if let Some(originals) = originals {
        exporter.add_originals(gix::open(originals).unwrap());
    }
    exporter.write(heads, have, sink).await
}

/// Every object `revisions` reach in git.
fn listed(git_dir: &Path, revisions: &[&str]) -> BTreeSet<String> {
    let mut args = vec!["rev-list", "--objects", "--no-object-names"];
    args.extend(revisions);
    git(git_dir, &args).lines().map(str::to_owned).collect()
}

/// The Reef commit of a git revision, by its place below a bookmark: `first parent` steps.
async fn below(repo: &ReadonlyRepo, name: &str, steps: usize) -> CommitId {
    let mut id = bookmark(repo, name);
    for _ in 0..steps {
        let commit = repo.store().get_commit_async(&id).await.unwrap();
        id = commit.parent_ids()[0].clone();
    }
    id
}

#[tokio::test]
async fn every_object_is_git_s_and_written_once() {
    for format in ["sha1", "sha256"] {
        let migrated = migrated(format).await;
        let repo = load(&migrated.root).await;
        let mut heads: Vec<CommitId> = branches(&repo).into_iter().map(|(_, id)| id).collect();
        let tags = repo.view().local_tags();
        heads.extend(tags.filter_map(|(_, target)| target.as_normal().cloned()));
        let mut sink = Loose::new(&migrated.out(), format);
        let exported = write_to(&repo, &heads, &[], None, &mut sink).await.unwrap();

        let revisions = [
            "main",
            "nothing",
            "topic-0",
            "topic-1",
            "topic-2",
            "topic-3",
            "v1^{commit}",
            "v2^{commit}",
            "v3^{commit}",
        ];
        assert_eq!(sink.set(), listed(&migrated.git(), &revisions), "{format}");
        assert_eq!(sink.written.len(), sink.set().len(), "{format}");
        let main = git(&migrated.git(), &["rev-parse", "main"]);
        assert_eq!(exported.heads[0].to_string(), main);
        let counted = exported.commits + exported.trees + exported.blobs;
        assert_eq!(counted, sink.written.len() as u64);
        assert_eq!(exported.lfs_pointers, 1);
        assert_eq!(exported.changed_change_ids, 0);
    }
}

#[tokio::test]
async fn what_have_reaches_is_left_out() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let old = below(&repo, "main", 5).await;
    let mut sink = Loose::new(&migrated.out(), "sha1");
    let exported = write_to(&repo, &[main], &[old], None, &mut sink)
        .await
        .unwrap();

    let old_git = git(&migrated.git(), &["rev-parse", "main~5"]);
    let not_old = format!("^{old_git}");
    let needed = listed(&migrated.git(), &["main", &not_old]);
    let all = listed(&migrated.git(), &["main"]);
    let written = sink.set();
    assert!(
        written.is_superset(&needed),
        "{:?}",
        needed.difference(&written)
    );
    assert!(written.is_subset(&all));
    // A file that no commit of the range changes is where `have` leads already.
    let unchanged = git(&migrated.git(), &["rev-parse", "main:big.bin"]);
    assert!(all.contains(&unchanged) && !written.contains(&unchanged));
    let count = git(&migrated.git(), &["rev-list", "--count", "main", &not_old]);
    assert_eq!(exported.commits.to_string(), count);
}

#[tokio::test]
async fn an_old_tree_is_taken_from_a_repository_that_has_it() {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        history(&source, format);
        let brought = odd_trees(&source);
        let migrated = migrate_git(dir).await;
        let originals = migrated.git();
        let repo = load(&migrated.root).await;
        let main = bookmark(&repo, "main");
        let mut sink = Loose::new(&migrated.out(), format);

        let heads = std::slice::from_ref(&main);
        let without = write_to(&repo, heads, &[], None, &mut sink).await;
        let Err(ExportError::Refused {
            why: NotExportable::TreeDiffers { git_id, paths },
            ..
        }) = without
        else {
            panic!("not refused: {without:?}");
        };
        assert_eq!(git_id.to_string(), brought);
        assert!(paths.contains(&"unsorted".to_owned()), "{paths:?}");

        let mut sink = Loose::new(&migrated.out(), format);
        write_to(&repo, heads, &[], Some(&originals), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.set(), listed(&originals, &["main"]), "{format}");

        // A commit of Reef's own is written from its content: its root tree, and the
        // directory out of order, which it holds under another git id than its parent.
        let next = migrated.commit(&main, "new", b"new\n", "main").await;
        let repo = load(&migrated.root).await;
        let mut sink = Loose::new(&migrated.dir.path().join("next.git"), format);
        let exported = write_to(&repo, &[next], &[main], Some(&originals), &mut sink)
            .await
            .unwrap();
        // The file it adds holds the bytes of one the parent has under another name.
        assert_eq!(
            (exported.commits, exported.trees, exported.blobs),
            (1, 2, 1)
        );
    }
}

/// A parent's submodule names an id and holds no object, so what a commit has under that id
/// is its own to send.
#[tokio::test]
async fn what_a_parent_names_as_a_submodule_is_sent() {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        history(&source, format);
        let [blob, inner] = behind_submodules(&source);
        let migrated = migrate_git(dir).await;
        let repo = load(&migrated.root).await;
        let main = bookmark(&repo, "main");
        let mut sink = Loose::new(&migrated.out(), format);
        write_to(&repo, &[main], &[], None, &mut sink)
            .await
            .unwrap();
        assert!(sink.set().contains(&blob), "{format}: the file");
        assert!(sink.set().contains(&inner), "{format}: the directory");
    }
}

/// An object file of the kept repository that holds other bytes than its name says.
#[tokio::test]
async fn a_tree_that_does_not_hash_to_its_name_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    history(&source, "sha1");
    odd_trees(&source);
    let migrated = migrate_git(dir).await;
    let originals = migrated.git();
    let tree = git(&originals, &["rev-parse", "main:unsorted"]);
    // git does not find a name in a tree whose entries are out of order.
    let blob = git_in(&originals, &["hash-object", "--stdin"], b"old\n");
    let other = raw_tree(
        &originals,
        &[("100644", "a", &blob), ("100644", "z", &blob)],
    );
    let file = |id: &str| originals.join(format!("objects/{}/{}", &id[..2], &id[2..]));
    let bytes = std::fs::read(file(&other)).unwrap();
    std::fs::remove_file(file(&tree)).unwrap();
    std::fs::write(file(&tree), bytes).unwrap();

    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let mut sink = Loose::new(&migrated.out(), "sha1");
    let result = write_to(&repo, &[main], &[], Some(&originals), &mut sink).await;
    assert!(
        matches!(
            &result,
            Err(ExportError::Refused {
                why: NotExportable::TreeDiffers { .. },
                ..
            })
        ),
        "{result:?}"
    );
}

// ---------------------------------------------------------------- lies

type Entries = BTreeMap<RepoPathComponentBuf, TreeValue>;

async fn entries(repo: &ReadonlyRepo, tree: &TreeId) -> Entries {
    let tree = backend(repo)
        .read_tree(RepoPath::root(), tree)
        .await
        .unwrap();
    tree.entries()
        .map(|entry| (entry.name().to_owned(), entry.value().clone()))
        .collect()
}

async fn stored(repo: &ReadonlyRepo, entries: Entries) -> TreeId {
    let tree = jj_lib::backend::Tree::from_sorted_entries(entries.into_iter().collect());
    let tree = backend(repo).write_tree(RepoPath::root(), &tree).await;
    // Another handle on the store reads it next.
    backend(repo).cache().flush().unwrap();
    tree.unwrap()
}

fn name(text: &str) -> RepoPathComponentBuf {
    RepoPathComponentBuf::new(text).unwrap()
}

/// The tree of the bookmark `main`.
async fn main_tree(repo: &ReadonlyRepo) -> TreeId {
    let main = bookmark(repo, "main");
    let commit = repo.store().get_commit_async(&main).await.unwrap();
    commit.tree().into_tree_ids().into_resolved().unwrap()
}

/// One way each for the files to differ from the tree a commit's origin names: the entry
/// alone is changed, so only the comparison of that one thing can tell.
async fn lies(repo: &ReadonlyRepo) -> Vec<(&'static str, TreeId, &'static str)> {
    let root = entries(repo, &main_tree(repo).await).await;
    let TreeValue::File { id: run, .. } = root[&name("run.sh")].clone() else {
        panic!("run.sh");
    };
    let with = |at: &str, value: TreeValue| {
        let mut changed = root.clone();
        changed.insert(name(at), value);
        changed
    };
    let TreeValue::Tree(dir) = root[&name("dir")].clone() else {
        panic!("dir");
    };
    let TreeValue::Tree(deep) = entries(repo, &dir).await[&name("deep")].clone() else {
        panic!("deep");
    };
    let mut below = entries(repo, &deep).await;
    below.insert(name("b.txt"), root[&name("a.txt")].clone());
    let deep = stored(repo, below).await;
    let mut dir = entries(repo, &dir).await;
    dir.insert(name("deep"), TreeValue::Tree(deep));
    let dir = stored(repo, dir).await;

    let mut renamed = root.clone();
    let moved = renamed.remove(&name("run.sh")).unwrap();
    renamed.insert(name("run.zz"), moved);
    let link = backend(repo)
        .write_symlink(RepoPath::root(), "elsewhere")
        .await
        .unwrap();
    let executable = TreeValue::File {
        id: run,
        executable: false,
        copy_id: jj_lib::backend::CopyId::placeholder(),
    };
    let variants = [
        (
            "a file below",
            with("dir", TreeValue::Tree(dir)),
            "dir/deep/b.txt",
        ),
        ("a mode", with("run.sh", executable), "run.sh"),
        ("a name", renamed, "run.zz"),
        (
            "an entry more",
            with("more", root[&name("a.txt")].clone()),
            ".",
        ),
        ("a symlink", with("link", TreeValue::Symlink(link)), "link"),
        (
            "a submodule",
            with("sub", TreeValue::GitSubmodule(CommitId::new(vec![2; 20]))),
            "sub",
        ),
        ("a type", with("link", root[&name("a.txt")].clone()), "link"),
    ];
    let mut trees = Vec::new();
    for (what, entries, path) in variants {
        trees.push((what, stored(repo, entries).await, path));
    }
    trees
}

/// A commit that carries a public commit's git bytes and holds something else.
#[tokio::test]
async fn a_tree_that_is_not_what_the_origin_names_is_refused() {
    let migrated = migrated("sha1").await;
    let originals = migrated.git();
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (_, origin, parent) = fields(&repo, &main);
    for (what, tree, path) in lies(&repo).await {
        let mut lie = peer(parent, reef_id(tree.as_bytes()), 1, &origin);
        lie.description = "caf\u{fffd}\n";
        let lie = migrated.add(&lie, "lie").await;
        let repo = load(&migrated.root).await;
        let mut sink = Loose::new(&migrated.out(), "sha1");
        let result = write_to(
            &repo,
            &[lie],
            std::slice::from_ref(&main),
            Some(&originals),
            &mut sink,
        )
        .await;
        let Err(ExportError::Refused {
            why: NotExportable::TreeDiffers { paths, .. },
            ..
        }) = result
        else {
            panic!("{what}: not refused: {result:?}");
        };
        assert_eq!(paths, [path], "{what}");
    }
}

/// git keeps a mode's spelling and jj's own tree writer does not: the files are the same,
/// and the tree is not.
#[tokio::test]
async fn a_mode_the_origin_spells_otherwise_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("repo");
    history(&source, "sha1");
    let blob = object(&source, "blob", b"old\n");
    let tree = raw_tree(&source, &[("100664", "w", &blob)]);
    let head = git(&source, &["rev-parse", "main"]);
    let commit = object(
        &source,
        "commit",
        &commit_body(&tree, &[&head], "", "signed\n"),
    );
    git(&source, &["update-ref", "refs/heads/main", &commit]);
    let migrated = migrate_git(dir).await;
    let originals = migrated.git();
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (_, origin, parent) = fields(&repo, &main);
    // The same names and contents, written by jj: 100644.
    let plain = stored(&repo, entries(&repo, &main_tree(&repo).await).await).await;

    let lie = migrated
        .add(&peer(parent, reef_id(plain.as_bytes()), 1, &origin), "lie")
        .await;
    let repo = load(&migrated.root).await;
    let mut sink = Loose::new(&migrated.out(), "sha1");
    let result = write_to(&repo, &[lie], &[main], Some(&originals), &mut sink).await;
    assert!(
        matches!(
            &result,
            Err(ExportError::Refused {
                why: NotExportable::TreeDiffers { paths, .. },
                ..
            }) if paths == &["w"]
        ),
        "{result:?}"
    );
}

/// A commit Reef wrote brings in a name git reads as its own: the gate's check is asked of
/// it again.
#[tokio::test]
async fn a_native_commit_with_a_path_git_runs_is_not_written() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let mut root = entries(&repo, &main_tree(&repo).await).await;
    let inner = root[&name("dir")].clone();
    root.insert(name(".GIT"), inner);
    let tree = stored(&repo, root).await;
    let parent = reef_id(main.as_bytes());
    let bad = migrated
        .add(&peer(parent, reef_id(tree.as_bytes()), 1, b""), "bad")
        .await;
    let repo = load(&migrated.root).await;
    let mut sink = Loose::new(&migrated.out(), "sha1");
    let result = write_to(&repo, &[bad], &[main], None, &mut sink).await;
    assert!(
        matches!(
            &result,
            Err(ExportError::Refused {
                why: NotExportable::Name { .. },
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(sink.written, Vec::<String>::new());
}

/// An origin without a `change-id` header gives whoever imports it the id ADR 0130
/// derives, not the one recorded here.
#[tokio::test]
async fn a_change_id_git_does_not_carry_is_counted() {
    let migrated = migrated("sha1").await;
    let repo = load(&migrated.root).await;
    let main = bookmark(&repo, "main");
    let (tree, ..) = fields(&repo, &main);
    let git_tree = git(&migrated.git(), &["rev-parse", "main^{tree}"]);
    let head = git(&migrated.git(), &["rev-parse", "main"]);
    let origin = commit_body(&git_tree, &[&head], "", "signed\n");
    let commit = peer(reef_id(main.as_bytes()), tree, 5, &origin);
    let commit = migrated.add(&commit, "work").await;
    let repo = load(&migrated.root).await;
    let mut sink = Loose::new(&migrated.out(), "sha1");
    let exported = write_to(&repo, &[commit], &[main], None, &mut sink)
        .await
        .unwrap();
    assert_eq!((exported.commits, exported.changed_change_ids), (1, 1));
}
