//! Migration's converter and read-back (R4.03 PR 9e-1b, ADR 0128 decisions 14 and 15):
//! what a migrated repository says is what its source said, and the source is left as it was.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::git_backend::synthetic_change_id_from_git_commit_id;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OperationId, RefTarget};
use jj_lib::ref_name::{RefName, WorkspaceNameBuf};
use jj_lib::repo::RepoLoader;
use jj_lib::stacked_table::TableStore;
use reef_lib::jj::migrate::{
    MigrateError, MigrateOptions, Migrated, STAGING_DIR, Step, estimate, migrate,
};
use reef_lib::jj::settings::{Identity, user_settings};
use reef_lib::jj::{BackendKind, NoSources, OpKind, OpMeta, Repo, UserSettings, store_factories};
use reef_objects::git::{GitHash, commit_id};
use reef_objects::{Object, ObjectId, decode};
use reef_pack::{MapKind, ObjectCache};
use reef_testing::git::{blob, commit_tree, raw_tree};

fn settings() -> UserSettings {
    user_settings(&Identity {
        name: "Reef Test".into(),
        email: "reef-test@example.com".into(),
    })
    .unwrap()
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_DATE", "1700000000 +0100")
        .env("GIT_COMMITTER_DATE", "1700000001 +0100")
        .args([
            "-c",
            "user.name=Reef Test",
            "-c",
            "user.email=reef-test@example.com",
        ])
        .args(["-c", "init.defaultBranch=main", "-c", "core.autocrlf=false"])
        .args(["-c", "protocol.file.allow=always"])
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args);
    command
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = git_command(dir, args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args))
        .unwrap()
        .trim()
        .to_owned()
}

fn write(root: &Path, path: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A git repository at `dir` with three commits of `f.txt`.
fn git_history(dir: &Path, init: &[&str]) {
    std::fs::create_dir_all(dir).unwrap();
    let mut args = vec!["init", "-q"];
    args.extend(init);
    git(dir, &args);
    for n in 0..3 {
        write(dir, "f.txt", format!("line {n}\n"));
        commit_all(dir, &format!("c{n}"));
    }
}

/// Makes the git repository at `root` a jj repository with its refs imported.
async fn import(root: &Path) {
    let mut repo = Repo::init_in_git_repo(root, &settings(), None)
        .await
        .unwrap();
    write(root, ".jj/.gitignore", "/*\n");
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import"))
        .await
        .unwrap();
}

/// Imports what `git` has added since the last import.
async fn reimport(root: &Path) {
    let mut repo = Repo::open(root, &settings()).await.unwrap();
    repo.import_git_refs(&OpMeta::new(OpKind::ImportRefs, "import again"))
        .await
        .unwrap();
}

/// Every file under `root` but the staging directory: what a migration must leave alone.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if relative == Path::new(STAGING_DIR) {
                continue;
            }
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

#[track_caller]
fn assert_same_files(before: &BTreeMap<PathBuf, Vec<u8>>, root: &Path) {
    let after = snapshot(root);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the source changed: {changed:?}");
}

async fn run_bounded(
    root: &Path,
    floor: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(reef_lib::jj::migrate::Progress),
) -> Result<Migrated, MigrateError> {
    let options = MigrateOptions {
        min_free_bytes: floor,
        cancel,
    };
    migrate(root, &settings(), options, progress).await
}

/// One migration of `root`, which must leave the source as it was whatever it returns.
async fn run(root: &Path) -> Result<Migrated, MigrateError> {
    let before = snapshot(root);
    let result = run_bounded(root, 0, &AtomicBool::new(false), &mut |_| {}).await;
    assert_same_files(&before, root);
    result
}

fn loader(repo_path: &Path) -> RepoLoader {
    let factories = store_factories(Arc::new(NoSources));
    RepoLoader::init_from_file_system(&settings(), repo_path, &factories).unwrap()
}

/// What a commit says, with no object id in it.
async fn describe(
    loader: &RepoLoader,
    id: &CommitId,
    seen: &mut HashMap<CommitId, String>,
) -> String {
    if id == loader.store().root_commit_id() {
        return "root".to_owned();
    }
    if let Some(line) = seen.get(id) {
        return line.clone();
    }
    let store = loader.store();
    let commit = store.get_commit_async(id).await.unwrap();
    let mut parents = Vec::new();
    for parent in commit.parent_ids() {
        if parent == store.root_commit_id() {
            parents.push("root".to_owned());
        } else {
            parents.push(
                store
                    .get_commit_async(parent)
                    .await
                    .unwrap()
                    .change_id()
                    .hex(),
            );
        }
    }
    let mut entries = Vec::new();
    let tree = commit.tree();
    let mut stream = tree.entries();
    while let Some((path, value)) = stream.next().await {
        let mut terms = Vec::new();
        for term in &value.unwrap() {
            terms.push(match term {
                None => "absent".to_owned(),
                Some(TreeValue::File { id, executable, .. }) => {
                    let mut content = Vec::new();
                    let mut reader = store.read_file(&path, id).await.unwrap();
                    reader.read_to_end(&mut content).await.unwrap();
                    format!("file {executable} {}", blake3_hex(&content))
                }
                Some(TreeValue::Symlink(id)) => {
                    format!("link {}", store.read_symlink(&path, id).await.unwrap())
                }
                Some(TreeValue::GitSubmodule(id)) => format!("submodule {}", id.hex()),
                Some(TreeValue::Tree(_)) => "tree".to_owned(),
            });
        }
        entries.push(format!("{}={terms:?}", path.as_internal_file_string()));
    }
    let backend = commit.store_commit();
    let line = format!(
        "[{} {:?} author={:?} committer={:?} parents={parents:?} signed={} {entries:?}]",
        commit.change_id().hex(),
        commit.description(),
        backend.author,
        backend.committer,
        backend.secure_sig.is_some(),
    );
    seen.insert(id.clone(), line.clone());
    line
}

fn blake3_hex(bytes: &[u8]) -> String {
    ObjectId::of(bytes).hex()
}

/// Every operation of the repository at `repo_path` with its view, in an order and a
/// spelling that do not depend on object ids, so that a source and its migration compare.
async fn dump(repo_path: &Path) -> Vec<String> {
    let loader = loader(repo_path);
    let mut seen = HashMap::new();
    let mut operations = Vec::new();
    let mut stack = loader.op_heads_store().get_op_heads().await.unwrap();
    let mut visited = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !visited.insert(id.clone()) || id == *loader.op_store().root_operation_id() {
            continue;
        }
        let operation = loader.op_store().read_operation(&id).await.unwrap();
        stack.extend(operation.parents.iter().cloned());
        let view = loader
            .op_store()
            .read_view(&operation.view_id)
            .await
            .unwrap();
        let mut lines = vec![format!(
            "{:?} parents={}",
            operation.metadata,
            operation.parents.len()
        )];
        let mut heads = Vec::new();
        for head in &view.head_ids {
            heads.push(describe(&loader, head, &mut seen).await);
        }
        heads.sort();
        lines.push(format!("heads {heads:?}"));
        let mut refs: Vec<(String, RefTarget)> = Vec::new();
        for (name, target) in &view.local_bookmarks {
            refs.push((format!("bookmark {}", name.as_str()), target.clone()));
        }
        for (name, target) in &view.local_tags {
            refs.push((format!("tag {}", name.as_str()), target.clone()));
        }
        for (remote, state) in &view.remote_views {
            if remote.as_str() == "git" {
                continue;
            }
            for (name, reference) in &state.bookmarks {
                let name = format!("{}@{}", name.as_str(), remote.as_str());
                refs.push((name, reference.target.clone()));
            }
        }
        for (name, target) in refs {
            let mut terms = Vec::new();
            for term in &target {
                terms.push(match term {
                    Some(id) => describe(&loader, id, &mut seen).await,
                    None => "absent".to_owned(),
                });
            }
            lines.push(format!("{name} {terms:?}"));
        }
        for (workspace, id) in &view.wc_commit_ids {
            let line = describe(&loader, id, &mut seen).await;
            lines.push(format!("@{} {line}", workspace.as_str()));
        }
        let mut predecessors = Vec::new();
        for (new, old) in operation.commit_predecessors.iter().flatten() {
            let mut line = describe(&loader, new, &mut seen).await;
            for old in old {
                line.push_str(" <- ");
                line.push_str(&describe(&loader, old, &mut seen).await);
            }
            predecessors.push(line);
        }
        predecessors.sort();
        lines.push(format!("predecessors {predecessors:?}"));
        // Every operation loads: its view and the index of what it names.
        let whole = loader.load_operation(&id).await.unwrap();
        loader.load_at(&whole).await.unwrap();
        operations.push(lines.join("\n"));
    }
    operations.sort();
    operations
}

fn staging(root: &Path) -> PathBuf {
    root.join(STAGING_DIR)
}

fn staged_cache(root: &Path) -> ObjectCache {
    ObjectCache::init(&staging(root).join("store/reef")).unwrap()
}

fn oid(hex: &str) -> Vec<u8> {
    gix::ObjectId::from_hex(hex.as_bytes())
        .unwrap()
        .as_bytes()
        .to_vec()
}

/// Asserts that every commit git reaches, and every tree of those, resolves by its git id,
/// and that each commit holds the git commit it came from.
fn assert_ids_resolve(root: &Path) {
    let cache = staged_cache(root);
    for id in git(root, &["rev-list", "--all"]).lines() {
        let reef = cache
            .git_map()
            .to_reef(MapKind::Commit, &oid(id))
            .unwrap()
            .unwrap_or_else(|| panic!("commit {id} does not resolve"));
        let bytes = cache.get(&reef).unwrap().expect("the commit object");
        let Ok(Object::Commit(commit)) = decode(&bytes) else {
            panic!("{id} is paired with no commit");
        };
        assert_eq!(
            commit.git_origin,
            git_bytes(root, &["cat-file", "commit", id])
        );
        let recomputed = commit_id(GitHash::Sha1, commit.git_origin).unwrap();
        assert_eq!(recomputed.as_slice(), oid(id));
        let tree = git(root, &["rev-parse", &format!("{id}^{{tree}}")]);
        assert!(
            cache
                .git_map()
                .to_reef(MapKind::Tree, &oid(&tree))
                .unwrap()
                .is_some(),
            "tree {tree} does not resolve"
        );
    }
}

/// A history with what a tree can hold: a nested directory, an executable, a symlink, a
/// submodule, the modes git spells otherwise, a Latin-1 message and an LFS pointer.
async fn corpus(root: &Path) {
    git_history(root, &[]);
    write(root, "dir/nested/file", "nested\n");
    write(root, "run.sh", "#!/bin/sh\n");
    std::os::unix::fs::symlink("f.txt", root.join("link")).unwrap();
    write(
        root,
        "large.bin",
        "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["update-index", "--chmod=+x", "run.sh"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},dep"),
        ],
    );
    git(root, &["commit", "-qm", "kinds"]);
    let file = blob(root, b"old modes\n");
    let inner = raw_tree(root, &[("100664", b"group", &file)]);
    let tree = raw_tree(
        root,
        &[("040000", b"padded", &inner), ("0100644", b"zero", &file)],
    );
    commit_tree(
        root,
        "refs/heads/odd",
        &tree,
        Some(&git(root, &["rev-parse", "HEAD"])),
    );
    git(root, &["tag", "v1"]);
    write(root, "message", b"caf\xe9\n");
    git(
        root,
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            "message",
        ],
    );
    std::fs::remove_file(root.join("message")).unwrap();
    import(root).await;
}

#[tokio::test]
async fn ids_survive() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    corpus(root).await;
    write(root, "f.txt", "a later commit\n");
    commit_all(root, "later");
    reimport(root).await;

    let migrated = run(root).await.unwrap();

    assert_eq!(migrated.unresolved_commits, []);
    assert_eq!(migrated.unresolved_trees, Vec::<String>::new());
    assert_eq!(migrated.conflicted_commits, 0);
    assert_eq!(migrated.lfs_pointers, 1);
    assert_ids_resolve(root);
    let source = dump(&root.join(".jj/repo")).await;
    assert_eq!(dump(&staging(root)).await, source);
    assert!(source.len() > 2, "the fixture has a history of operations");

    // As the swap will leave it: the staging directory opens as a Reef repository.
    std::fs::rename(root.join(".jj/repo"), root.join(".jj/git-repo")).unwrap();
    std::fs::rename(staging(root), root.join(".jj/repo")).unwrap();
    let repo = Repo::open(root, &settings()).await.unwrap();
    assert_eq!(repo.backend_kind(), BackendKind::Reef);
    assert_eq!(repo.op_log(100).await.unwrap().len(), source.len() + 1);
}

// Two processes published from one operation, and nothing has merged the heads yet.
#[tokio::test]
async fn two_operation_heads_stay_two() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_history(root, &[]);
    import(root).await;
    let source = loader(&root.join(".jj/repo"));
    let heads = source.op_heads_store().get_op_heads().await.unwrap();
    let head = source.load_operation(&heads[0]).await.unwrap();
    let repo = source.load_at(&head).await.unwrap();
    let commit = repo.view().heads().iter().next().unwrap().clone();
    for name in ["one", "two"] {
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.clone()));
        tx.commit(name).await.unwrap();
    }
    assert_eq!(
        source.op_heads_store().get_op_heads().await.unwrap().len(),
        2
    );

    run(root).await.unwrap();

    let staged = loader(&staging(root));
    assert_eq!(
        staged.op_heads_store().get_op_heads().await.unwrap().len(),
        2
    );
    assert_eq!(
        dump(&staging(root)).await,
        dump(&root.join(".jj/repo")).await
    );
}

// A mode of no entry type cannot be kept in `git_mode`, so git's id of the tree cannot be
// recomputed: the pair is a claim, and the old id is counted as one that will not resolve.
#[tokio::test]
async fn claims_stay_claims() {
    for mode in ["140000", "1100644"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_history(root, &[]);
        let file = blob(root, b"odd\n");
        let inner = raw_tree(root, &[("100644", b"f", &file)]);
        let id = if mode == "140000" { &inner } else { &file };
        let tree = raw_tree(root, &[(mode, b"odd", id)]);
        let head = git(root, &["rev-parse", "HEAD"]);
        let odd = commit_tree(root, "refs/heads/odd", &tree, Some(&head));
        import(root).await;

        let migrated = run(root)
            .await
            .unwrap_or_else(|error| panic!("{mode}: {error}"));

        let cache = staged_cache(root);
        for (kind, id) in [(MapKind::Tree, &tree), (MapKind::Commit, &odd)] {
            assert_eq!(
                cache.git_map().to_reef(kind, &oid(id)).unwrap(),
                None,
                "{mode}"
            );
        }
        let claims = cache.git_map().claims(MapKind::Tree, &oid(&tree)).unwrap();
        assert_ne!(claims, [], "{mode}");
        assert_eq!(
            migrated.unresolved_trees,
            std::slice::from_ref(&tree),
            "{mode}"
        );
        assert_eq!(migrated.unresolved_commits.len(), 1, "{mode}");
        assert_eq!(migrated.unresolved_commits[0].as_str(), odd, "{mode}");
    }
}

/// What a migration of one unusual source must do.
enum Expect {
    Converts,
    Shallow,
    Replaced,
    Missing(&'static str),
    Corrupt,
    Unrepresentable(&'static str),
    Unsupported(&'static str),
    Workspace(&'static str),
}

fn loose(root: &Path, id: &str) -> PathBuf {
    root.join(".git/objects").join(&id[..2]).join(&id[2..])
}

fn odd_commit(root: &Path, entries: &[(&str, &[u8], &str)]) {
    let tree = raw_tree(root, entries);
    let head = git(root, &["rev-parse", "HEAD"]);
    commit_tree(root, "refs/heads/odd", &tree, Some(&head));
}

/// What the named source has before jj first reads it.
fn before_import(dir: &Path, root: &Path, name: &str) {
    let file = blob(root, b"blob\n");
    match name {
        "non-UTF-8 name" => odd_commit(root, &[("100644", b"caf\xe9", &file)]),
        "entry named .." => odd_commit(root, &[("100644", b"..", &file)]),
        "symlink not UTF-8" => {
            let target = blob(root, b"caf\xe9");
            odd_commit(root, &[("120000", b"l", &target)]);
        }
        "symlink too long" => {
            let target = blob(root, &vec![b'a'; 65_536]);
            odd_commit(root, &[("120000", b"l", &target)]);
        }
        "tree over 16 MiB" => {
            let names: Vec<String> = (0..80_000).map(|n| format!("{n:0>200}")).collect();
            let entries: Vec<(&str, &[u8], &str)> = names
                .iter()
                .map(|name| ("100644", name.as_bytes(), file.as_str()))
                .collect();
            odd_commit(root, &entries);
        }
        "commit over 16 MiB" => {
            write(dir, "message", "x".repeat(17 << 20));
            let message = dir.join("message");
            let message = message.to_str().unwrap();
            let commit = git(
                root,
                &["commit-tree", "-F", message, "-p", "HEAD", "HEAD^{tree}"],
            );
            git(root, &["update-ref", "refs/heads/long", &commit]);
        }
        "case-colliding names" => {
            odd_commit(root, &[("100644", b"A", &file), ("100644", b"a", &file)]);
        }
        "grafts file" => {
            let head = git(root, &["rev-parse", "HEAD"]);
            write(root, ".git/info/grafts", format!("{head}\n"));
        }
        _ => {}
    }
}

/// Records a working copy for the workspace `name`, which no directory is known for.
async fn name_a_workspace(root: &Path, name: &str) {
    let source = loader(&root.join(".jj/repo"));
    let heads = source.op_heads_store().get_op_heads().await.unwrap();
    let head = source.load_operation(&heads[0]).await.unwrap();
    let repo = source.load_at(&head).await.unwrap();
    let commit = repo.view().heads().iter().next().unwrap().clone();
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_wc_commit(WorkspaceNameBuf::from(name.to_owned()), commit)
        .unwrap();
    tx.commit("name a workspace").await.unwrap();
}

/// Builds the named source at `dir/repo`, imported.
async fn unusual(dir: &Path, name: &str) -> PathBuf {
    let root = dir.join("repo");
    let upstream = dir.join("upstream");
    match name {
        "shallow" | "partial clone" => {
            git_history(&upstream, &[]);
            git(&upstream, &["config", "uploadpack.allowFilter", "true"]);
            let url = format!("file://{}", upstream.display());
            let flag = if name == "shallow" {
                "--depth=1"
            } else {
                "--filter=blob:none"
            };
            git(dir, &["clone", "-q", flag, &url, "repo"]);
        }
        "sha256" => git_history(&root, &["--object-format=sha256"]),
        _ => git_history(&root, &[]),
    }
    before_import(dir, &root, name);
    import(&root).await;
    // What goes wrong after jj has the history.
    match name {
        "replaced commit" => {
            let old = git(&root, &["rev-parse", "HEAD~1"]);
            let tree = format!("{old}^{{tree}}");
            let made = git(&root, &["commit-tree", "-m", "replaced", &tree]);
            git(&root, &["replace", &old, &made]);
        }
        "replaced file" => {
            let old = git(&root, &["rev-parse", "HEAD:f.txt"]);
            let file = blob(&root, b"blob\n");
            git(&root, &["replace", &old, &file]);
        }
        "missing file" => {
            let old = git(&root, &["rev-parse", "HEAD~1:f.txt"]);
            std::fs::remove_file(loose(&root, &old)).unwrap();
        }
        "missing commit" => {
            // Named by the operations before the abandon, and by no view now.
            write(&root, "f.txt", "gone\n");
            let gone = commit_all(&root, "gone");
            reimport(&root).await;
            git(&root, &["reset", "-q", "--hard", "HEAD~1"]);
            reimport(&root).await;
            std::fs::remove_file(loose(&root, &gone)).unwrap();
        }
        "another file's bytes" => {
            let one = git(&root, &["rev-parse", "HEAD~1:f.txt"]);
            let other = git(&root, &["rev-parse", "HEAD~2:f.txt"]);
            std::fs::remove_file(loose(&root, &one)).unwrap();
            std::fs::copy(loose(&root, &other), loose(&root, &one)).unwrap();
        }
        // jj's git backend rebuilds its extras as it reads, which writes.
        "extras lost" => {
            for dir in ["extra/heads", "extra"] {
                for entry in std::fs::read_dir(root.join(".jj/repo/store").join(dir)).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_file() {
                        std::fs::remove_file(path).unwrap();
                    }
                }
            }
        }
        "workspace with no directory" => name_a_workspace(&root, "elsewhere").await,
        "working copy unreadable" => {
            std::fs::remove_file(root.join(".jj/working_copy/tree_state")).unwrap();
        }
        "another op store" => write(&root, ".jj/repo/op_store/type", "other"),
        "kept git backend" => std::fs::create_dir(root.join(".jj/repo.git-backend")).unwrap(),
        "symlinked repo" => {
            std::fs::rename(root.join(".jj/repo"), root.join(".jj/real-repo")).unwrap();
            std::os::unix::fs::symlink("real-repo", root.join(".jj/repo")).unwrap();
        }
        _ => {}
    }
    root
}

#[tokio::test]
async fn unusual_sources() {
    use Expect::{
        Converts, Corrupt, Missing, Replaced, Shallow, Unrepresentable, Unsupported, Workspace,
    };
    let cases = [
        ("plain", Converts),
        ("sha256", Converts),
        ("grafts file", Converts),
        ("extras lost", Converts),
        ("case-colliding names", Converts),
        ("shallow", Shallow),
        ("partial clone", Missing("f.txt")),
        ("missing file", Missing("f.txt")),
        ("missing commit", Missing("named by operation")),
        ("replaced commit", Replaced),
        ("replaced file", Replaced),
        ("another file's bytes", Corrupt),
        ("non-UTF-8 name", Unrepresentable("is not UTF-8")),
        ("entry named ..", Unrepresentable("`..`")),
        ("symlink not UTF-8", Unrepresentable("symlink `l`")),
        ("symlink too long", Unrepresentable("65,535")),
        ("tree over 16 MiB", Unrepresentable("16 MiB")),
        ("commit over 16 MiB", Unrepresentable("16 MiB")),
        ("workspace with no directory", Workspace("elsewhere")),
        ("working copy unreadable", Workspace("cannot be read")),
        ("another op store", Unsupported("op_store/type")),
        ("kept git backend", Unsupported("repo.git-backend")),
        ("symlinked repo", Unsupported("symlinked")),
    ];
    let mut wrong = Vec::new();
    for (name, expect) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = unusual(dir.path(), name).await;
        let result = run(&root).await;
        let message = result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let ok = match (&expect, &result) {
            (Converts, Ok(_))
            | (Shallow, Err(MigrateError::Shallow))
            | (Replaced, Err(MigrateError::Replaced { .. }))
            | (Corrupt, Err(MigrateError::Corrupt { .. })) => true,
            (Missing(part), Err(MigrateError::Missing { .. }))
            | (Unrepresentable(part), Err(MigrateError::Unrepresentable { .. }))
            | (Unsupported(part), Err(MigrateError::Unsupported { .. }))
            | (Workspace(part), Err(MigrateError::Workspace { .. })) => message.contains(part),
            _ => false,
        };
        if !ok {
            wrong.push(format!("{name}: {result:?} {message}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Writes a git commit on `refs/heads/{name}` with `headers` after its committer line.
fn commit_with_headers(dir: &Path, root: &Path, name: &str, headers: &str) -> String {
    let tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let parent = git(root, &["rev-parse", "HEAD"]);
    let signature = "Reef Test <reef-test@example.com> 1700000000 +0100";
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor {signature}\ncommitter {signature}\n{headers}\n{name}\n"
    );
    write(dir, name, body);
    let file = dir.join(name);
    let id = git(
        root,
        &["hash-object", "-t", "commit", "-w", file.to_str().unwrap()],
    );
    git(root, &["update-ref", &format!("refs/heads/{name}"), &id]);
    id
}

/// Records `change_id` for the git commit `id` in jj's extras table, as jj does when it
/// writes or first reads a commit.
fn record_change_id(root: &Path, id: &str, change_id: [u8; 16]) {
    let table = TableStore::load(root.join(".jj/repo/store/extra"), 20);
    let mut entries = table.get_head().unwrap().start_mutation();
    // jj's extras message: field 4 is the change id, field 10 says trees are in the commit.
    let mut value = vec![0x22, 16];
    value.extend(change_id);
    value.extend([0x50, 1]);
    entries.add_entry(oid(id), value);
    table.save_table(entries).unwrap();
}

async fn change_id(loader: &RepoLoader, commit: &[u8]) -> Vec<u8> {
    let commit = CommitId::from_bytes(commit);
    let commit = loader.store().get_commit_async(&commit).await.unwrap();
    commit.change_id().to_bytes()
}

// ADR 0130: the change id is the `change-id` header's when that is valid, and otherwise one
// made from the commit id. An id jj has recorded wins, and it is the one people see.
#[tokio::test]
async fn change_ids_survive_and_their_commits_pair() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    git_history(&root, &[]);
    let header = format!("change-id {}\n", "k".repeat(32));
    // jj writes the letters z to k for the digits 0 to f: sixteen bytes of 0xff are all k.
    let other = format!("change-id {}\n", "lm".repeat(16));
    let commits = [
        ("none", String::new(), None),
        ("invalid", "change-id not-a-change-id\n".to_owned(), None),
        ("valid", header, None),
        ("recorded-over-a-header", other, Some([7; 16])),
        ("recorded-with-none", String::new(), Some([9; 16])),
    ];
    let ids: Vec<String> = commits
        .iter()
        .map(|(name, headers, _)| commit_with_headers(dir.path(), &root, name, headers))
        .collect();
    let repo = Repo::init_in_git_repo(&root, &settings(), None)
        .await
        .unwrap();
    drop(repo);
    write(&root, ".jj/.gitignore", "/*\n");
    for ((_, _, recorded), id) in commits.iter().zip(&ids) {
        if let Some(change_id) = recorded {
            record_change_id(&root, id, *change_id);
        }
    }
    reimport(&root).await;

    let migrated = run(&root).await.unwrap();

    assert_eq!(migrated.unresolved_commits, []);
    let cache = staged_cache(&root);
    let source = loader(&root.join(".jj/repo"));
    let staged = loader(&staging(&root));
    for ((name, _, recorded), id) in commits.iter().zip(&ids) {
        let reef = cache
            .git_map()
            .to_reef(MapKind::Commit, &oid(id))
            .unwrap()
            .unwrap_or_else(|| panic!("{name}: the commit is not paired"));
        let wanted = change_id(&source, &oid(id)).await;
        assert_eq!(change_id(&staged, reef.as_bytes()).await, wanted, "{name}");
        match (*name, recorded) {
            (_, Some(recorded)) => assert_eq!(wanted, recorded, "{name}"),
            ("valid", None) => assert_eq!(wanted, [0xff; 16], "{name}"),
            (_, None) => assert_eq!(
                wanted,
                synthetic_change_id_from_git_commit_id(&CommitId::new(oid(id))).to_bytes(),
                "{name}"
            ),
        }
    }
}

// The staging directory outlives a run, and must not keep a setting the source has dropped.
#[tokio::test]
async fn a_rerun_drops_a_setting_the_source_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_history(root, &[]);
    import(root).await;
    write(root, ".jj/repo/config.toml", "[ui]\n");
    write(root, ".jj/repo/other", "not one of jj's\n");
    let migrated = run(root).await.unwrap();
    assert_eq!(migrated.not_carried, ["other"]);
    assert_eq!(
        std::fs::read(staging(root).join("config.toml")).unwrap(),
        b"[ui]\n"
    );
    std::fs::remove_file(root.join(".jj/repo/config.toml")).unwrap();

    run(root).await.unwrap();

    assert!(!staging(root).join("config.toml").exists());
}

// A commit git signed over SSH keeps a signature that verifies against what it signed.
#[tokio::test]
async fn a_signed_commit_still_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(made.success());
    let root = dir.path().join("repo");
    git_history(&root, &[]);
    write(&root, "f.txt", "signed\n");
    git(&root, &["add", "-A"]);
    let key = format!("user.signingkey={}", key.display());
    git(
        &root,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &key,
            "commit",
            "-qS",
            "-m",
            "signed",
        ],
    );
    let signed = git(&root, &["rev-parse", "HEAD"]);
    import(&root).await;

    run(&root).await.unwrap();

    let cache = staged_cache(&root);
    let reef = cache
        .git_map()
        .to_reef(MapKind::Commit, &oid(&signed))
        .unwrap()
        .unwrap();
    let loader = loader(&staging(&root));
    let id = CommitId::from_bytes(reef.as_bytes());
    let commit = loader.store().get_commit_async(&id).await.unwrap();
    let signature = commit
        .store_commit()
        .secure_sig
        .clone()
        .expect("a signature");
    let sig_file = dir.path().join("sig");
    std::fs::write(&sig_file, &signature.sig).unwrap();
    let mut verify = Command::new("ssh-keygen")
        .args(["-Y", "check-novalidate", "-n", "git", "-s"])
        .arg(&sig_file)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut verify.stdin.take().unwrap(), &signature.data).unwrap();
    assert!(
        verify.wait().unwrap().success(),
        "the signature does not verify"
    );
}

#[tokio::test]
async fn cancel_and_the_disk_floor_stop_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    corpus(root).await;
    let before = snapshot(root);

    let full = run_bounded(root, u64::MAX, &AtomicBool::new(false), &mut |_| {}).await;
    assert!(
        matches!(full, Err(MigrateError::LowDiskSpace { .. })),
        "{full:?}"
    );

    for stop_after in [Step::Objects, Step::Operations] {
        let cancel = AtomicBool::new(false);
        let stopped = run_bounded(root, 0, &cancel, &mut |progress| {
            if progress.step == stop_after && progress.done == progress.total {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .await;
        assert!(
            matches!(stopped, Err(MigrateError::Cancelled)),
            "{stopped:?}"
        );
        assert!(staging(root).join("store/reef/migration.sqlite3").is_file());
        assert!(!staging(root).join("source").exists());
    }
    assert_same_files(&before, root);
    run(root).await.unwrap();
    assert_eq!(
        dump(&staging(root)).await,
        dump(&root.join(".jj/repo")).await
    );
}

#[tokio::test]
async fn the_estimate_is_data() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    corpus(root).await;
    let before = snapshot(root);
    let estimate = estimate(root).unwrap();
    assert_same_files(&before, root);
    assert!(!staging(root).exists());
    assert!(estimate.git_objects > 0 && estimate.git_raw > 0);
    assert!(estimate.op_store > 0 && estimate.free > 0);
    assert_eq!(
        estimate.required_free(7),
        4 * estimate.git_objects + estimate.op_store + 7
    );
}

type Row = (u8, Vec<u8>, Vec<u8>, bool);

/// The record's rows.
fn rows(root: &Path) -> Vec<Row> {
    let record = staging(root).join("store/reef/migration.sqlite3");
    let conn = rusqlite::Connection::open(record).unwrap();
    let mut statement = conn
        .prepare("SELECT kind, git_id, reef_id, checked FROM converted ORDER BY kind, git_id")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// The record's rows, and the operation heads of the staging repository.
async fn result_of(root: &Path) -> (Vec<Row>, Vec<OperationId>) {
    let mut heads = loader(&staging(root))
        .op_heads_store()
        .get_op_heads()
        .await
        .unwrap();
    heads.sort();
    (rows(root), heads)
}

/// Every row of the record names an object the store holds, however the run ended.
fn assert_rows_have_objects(root: &Path) {
    if !staging(root).join("store/reef/migration.sqlite3").is_file() {
        return;
    }
    let cache = staged_cache(root);
    for (_, _, reef, _) in rows(root) {
        let reef = ObjectId::from_bytes(&reef).unwrap();
        assert!(
            reef == ObjectId::EMPTY_TREE || cache.get(&reef).unwrap().is_some(),
            "the record names {}, which is not saved",
            reef.hex()
        );
    }
}

#[tokio::test]
#[ignore = "child helper spawned by a_killed_run_resumes"]
async fn child_migration() {
    let Ok(root) = std::env::var("REEF_MIGRATE_ROOT") else {
        return;
    };
    let result = run_bounded(Path::new(&root), 0, &AtomicBool::new(false), &mut |_| {}).await;
    panic!("the migration returned without aborting: {result:?}");
}

#[tokio::test]
async fn a_killed_run_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    corpus(root).await;
    // Two batches of objects, so a kill can fall between them.
    for n in 0..1_200 {
        write(root, &format!("many/{n}"), format!("{n}\n"));
    }
    commit_all(root, "many files");
    reimport(root).await;
    run(root).await.unwrap();
    let wanted = result_of(root).await;
    let wanted_dump = dump(&staging(root)).await;
    let before = snapshot(root);

    for point in [
        "ScratchReady",
        "ObjectsFlushed",
        "ObjectsFlushed:2",
        "BatchRecorded",
        "BatchRecorded:2",
        "OperationWritten",
        "OperationWritten:2",
        "ReadingBack",
    ] {
        std::fs::remove_dir_all(staging(root)).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_migration", "--ignored", "--nocapture"])
            .env("REEF_MIGRATE_ROOT", root)
            .env("REEF_MIGRATE_ABORT", point)
            .output()
            .unwrap();
        assert!(
            std::os::unix::process::ExitStatusExt::signal(&child.status).is_some(),
            "{point}: the child was not killed: {}",
            String::from_utf8_lossy(&child.stdout)
        );
        assert_same_files(&before, root);
        assert_rows_have_objects(root);

        run(root)
            .await
            .unwrap_or_else(|error| panic!("{point}: {error}"));

        assert!(result_of(root).await == wanted, "{point}: another result");
        assert_eq!(dump(&staging(root)).await, wanted_dump, "{point}");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir(&to).unwrap();
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[tokio::test]
async fn a_damaged_and_a_removed_object_are_converted_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_history(root, &[]);
    write(root, "dir/damaged", "one file\n".repeat(100));
    write(root, "dir/removed", "another file\n".repeat(100));
    commit_all(root, "two files");
    import(root).await;
    run(root).await.unwrap();

    let reef = |path: &str| {
        let git_id = git(root, &["rev-parse", &format!("HEAD:{path}")]);
        staged_cache(root)
            .git_map()
            .to_reef(MapKind::File, &oid(&git_id))
            .unwrap()
            .unwrap()
    };
    let (damaged, removed) = (reef("dir/damaged"), reef("dir/removed"));
    let dir_tree = oid(&git(root, &["rev-parse", "HEAD:dir"]));
    let tree = staged_cache(root)
        .git_map()
        .to_reef(MapKind::Tree, &dir_tree)
        .unwrap()
        .unwrap();
    let store = staging(root).join("store/reef");
    {
        let index = rusqlite::Connection::open(store.join("index.sqlite3")).unwrap();
        let (pack, end): (String, i64) = index
            .query_row(
                "SELECT name, offset + stored FROM objects JOIN packs USING (pack) WHERE id = ?1",
                [damaged.as_bytes().as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let pack = std::fs::read_dir(store.join("packs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(&pack)
            })
            .expect("the pack");
        let mut bytes = std::fs::read(&pack).unwrap();
        bytes[usize::try_from(end - 1).unwrap()] ^= 0xff;
        std::fs::write(&pack, bytes).unwrap();
        for id in [removed, tree] {
            let rows = index
                .execute(
                    "DELETE FROM objects WHERE id = ?1",
                    [id.as_bytes().as_slice()],
                )
                .unwrap();
            assert_eq!(rows, 1);
        }
        // The record still says the tree's pair was checked. Only `git_map` grants it.
        let rows = index
            .execute(
                "DELETE FROM git_map WHERE reef_id = ?1",
                [tree.as_bytes().as_slice()],
            )
            .unwrap();
        assert_eq!(rows, 1);
    }
    // Reading a damaged object drops its row, so prove the damage on a copy.
    let copy = tempfile::tempdir().unwrap();
    copy_dir(&store, copy.path());
    let cache = ObjectCache::init(copy.path()).unwrap();
    assert_eq!(cache.get(&damaged).unwrap(), None);
    assert_eq!(cache.get(&removed).unwrap(), None);
    assert_eq!(cache.get(&tree).unwrap(), None);

    run(root).await.unwrap();

    let cache = staged_cache(root);
    assert!(cache.get(&damaged).unwrap().is_some());
    assert!(cache.get(&removed).unwrap().is_some());
    assert!(cache.get(&tree).unwrap().is_some());
    assert_eq!(
        cache.git_map().to_reef(MapKind::Tree, &dir_tree).unwrap(),
        Some(tree),
        "the pair is not granted again"
    );
}

// `git_map` keeps the first pairing, whose object need not be here: a run that reaches
// another object for the same git id stops instead of using it.
#[tokio::test]
async fn an_earlier_pairing_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_history(root, &[]);
    import(root).await;
    run(root).await.unwrap();
    let head = git(root, &["rev-parse", "HEAD"]);
    let other = ObjectId::of(b"another object");
    let index = rusqlite::Connection::open(staging(root).join("store/reef/index.sqlite3")).unwrap();
    let rows = index
        .execute(
            "UPDATE git_map SET reef_id = ?1 WHERE git_id = ?2",
            rusqlite::params![other.as_bytes().as_slice(), oid(&head)],
        )
        .unwrap();
    assert_eq!(rows, 1);
    drop(index);

    let refused = run(root).await;

    let Err(MigrateError::StalePairing { git, kept }) = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!((git, kept), (&head, &other.hex()));
}

/// Runs the `jj` CLI in `dir`, or returns false when none at jj-lib's minor or the one
/// before is on `PATH`.
#[allow(clippy::print_stdout, reason = "a skipped CLI check says so")]
fn jj_available() -> bool {
    let Ok(output) = Command::new("jj").arg("--version").output() else {
        println!("skipped: no jj CLI");
        return false;
    };
    let version = String::from_utf8_lossy(&output.stdout).into_owned();
    let minor = |version: &str| version.split('.').nth(1)?.parse::<u64>().ok();
    let found = minor(&version);
    let wanted = minor(reef_lib::jj::JJ_LIB_VERSION);
    let supported = matches!((found, wanted), (Some(found), Some(wanted)) if found == wanted || found + 1 == wanted);
    if !supported {
        println!("skipped: jj CLI is {version:?}");
    }
    supported
}

fn jj(dir: &Path, config: &Path, args: &[&str]) -> String {
    let output = Command::new("jj")
        .args(args)
        .current_dir(dir)
        .env("JJ_CONFIG", config)
        .env("JJ_USER", "Reef Test")
        .env("JJ_EMAIL", "reef-test@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "jj {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// What the `jj` CLI leaves behind: hidden commits, a conflict of three sides, a second
// workspace and an operation log with an undo in it.
#[tokio::test]
async fn a_repository_jj_made() {
    if !jj_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jj.toml");
    std::fs::write(&config, "").unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let jj = |args: &[&str]| jj(&root, &config, args);
    jj(&["git", "init", "--colocate"]);
    write(&root, "f", "base\n");
    jj(&["commit", "-m", "base"]);
    jj(&["bookmark", "create", "base", "-r", "@-"]);
    for side in ["a", "b", "c"] {
        jj(&["new", "base", "-m", side]);
        write(&root, "f", format!("{side}\n"));
        jj(&["bookmark", "create", side, "-r", "@"]);
    }
    // Rewritten twice: two hidden commits.
    jj(&["describe", "-m", "c, again"]);
    jj(&["describe", "-m", "c, once more"]);
    jj(&["new", "a", "b", "c", "-m", "merge"]);
    jj(&["bookmark", "create", "merge", "-r", "@"]);
    jj(&["new", "merge", "-m", "on the conflict"]);
    let second = dir.path().join("second");
    jj(&["workspace", "add", second.to_str().unwrap()]);
    jj(&["describe", "-m", "to be undone"]);
    jj(&["undo"]);

    let migrated = run(&root).await.unwrap();

    assert!(migrated.conflicted_commits > 0, "{migrated:?}");
    assert!(migrated.unresolved_commits.len() >= migrated.conflicted_commits);
    let source = dump(&root.join(".jj/repo")).await;
    assert_eq!(dump(&staging(&root)).await, source);
    let staged = loader(&staging(&root));
    let heads = staged.op_heads_store().get_op_heads().await.unwrap();
    let head = staged.load_operation(&heads[0]).await.unwrap();
    let repo = staged.load_at(&head).await.unwrap();
    let merge = repo
        .view()
        .get_local_bookmark(RefName::new("merge"))
        .as_normal()
        .expect("the merge bookmark")
        .clone();
    let merge = staged.store().get_commit_async(&merge).await.unwrap();
    let terms = merge.store_commit().root_tree.iter().count();
    assert!(terms >= 5, "three sides are five terms, not {terms}");
    let map = jj_lib::simple_workspace_store::SimpleWorkspaceStore::load(
        &staging(&root).join("workspace_store/reef"),
    )
    .unwrap();
    for (name, dir) in [("default", &root), ("second", &second)] {
        let name = WorkspaceNameBuf::from(name.to_owned());
        let path = jj_lib::workspace_store::WorkspaceStore::get_workspace_path(&map, &name)
            .unwrap()
            .unwrap_or_else(|| panic!("{name:?} has no recorded directory"));
        assert_eq!(
            path.canonicalize().unwrap(),
            dir.canonicalize().unwrap(),
            "{name:?}"
        );
    }
}

// The old version of a rewritten commit, which no operation names any more and git has
// pruned: the commit migrates without it.
#[tokio::test]
async fn a_pruned_predecessor_is_left_out() {
    if !jj_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jj.toml");
    std::fs::write(&config, "").unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let jj = |args: &[&str]| jj(&root, &config, args);
    jj(&["git", "init", "--colocate"]);
    write(&root, "f", "base\n");
    let id: &[&str] = &["log", "--no-graph", "-r", "@", "-T", "commit_id"];
    jj(&["describe", "-m", "first"]);
    let old = jj(id);
    jj(&["describe", "-m", "second"]);
    let new = jj(id);
    // The operation that rewrote it names both, so it goes too, behind a later one.
    jj(&["bookmark", "create", "kept"]);
    jj(&["op", "abandon", "..@-"]);
    std::fs::remove_file(loose(&root, &old)).unwrap();

    run(&root).await.unwrap();

    let cache = staged_cache(&root);
    let reef = cache
        .git_map()
        .to_reef(MapKind::Commit, &oid(&new))
        .unwrap()
        .unwrap();
    let bytes = cache.get(&reef).unwrap().unwrap();
    let Ok(Object::Commit(commit)) = decode(&bytes) else {
        panic!("{new} is paired with no commit");
    };
    assert_eq!(commit.predecessors, []);
}
