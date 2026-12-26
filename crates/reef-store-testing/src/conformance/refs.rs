//! The `update_refs_needs_complete` case (ADR 0127 decisions 9 and 12).

use reef_api::store::v1;
use reef_objects::ObjectId;

use crate::conformance::fixtures;
use crate::conformance::limits;
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, ok};

fn bookmark(name: &str) -> v1::Ref {
    v1::Ref {
        name: Some(v1::r#ref::Name::Bookmark(name.to_owned())),
    }
}

fn change_ref(change_id: &str) -> v1::Ref {
    v1::Ref {
        name: Some(v1::r#ref::Name::ChangeId(change_id.to_owned())),
    }
}

fn update(
    reference: v1::Ref,
    expected: &str,
    new: &str,
    visibility: v1::Visibility,
) -> v1::RefUpdate {
    v1::RefUpdate {
        r#ref: Some(reference),
        expected_commit_id: expected.to_owned(),
        new_commit_id: new.to_owned(),
        visibility: i32::from(visibility),
    }
}

async fn update_refs(
    suite: &Suite,
    repo: &str,
    updates: Vec<v1::RefUpdate>,
) -> Result<v1::UpdateRefsResponse, tonic::Status> {
    suite
        .update_refs(
            &suite.tokens.write,
            v1::UpdateRefsRequest {
                repository: repo.to_owned(),
                updates,
                description: String::new(),
                agent: String::new(),
            },
        )
        .await
}

fn lines(value: &str) -> Vec<&str> {
    value.split('\n').filter(|line| !line.is_empty()).collect()
}

/// `update_refs_needs_complete`: a ref needs a COMPLETE closure, the
/// metadata is capped at 20, and the already-applied rule includes
/// visibility.
pub(crate) async fn update_refs_needs_complete(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("refs", "main").await?;
    let write = &suite.tokens.write;
    let read = &suite.tokens.read;

    // A commit over 25 absent trees: OBJECTS_MISSING lists at most 20.
    let missing_trees: Vec<ObjectId> = (0..25)
        .map(|index| ObjectId::of(format!("absent tree {index}").as_bytes()))
        .collect();
    let (many_missing, many_missing_enc) =
        fixtures::commit_with_trees(vec![ObjectId::ROOT_COMMIT], missing_trees, [4u8; 16]);
    let put = ok(
        "PutObjects of a commit with 25 absent trees",
        suite
            .put_objects(write, &repo.id, vec![many_missing_enc], Vec::new())
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present)],
        format!("the commit is {:?}, not PRESENT", put.states),
    )?;
    let detail = expect_error(
        "UpdateRefs to a commit whose closure has 25 missing trees",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                bookmark("many-missing"),
                "",
                &many_missing.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::OBJECTS_MISSING,
    )?;
    let missing_lines = lines(detail.metadata.get("missing").map_or("", String::as_str));
    ensure(
        missing_lines.len() == limits::MAX_METADATA_ENTRIES,
        format!(
            "missing metadata has {} entries, not {}",
            missing_lines.len(),
            limits::MAX_METADATA_ENTRIES
        ),
    )?;
    ensure(
        detail.metadata.get("missing_count").map(String::as_str) == Some("25"),
        format!(
            "missing_count is {:?}",
            detail.metadata.get("missing_count")
        ),
    )?;
    ensure(
        detail.metadata.contains_key("invalid"),
        format!(
            "OBJECTS_MISSING metadata lacks invalid: {:?}",
            detail.metadata
        ),
    )?;

    // A tree with 21 present symlinks where files belong: the invalid list
    // is capped at 20 too.
    let mut symlinks = Vec::new();
    let mut symlink_entries = Vec::new();
    let mut symlink_objects = Vec::new();
    let names: Vec<String> = (0..21).map(|index| format!("s{index:02}")).collect();
    for (index, name) in names.iter().enumerate() {
        let (id, encoding) = fixtures::symlink(format!("target {index}").as_bytes());
        symlinks.push(id);
        symlink_objects.push(encoding);
        symlink_entries.push(fixtures::file_entry(name.as_str(), id, false, 1));
    }
    let (bad_tree, bad_tree_enc) = fixtures::tree(symlink_entries);
    let (bad_commit, bad_commit_enc) =
        fixtures::commit(vec![ObjectId::ROOT_COMMIT], bad_tree, [5u8; 16]);
    ok(
        "PutObjects of symlinks, tree and commit",
        suite
            .put_objects(
                write,
                &repo.id,
                symlink_objects
                    .into_iter()
                    .chain([bad_tree_enc, bad_commit_enc])
                    .collect(),
                Vec::new(),
            )
            .await,
    )?;
    let detail = expect_error(
        "UpdateRefs to a commit with 21 invalid entries",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                bookmark("many-invalid"),
                "",
                &bad_commit.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::OBJECTS_MISSING,
    )?;
    let invalid_lines = lines(detail.metadata.get("invalid").map_or("", String::as_str));
    ensure(
        invalid_lines.len() == limits::MAX_METADATA_ENTRIES,
        format!(
            "invalid metadata has {} entries, not {}",
            invalid_lines.len(),
            limits::MAX_METADATA_ENTRIES
        ),
    )?;
    ensure(
        detail.metadata.get("missing_count").map(String::as_str) == Some("0"),
        format!(
            "missing_count is {:?}, not 0",
            detail.metadata.get("missing_count")
        ),
    )?;

    // Two complete commits for the move tests.
    let (first_commit, first_enc) = fixtures::empty_commit(0x61);
    let (second_commit, second_enc) = fixtures::empty_commit(0x62);
    ok(
        "PutObjects of two complete commits",
        suite
            .put_objects(write, &repo.id, vec![first_enc, second_enc], Vec::new())
            .await,
    )?;
    // REF_MOVED lists at most 20 and reports moved_count.
    let updates: Vec<v1::RefUpdate> = (0..25)
        .map(|index| {
            update(
                bookmark(&format!("b{index:02}")),
                "",
                &first_commit.hex(),
                v1::Visibility::Unspecified,
            )
        })
        .collect();
    ok(
        "UpdateRefs creating 25 bookmarks",
        update_refs(suite, &repo.id, updates).await,
    )?;
    let updates: Vec<v1::RefUpdate> = (0..25)
        .map(|index| {
            update(
                bookmark(&format!("b{index:02}")),
                "",
                &second_commit.hex(),
                v1::Visibility::Unspecified,
            )
        })
        .collect();
    let detail = expect_error(
        "UpdateRefs with 25 failed expectations",
        update_refs(suite, &repo.id, updates).await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::REF_MOVED,
    )?;
    let moved_lines = lines(detail.metadata.get("moved").map_or("", String::as_str));
    ensure(
        moved_lines.len() == limits::MAX_METADATA_ENTRIES,
        format!(
            "moved metadata has {} entries, not {}",
            moved_lines.len(),
            limits::MAX_METADATA_ENTRIES
        ),
    )?;
    ensure(
        detail.metadata.get("moved_count").map(String::as_str) == Some("25"),
        format!("moved_count is {:?}", detail.metadata.get("moved_count")),
    )?;

    // CHANGE_ID_MISMATCH.
    let (mismatch_commit, mismatch_enc) = fixtures::empty_commit(0x22);
    ok(
        "PutObjects of a commit carrying another change id",
        suite
            .put_objects(write, &repo.id, vec![mismatch_enc], Vec::new())
            .await,
    )?;
    expect_error(
        "UpdateRefs of a change ref naming another change id",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                change_ref(&"11".repeat(16)),
                "",
                &mismatch_commit.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::CHANGE_ID_MISMATCH,
    )?;

    // A call whose updates already hold records nothing.
    let retry = vec![update(
        bookmark("retry"),
        "",
        &first_commit.hex(),
        v1::Visibility::Unspecified,
    )];
    let one = ok(
        "first UpdateRefs",
        update_refs(suite, &repo.id, retry.clone()).await,
    )?;
    ensure(one.operation.is_some(), "the first update recorded nothing")?;
    let two = ok(
        "repeated UpdateRefs",
        update_refs(suite, &repo.id, retry).await,
    )?;
    ensure(
        two.operation.is_none() && two.head_sequence == one.head_sequence,
        "an already-applied UpdateRefs recorded an operation",
    )?;

    // A visibility-only update is recorded.
    let change_id = "cc".repeat(16);
    let (change_commit, change_enc) = fixtures::empty_commit(0xcc);
    ok(
        "PutObjects of the change commit",
        suite
            .put_objects(write, &repo.id, vec![change_enc], Vec::new())
            .await,
    )?;
    let created = ok(
        "UpdateRefs creating a private change ref",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                change_ref(&change_id),
                "",
                &change_commit.hex(),
                v1::Visibility::Private,
            )],
        )
        .await,
    )?;
    let Some(created_op) = created.operation else {
        return Err(CaseError::failed(
            "creating a private change ref recorded no operation",
        ));
    };
    ensure(
        created_op
            .ref_changes
            .first()
            .is_some_and(|change| change.visibility == i32::from(v1::Visibility::Private)),
        format!(
            "the created ref's visibility is {:?}",
            created_op.ref_changes
        ),
    )?;
    let toggled = ok(
        "UpdateRefs changing only the visibility",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                change_ref(&change_id),
                &change_commit.hex(),
                &change_commit.hex(),
                v1::Visibility::Shared,
            )],
        )
        .await,
    )?;
    let Some(toggled_op) = toggled.operation else {
        return Err(CaseError::failed(
            "a visibility-only update recorded nothing",
        ));
    };
    ensure(
        toggled_op.sequence > created_op.sequence,
        "the visibility-only update did not advance the sequence",
    )?;
    ensure(
        toggled_op
            .ref_changes
            .first()
            .is_some_and(|change| change.visibility == i32::from(v1::Visibility::Shared)),
        format!(
            "the visibility-only change recorded {:?}",
            toggled_op.ref_changes
        ),
    )?;
    let listed = ok(
        "ListRefs after the visibility-only update",
        suite
            .list_refs(
                read,
                v1::ListRefsRequest {
                    repository: repo.id.clone(),
                    change_ids: vec![change_id.clone()],
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.refs.len() == 1 && listed.refs[0].visibility == i32::from(v1::Visibility::Shared),
        format!("the change ref reads {:?}", listed.refs),
    )?;
    // Repeating it with UNSPECIFIED visibility matches any and records nothing.
    let repeated = ok(
        "UpdateRefs with UNSPECIFIED visibility already holding",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                change_ref(&change_id),
                "",
                &change_commit.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
    )?;
    ensure(
        repeated.operation.is_none(),
        "an already-applied UNSPECIFIED visibility update recorded an operation",
    )?;

    // A bookmark name may contain `/` (feature/x).
    let slash = ok(
        "UpdateRefs of a slash-separated bookmark",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                bookmark("feature/x"),
                "",
                &first_commit.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
    )?;
    ensure(
        slash.operation.is_some(),
        "UpdateRefs of feature/x recorded no operation",
    )?;

    // A commit whose parent is absent is not COMPLETE: UpdateRefs lists the
    // parent as missing, and accepts it once the parent arrives.
    let (parent_id, parent_enc) = fixtures::empty_commit(0x71);
    let (child_id, child_enc) = fixtures::commit(vec![parent_id], ObjectId::EMPTY_TREE, [0x72; 16]);
    let put = ok(
        "PutObjects of a commit with an absent parent",
        suite
            .put_objects(write, &repo.id, vec![child_enc], Vec::new())
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present)],
        format!(
            "a commit with an absent parent is {:?}, not PRESENT",
            put.states
        ),
    )?;
    let detail = expect_error(
        "UpdateRefs to a commit with an absent parent",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                bookmark("absent-parent"),
                "",
                &child_id.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::OBJECTS_MISSING,
    )?;
    let missing_lines = lines(detail.metadata.get("missing").map_or("", String::as_str));
    ensure(
        missing_lines.contains(&parent_id.hex().as_str())
            && detail.metadata.get("missing_count").map(String::as_str) == Some("1"),
        format!(
            "OBJECTS_MISSING for an absent parent: {:?}",
            detail.metadata
        ),
    )?;
    ok(
        "PutObjects of the absent parent",
        suite
            .put_objects(write, &repo.id, vec![parent_enc], Vec::new())
            .await,
    )?;
    let states = ok(
        "CheckObjects after the absent parent arrives",
        suite
            .check_objects(write, &repo.id, vec![child_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Complete)],
        format!("the commit whose parent arrived is {states:?}"),
    )?;
    let accepted = ok(
        "UpdateRefs to the commit whose parent arrived",
        update_refs(
            suite,
            &repo.id,
            vec![update(
                bookmark("child"),
                "",
                &child_id.hex(),
                v1::Visibility::Unspecified,
            )],
        )
        .await,
    )?;
    ensure(
        accepted.operation.is_some(),
        "UpdateRefs to the complete child recorded no operation",
    )?;

    // A commit whose tree names a blob, or whose parent names a tree, lists
    // that object as invalid and never becomes COMPLETE.
    let (leaf_id, leaf_enc) = fixtures::blob(b"leaf");
    let (leaf_tree_id, leaf_tree_enc) =
        fixtures::tree(vec![fixtures::file_entry("a", leaf_id, false, 4)]);
    ok(
        "PutObjects of the valid leaf tree",
        suite
            .put_objects(write, &repo.id, vec![leaf_enc, leaf_tree_enc], Vec::new())
            .await,
    )?;
    let (blob_tree_commit, blob_tree_enc) =
        fixtures::commit(vec![ObjectId::ROOT_COMMIT], leaf_id, [0x73; 16]);
    let (tree_parent_commit, tree_parent_enc) =
        fixtures::commit(vec![leaf_tree_id], ObjectId::EMPTY_TREE, [0x74; 16]);
    let put = ok(
        "PutObjects of commits with wrong-kind edges",
        suite
            .put_objects(
                write,
                &repo.id,
                vec![blob_tree_enc, tree_parent_enc],
                Vec::new(),
            )
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present); 2],
        format!("wrong-kind commits are {:?}, not PRESENT", put.states),
    )?;
    for (bookmark_name, commit, invalid_id) in [
        ("blob-tree", blob_tree_commit, leaf_id),
        ("tree-parent", tree_parent_commit, leaf_tree_id),
    ] {
        let detail = expect_error(
            "UpdateRefs to a commit with a wrong-kind edge",
            update_refs(
                suite,
                &repo.id,
                vec![update(
                    bookmark(bookmark_name),
                    "",
                    &commit.hex(),
                    v1::Visibility::Unspecified,
                )],
            )
            .await,
            tonic::Code::FailedPrecondition,
            reef_api::v1::ErrorKind::Conflict,
            reef_api::error::OBJECTS_MISSING,
        )?;
        let invalid_lines = lines(detail.metadata.get("invalid").map_or("", String::as_str));
        ensure(
            invalid_lines.contains(&invalid_id.hex().as_str())
                && detail.metadata.get("missing_count").map(String::as_str) == Some("0"),
            format!(
                "OBJECTS_MISSING for a wrong-kind edge: {:?}",
                detail.metadata
            ),
        )?;
    }
    Ok(())
}
