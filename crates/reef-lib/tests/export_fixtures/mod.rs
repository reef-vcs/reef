//! The histories and repositories the export tests share: real git histories, migrated.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "test code; each test binary uses a part of it"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use futures::io::Cursor;
use jj_lib::backend::{Backend as _, CommitId, CopyId, TreeValue};
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::repo_path::{RepoPath, RepoPathComponentBuf};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{NoSources, OpKind, OpMeta, ReefBackend, Repo, UserSettings, store_factories};
use reef_objects::{Commit, Object, ObjectId, Person, decode};

pub(crate) fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: "reef-test@example.com".into(),
    })
    .unwrap()
}

// ---------------------------------------------------------------- git

pub(crate) fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A Person")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0530")
        .env("GIT_COMMITTER_NAME", "C Person")
        .env("GIT_COMMITTER_EMAIL", "c@example.com")
        .env("GIT_COMMITTER_DATE", "1700000001 -0330")
        .arg("-C")
        .arg(root);
    command
}

pub(crate) fn git_in(root: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

pub(crate) fn git(root: &Path, args: &[&str]) -> String {
    git_in(root, args, b"")
}

/// Writes `body` as a git object, whatever it holds.
pub(crate) fn object(root: &Path, kind: &str, body: &[u8]) -> String {
    let args = ["hash-object", "-w", "--stdin", "--literally", "-t", kind];
    git_in(root, &args, body)
}

/// A git tree of `entries`, in the order and with the modes given.
pub(crate) fn raw_tree(root: &Path, entries: &[(&str, &str, &str)]) -> String {
    let mut body = Vec::new();
    for (mode, name, id) in entries {
        body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        body.extend(
            (0..id.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&id[at..at + 2], 16).unwrap()),
        );
    }
    object(root, "tree", &body)
}

pub(crate) fn commit_body(tree: &str, parents: &[&str], headers: &str, message: &str) -> Vec<u8> {
    let parents: String = parents
        .iter()
        .flat_map(|id| ["parent ", id, "\n"])
        .collect();
    format!(
        "tree {tree}\n{parents}author A Person <a@example.com> 1700000000 +0530\n\
         committer C Person <c@example.com> 1700000001 -0330\n{headers}\n{message}"
    )
    .into_bytes()
}

pub(crate) const SIGNATURE: &str = "-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEE\n=abcd\n\
                         -----END PGP SIGNATURE-----\n";

pub(crate) fn signature_header(name: &str) -> String {
    let folded = SIGNATURE.trim_end().replace('\n', "\n ");
    format!("{name} {folded}\n")
}

pub(crate) fn tag_body(target: &str, kind: &str, name: &str, message: &str) -> Vec<u8> {
    format!(
        "object {target}\ntype {kind}\ntag {name}\n\
         tagger C Person <c@example.com> 1700000002 +0100\n\n{message}"
    )
    .into_bytes()
}

pub(crate) fn write(root: &Path, path: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

pub(crate) fn commit_all(root: &Path, message: &str) -> String {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", message]);
    git(root, &["rev-parse", "HEAD"])
}

/// A text of `lines` lines, one of them changed by `edit`, so that versions delta.
pub(crate) fn text(lines: usize, edit: usize) -> String {
    (0..lines)
        .map(|line| {
            if line == edit % lines {
                format!("line {line} edited {edit}\n")
            } else {
                format!("line {line} of a file that keeps most of itself\n")
            }
        })
        .collect()
}

/// A history with what an export must give back: merges, a signed commit, a merged tag,
/// annotated, signed and nested tags, tags of a file and a tree, symlinks, a submodule, an
/// executable, an LFS pointer, an empty tree and a message that is not UTF-8.
pub(crate) fn history(root: &Path, format: &str) {
    std::fs::create_dir_all(root).unwrap();
    let format = format!("--object-format={format}");
    git(root, &["init", "-q", "--initial-branch=main", &format]);
    write(root, "a.txt", text(200, 1));
    write(root, "dir/deep/b.txt", "b\n");
    write(root, "run.sh", "#!/bin/sh\n");
    write(
        root,
        "big.bin",
        "version https://git-lfs.github.com/spec/v1\noid sha256:aa\nsize 12\n",
    );
    symlink("a.txt", root.join("link")).unwrap();
    let executable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(root.join("run.sh"), executable).unwrap();
    let length = git(root, &["hash-object", "--stdin"]).len();
    let submodule = format!("160000,{},sub", "1".repeat(length));
    git(root, &["update-index", "--add", "--cacheinfo", &submodule]);
    // An empty directory keeps `add -A` from dropping the submodule.
    std::fs::create_dir(root.join("sub")).unwrap();
    commit_all(root, "first");
    let first = git(root, &["rev-parse", "HEAD"]);
    let listed = git(root, &["ls-tree", &first]);
    for (mode, name) in [("100755", "run.sh"), ("120000", "link"), ("160000", "sub")] {
        let entry = listed.lines().find(|line| line.ends_with(name)).unwrap();
        assert!(entry.starts_with(mode), "{listed}");
    }
    git(root, &["tag", "light", &first]);

    // Branches from old commits, merged back.
    for n in 0..4 {
        let from = if n < 2 { first.as_str() } else { "main~1" };
        git(root, &["checkout", "-qb", &format!("topic-{n}"), from]);
        write(root, &format!("topic/{n}.txt"), text(50, n));
        commit_all(root, &format!("topic {n}"));
        git(root, &["checkout", "-q", "main"]);
        write(root, "a.txt", text(200, n + 2));
        commit_all(root, &format!("main {n}"));
        let topic = format!("topic-{n}");
        git(root, &["merge", "-q", "--no-ff", "-m", "merge", &topic]);
    }
    git(root, &["tag", "-a", "v1", "-m", "version one"]);

    // A signed commit, and a merge of a signed tag, which carries the tag in a header.
    let tree = git(root, &["rev-parse", "main^{tree}"]);
    let head = git(root, &["rev-parse", "main"]);
    let header = if length == 40 {
        "gpgsig"
    } else {
        "gpgsig-sha256"
    };
    let body = commit_body(&tree, &[&head], &signature_header(header), "signed\n");
    let signed = object(root, "commit", &body);
    let message = format!("a side\n{SIGNATURE}");
    let side = object(root, "commit", &commit_body(&tree, &[&first], "", "side\n"));
    let merged_tag = tag_body(&side, "commit", "side", &message);
    let mergetag = String::from_utf8(merged_tag.clone()).unwrap();
    let mergetag = format!("mergetag {}\n", mergetag.trim_end().replace('\n', "\n "));
    let body = commit_body(&tree, &[&signed, &side], &mergetag, "merge a tag\n");
    let merge = object(root, "commit", &body);
    let mut latin = commit_body(&tree, &[&merge], "encoding ISO-8859-1\n", "caf");
    latin.extend_from_slice(b"\xe9\n");
    let latin = object(root, "commit", &latin);
    git(root, &["update-ref", "refs/heads/main", &latin]);
    git(root, &["reset", "-q", "--hard", "main"]);

    // A branch with no file at all.
    let empty = raw_tree(root, &[]);
    let body = commit_body(&empty, &[], "", "nothing\n");
    let nothing = object(root, "commit", &body);
    git(root, &["update-ref", "refs/heads/nothing", &nothing]);

    let v2 = tag_body(&signed, "commit", "v2", &format!("two\n{SIGNATURE}"));
    let v2 = object(root, "tag", &v2);
    git(root, &["update-ref", "refs/tags/v2", &v2]);
    let v3 = object(root, "tag", &tag_body(&v2, "tag", "v3", "a tag of a tag\n"));
    git(root, &["update-ref", "refs/tags/v3", &v3]);
    let key = object(root, "blob", b"a key\n");
    let key_tag = object(root, "tag", &tag_body(&key, "blob", "key", "a key\n"));
    git(root, &["update-ref", "refs/tags/key", &key_tag]);
    let shared = git(root, &["rev-parse", "main:dir/deep/b.txt"]);
    let entries = [
        ("100644", "b.txt", shared.as_str()),
        ("100644", "only-in-a-tag", &key),
    ];
    let inner = raw_tree(root, &entries);
    let outer = raw_tree(root, &[("40000", "inner", &inner)]);
    git(root, &["update-ref", "refs/tags/snapshot", &outer]);
}

/// On top of [`history`], trees git takes and Reef cannot write from its own: entries out
/// of order, and modes spelled as old tools did. Later commits keep them.
pub(crate) fn odd_trees(root: &Path) -> String {
    let blob = object(root, "blob", b"old\n");
    let unsorted = raw_tree(root, &[("100644", "z", &blob), ("100644", "a", &blob)]);
    let grouped = raw_tree(root, &[("100664", "w", &blob)]);
    let tree = raw_tree(
        root,
        &[
            ("040000", "padded", &grouped),
            ("40000", "unsorted", &unsorted),
        ],
    );
    let head = git(root, &["rev-parse", "main"]);
    let brought = object(root, "commit", &commit_body(&tree, &[&head], "", "old\n"));
    let new = object(root, "blob", b"new\n");
    let mut parent = brought.clone();
    for n in 0..3 {
        let extra = format!("file-{n}");
        let tree = raw_tree(
            root,
            &[
                ("100644", &extra, &new),
                ("040000", "padded", &grouped),
                ("40000", "unsorted", &unsorted),
            ],
        );
        let body = commit_body(&tree, &[&parent], "", "on top\n");
        parent = object(root, "commit", &body);
    }
    git(root, &["update-ref", "refs/heads/main", &parent]);
    brought
}

/// On top of [`history`], a commit whose submodules name a file's and a directory's ids,
/// and one that has the file and the directory there. Returns the two ids.
pub(crate) fn behind_submodules(root: &Path) -> [String; 2] {
    let blob = object(root, "blob", b"behind a submodule\n");
    let inner = raw_tree(root, &[("100644", "f", &blob)]);
    let head = git(root, &["rev-parse", "main"]);
    let named = raw_tree(root, &[("160000", "d", &inner), ("160000", "x", &blob)]);
    let named = object(
        root,
        "commit",
        &commit_body(&named, &[&head], "", "named\n"),
    );
    let holding = raw_tree(root, &[("40000", "d", &inner), ("100644", "x", &blob)]);
    let holding = object(
        root,
        "commit",
        &commit_body(&holding, &[&named], "", "held\n"),
    );
    git(root, &["update-ref", "refs/heads/main", &holding]);
    [blob, inner]
}

// ---------------------------------------------------------------- the Reef repository

/// A git repository migrated to the Reef backend: `.git` is what the migration left.
pub(crate) struct Migrated {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) root: PathBuf,
}

pub(crate) async fn migrate_git(dir: tempfile::TempDir) -> Migrated {
    let root = dir.path().join("repo");
    let mut repo = Repo::init_in_git_repo(&root, &settings(), None)
        .await
        .unwrap();
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import"))
        .await
        .unwrap();
    drop(repo);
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
    Migrated { dir, root }
}

pub(crate) async fn migrated(format: &str) -> Migrated {
    let dir = tempfile::tempdir().unwrap();
    history(&dir.path().join("repo"), format);
    migrate_git(dir).await
}

pub(crate) async fn load(root: &Path) -> Arc<ReadonlyRepo> {
    let factories = store_factories(Arc::new(NoSources));
    let loader =
        RepoLoader::init_from_file_system(&settings(), &root.join(".jj/repo"), &factories).unwrap();
    loader.load_at_head(None).await.unwrap()
}

pub(crate) fn backend(repo: &ReadonlyRepo) -> &ReefBackend {
    repo.store().backend_impl::<ReefBackend>().unwrap()
}

/// Every bookmark, `main` first.
pub(crate) fn branches(repo: &ReadonlyRepo) -> Vec<(String, CommitId)> {
    let mut branches: Vec<(String, CommitId)> = repo
        .view()
        .local_bookmarks()
        .filter_map(|(name, target)| Some((name.as_str().to_owned(), target.as_normal()?.clone())))
        .collect();
    branches.sort_by_key(|(name, _)| (name != "main", name.clone()));
    branches
}

pub(crate) fn bookmark(repo: &ReadonlyRepo, name: &str) -> CommitId {
    let target = repo.view().get_local_bookmark(RefName::new(name));
    target.as_normal().unwrap().clone()
}

impl Migrated {
    pub(crate) fn git(&self) -> PathBuf {
        self.root.join(".git")
    }

    pub(crate) fn out(&self) -> PathBuf {
        self.dir.path().join("out.git")
    }

    /// A commit of Reef's own on `parent`, adding `path`, with `bookmark` moved to it.
    pub(crate) async fn commit(
        &self,
        parent: &CommitId,
        path: &str,
        contents: &[u8],
        name: &str,
    ) -> CommitId {
        let mut repo = Repo::open(&self.root, &settings()).await.unwrap();
        let head = repo.readonly();
        let mut contents = Cursor::new(contents.to_vec());
        let file = backend(&head)
            .write_file(RepoPath::root(), &mut contents)
            .await
            .unwrap();
        let parent = head.store().get_commit_async(parent).await.unwrap();
        let tree = parent.tree().into_tree_ids().into_resolved().unwrap();
        let tree = backend(&head)
            .read_tree(RepoPath::root(), &tree)
            .await
            .unwrap();
        let mut entries: BTreeMap<RepoPathComponentBuf, TreeValue> = tree
            .entries()
            .map(|entry| (entry.name().to_owned(), entry.value().clone()))
            .collect();
        let value = TreeValue::File {
            id: file,
            executable: false,
            copy_id: CopyId::placeholder(),
        };
        entries.insert(RepoPathComponentBuf::new(path).unwrap(), value);
        let tree = jj_lib::backend::Tree::from_sorted_entries(entries.into_iter().collect());
        let tree = backend(&head)
            .write_tree(RepoPath::root(), &tree)
            .await
            .unwrap();
        let mut tx = head.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(
                vec![parent.id().clone()],
                MergedTree::resolved(head.store().clone(), tree),
            )
            .set_description("Reef's own\n")
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
        repo.set_head(tx.commit("a change").await.unwrap());
        commit.id().clone()
    }

    /// Stores `commit`, as a peer's comes, and puts the bookmark `name` on it.
    pub(crate) async fn add(&self, commit: &Commit<'_>, name: &str) -> CommitId {
        let mut repo = Repo::open(&self.root, &settings()).await.unwrap();
        let head = repo.readonly();
        let mut encoding = Vec::new();
        Object::Commit(commit.clone()).encode(&mut encoding);
        let cache = backend(&head).cache();
        let id = cache.insert_local(&encoding, false).unwrap();
        cache.flush().unwrap();
        let id = CommitId::from_bytes(id.as_bytes());
        let commit = head.store().get_commit_async(&id).await.unwrap();
        let mut tx = head.start_transaction();
        tx.repo_mut().add_head(&commit).await.unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(id.clone()));
        repo.set_head(tx.commit("a peer's").await.unwrap());
        id
    }
}

// ---------------------------------------------------------------- Reef commits by hand

pub(crate) fn reef_id(hex: &[u8]) -> ObjectId {
    ObjectId::from_bytes(hex).unwrap()
}

/// The tree, origin and first parent of the Reef commit `id`.
pub(crate) fn fields(repo: &ReadonlyRepo, id: &CommitId) -> (ObjectId, Vec<u8>, ObjectId) {
    let bytes = backend(repo)
        .cache()
        .get(&reef_id(id.as_bytes()))
        .unwrap()
        .unwrap();
    let Ok(Object::Commit(commit)) = decode(&bytes) else {
        panic!("not a commit");
    };
    (
        commit.trees[0],
        commit.git_origin.to_vec(),
        commit.parents[0],
    )
}

pub(crate) fn peer(parent: ObjectId, tree: ObjectId, change: u8, origin: &[u8]) -> Commit<'_> {
    let person = Person {
        name: "A Person",
        email: "a@example.com",
        millis: 1_700_000_000_000,
        tz_minutes: 330,
    };
    Commit {
        parents: vec![parent],
        predecessors: vec![],
        trees: vec![tree],
        labels: vec![],
        change_id: [change; 16],
        description: "signed\n",
        author: person.clone(),
        committer: Person {
            name: "C Person",
            email: "c@example.com",
            millis: 1_700_000_001_000,
            tz_minutes: -210,
        },
        git_origin: origin,
        signature: b"",
    }
}
