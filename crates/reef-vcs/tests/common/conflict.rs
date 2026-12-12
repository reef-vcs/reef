//! Conflicts made outside the daemon, as a user's `jj rebase` would (R3.25).

use std::path::Path;
use std::sync::Arc;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};

/// The repository at `root`, loaded at its head.
fn load(root: &Path) -> Arc<ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = reef_daemon::testing::test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

/// `commit` rebased onto `onto`, recorded as a rewrite; the new commit's
/// id.
pub(crate) fn rebase(root: &Path, commit: &str, onto: &str) -> String {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let old = pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(commit).unwrap()))
        .unwrap();
    let new = pollster::block_on(jj_lib::rewrite::rebase_commit(
        tx.repo_mut(),
        old.clone(),
        vec![CommitId::try_from_hex(onto).unwrap()],
    ))
    .unwrap();
    tx.repo_mut()
        .set_rewritten_commit(old.id().clone(), new.id().clone());
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("rebase")).unwrap();
    new.id().hex()
}

/// The repository's working-copy commit, in hex.
pub(crate) fn head(root: &Path) -> String {
    load(root)
        .view()
        .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
        .unwrap()
        .hex()
}

/// A child of `parent` holding `files`, each written to `Some(text)` or
/// deleted with `None`, outside the daemon; its id.
pub(crate) fn commit_with(root: &Path, parent: &str, files: &[(&str, Option<&str>)]) -> String {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::repo_path::RepoPathBuf;
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let parent =
        pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(parent).unwrap()))
            .unwrap();
    let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(parent.tree());
    for (file, text) in files {
        let path = RepoPathBuf::from_internal_string(*file).unwrap();
        match text {
            Some(text) => {
                let id = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
                builder.set_or_remove(
                    path,
                    Some(TreeValue::File {
                        id,
                        executable: false,
                        copy_id: CopyId::placeholder(),
                    }),
                );
            }
            None => builder.set_or_remove(path, None),
        }
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![parent.id().clone()], tree)
            .set_description("outside")
            .write(),
    )
    .unwrap();
    pollster::block_on(tx.commit("outside")).unwrap();
    commit.id().hex()
}

/// Bookmark `name` set to `commit` outside the daemon.
pub(crate) fn bookmark(root: &Path, name: &str, commit: &str) {
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    let repo = load(root);
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new(name),
        RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
    );
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}
