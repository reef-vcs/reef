//! Cases about what a client may skip fetching and what it may forget: the
//! haves of a fetch, and `ConfirmObjects`.

use std::collections::BTreeSet;

use reef_api::store::v1;
use reef_objects::{Entry, EntryValue, ObjectId};

use crate::conformance::fixtures;
use crate::conformance::limits;
use crate::conformance::objects::{fetch_all_objects, ts_ms};
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, millis, need, ok};

/// The hold on each of `ids`, asked with the read token.
async fn holds(
    suite: &Suite,
    repository: &str,
    ids: &[ObjectId],
) -> Result<Vec<v1::ObjectHold>, CaseError> {
    let answer = ok(
        "ConfirmObjects",
        suite
            .confirm_objects(
                &suite.tokens.read,
                repository,
                ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
            )
            .await,
    )?;
    answer
        .holds
        .iter()
        .map(|hold| {
            need(
                v1::ObjectHold::try_from(*hold).ok(),
                format!("{hold} is not a hold"),
            )
        })
        .collect()
}

/// A commit of one file whose content is `content`, and the commit, tree and
/// blob ids with their encodings.
fn one_file_commit(content: &str) -> ([ObjectId; 3], Vec<Vec<u8>>) {
    let (blob_id, blob) = fixtures::blob(content.as_bytes());
    let (tree_id, tree) = fixtures::tree(vec![fixtures::file_entry(
        "a",
        blob_id,
        false,
        content.len() as u64,
    )]);
    let mut change = [0; 16];
    change.copy_from_slice(&blob_id.as_bytes()[..16]);
    let (commit_id, commit) = fixtures::commit(vec![ObjectId::ROOT_COMMIT], tree_id, change);
    ([commit_id, tree_id, blob_id], vec![blob, tree, commit])
}

/// Moves the bookmark `main` from `old` to `new`, either of which may be
/// absent.
async fn move_main(
    suite: &Suite,
    repository: &str,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
) -> Result<(), CaseError> {
    let hex = |id: Option<ObjectId>| id.map(|id| id.hex()).unwrap_or_default();
    ok(
        "UpdateRefs of main",
        suite
            .update_refs(
                &suite.tokens.write,
                v1::UpdateRefsRequest {
                    repository: repository.to_owned(),
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(v1::Ref {
                            name: Some(v1::r#ref::Name::Bookmark("main".to_owned())),
                        }),
                        expected_commit_id: hex(old),
                        new_commit_id: hex(new),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
    )?;
    Ok(())
}

/// Fails unless the store still holds and serves every one of `ids`.
async fn still_served(
    suite: &Suite,
    repository: &str,
    ids: &[ObjectId],
    what: &str,
) -> Result<(), CaseError> {
    let found = holds(suite, repository, ids).await?;
    ensure(
        !found.contains(&v1::ObjectHold::None),
        format!("{what}: the store dropped what it had promised: {found:?}"),
    )?;
    let fetched = fetch_all_objects(
        suite,
        &v1::FetchObjectsRequest {
            repository: repository.to_owned(),
            ids: ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
            closure: 0,
            path_prefixes: Vec::new(),
            have_ids: Vec::new(),
            resume_token: String::new(),
        },
        false,
    )
    .await?;
    ensure(
        fetched.messages.len() == ids.len(),
        format!(
            "{what}: {} of {} objects were served",
            fetched.messages.len(),
            ids.len()
        ),
    )
}

/// Asks about `ids`, lets all but a minute of a window pass, and fails unless
/// what was answered ANCHORED is still served.
async fn served_a_window_later(
    suite: &Suite,
    repository: &str,
    ids: &[ObjectId],
    what: &str,
) -> Result<(), CaseError> {
    let answered = holds(suite, repository, ids).await?;
    let promised: Vec<ObjectId> = ids
        .iter()
        .zip(answered)
        .filter(|(_, hold)| *hold == v1::ObjectHold::Anchored)
        .map(|(id, _)| *id)
        .collect();
    let control = suite.control()?;
    ensure(
        control.advance_clock(millis(limits::RETAIN_MS - 60_000)) && control.collect(),
        "the store declined the clock or collector",
    )?;
    still_served(suite, repository, &promised, what).await
}

/// `anchored_outlives_its_ref_by_the_window`: what a ref reaches is ANCHORED
/// however old it is, and an ANCHORED answer holds until the later of a
/// window after it and a window after the last ref stops reaching the object.
/// A store may answer ANCHORED or TEMPORARY once no ref reaches it. The
/// suite's stores keep the shortest window, a day.
pub(crate) async fn anchored_outlives_its_ref_by_the_window(
    suite: &Suite,
) -> Result<(), CaseError> {
    use v1::ObjectHold::{Anchored, None as Nothing, Temporary};
    let repo = suite.fresh_repo("anchored", "main").await?;
    let (first, mut first_enc) = one_file_commit("first");
    let (second, second_enc) = one_file_commit("second one");
    let (loose, loose_enc) = fixtures::blob(b"reached by no ref");
    first_enc.push(loose_enc);
    ok(
        "PutObjects of a commit and a loose blob",
        suite
            .put_objects(&suite.tokens.write, &repo.id, first_enc, Vec::new())
            .await,
    )?;
    move_main(suite, &repo.id, None, Some(first[0])).await?;
    let (missing, _) = fixtures::blob(b"never uploaded");
    let found = holds(
        suite,
        &repo.id,
        &[first[0], first[1], first[2], loose, missing],
    )
    .await?;
    ensure(
        found == [Anchored, Anchored, Anchored, Temporary, Nothing],
        format!("holds under one ref are {found:?}"),
    )?;

    let Some(control) = suite.control.clone() else {
        return Err(CaseError::skipped("no store control"));
    };
    let window = limits::RETAIN_MS;
    let later = |ms: i64| control.advance_clock(millis(ms)) && control.collect();
    if !later(30 * window) {
        return Err(CaseError::skipped(
            "the store declined the clock or collector",
        ));
    }
    let found = holds(suite, &repo.id, &first).await?;
    ensure(
        found == [Anchored; 3],
        format!("a month later, holds under the ref are {found:?}"),
    )?;

    ok(
        "PutObjects of a second commit",
        suite
            .put_objects(&suite.tokens.write, &repo.id, second_enc, Vec::new())
            .await,
    )?;
    move_main(suite, &repo.id, Some(first[0]), Some(second[0])).await?;
    ensure(later(window - 60_000), "the store declined the clock")?;
    still_served(suite, &repo.id, &first, "a window after the ref moved").await?;

    // Asked as the ref is deleted, and again nearly a window later: whatever
    // is still called ANCHORED then has a whole window from that answer.
    move_main(suite, &repo.id, Some(second[0]), None).await?;
    served_a_window_later(suite, &repo.id, &second, "asked as the ref was deleted").await?;
    still_served(
        suite,
        &repo.id,
        &second,
        "a window after the ref was deleted",
    )
    .await?;
    served_a_window_later(suite, &repo.id, &second, "asked a window after that").await
}

/// `a_reader_may_confirm`: READ is enough, unlike `CheckObjects`, the answer
/// says where the store was, and asking changes nothing: an object no ref
/// reaches goes at the time the upload was promised, however often it was
/// asked about.
pub(crate) async fn a_reader_may_confirm(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("confirm", "main").await?;
    let read = &suite.tokens.read;
    let (loose, loose_enc) = fixtures::blob(b"asked about");
    let put = ok(
        "PutObjects of a loose blob",
        suite
            .put_objects(&suite.tokens.write, &repo.id, vec![loose_enc], Vec::new())
            .await,
    )?;
    let answer = ok(
        "ConfirmObjects with the read token",
        suite
            .confirm_objects(read, &repo.id, vec![loose.as_bytes().to_vec()])
            .await,
    )?;
    let now = ok("GetRepository", suite.get_repository(read, &repo.id).await)?;
    let now = need(now.repository, "GetRepository answered no repository")?;
    ensure(
        answer.holds == [i32::from(v1::ObjectHold::Temporary)]
            && answer.epoch == now.epoch
            && answer.head_sequence == now.head_sequence,
        format!("ConfirmObjects answered {answer:?} of {now:?}"),
    )?;
    for (what, ids) in [
        ("10,001 ids", vec![vec![0; 32]; limits::MAX_CHECK_IDS + 1]),
        ("an id of 31 bytes", vec![vec![0; 31]]),
    ] {
        expect_error(
            what,
            suite.confirm_objects(read, &repo.id, ids).await,
            tonic::Code::InvalidArgument,
            reef_api::v1::ErrorKind::InvalidArgument,
            "",
        )?;
    }
    expect_error(
        "ConfirmObjects of a repository that does not exist",
        suite
            .confirm_objects(read, "no-such-repository", Vec::new())
            .await,
        tonic::Code::NotFound,
        reef_api::v1::ErrorKind::NotFound,
        reef_api::error::REPOSITORY_NOT_FOUND,
    )?;

    let deadline = need(
        ts_ms(put.retained_until.as_ref()),
        "PutObjects gave no retained_until",
    )?;
    let control = suite.control()?;
    let Some(now) = control.now_ms() else {
        return Err(CaseError::skipped("the store declined its clock"));
    };
    if !control.advance_clock(millis((deadline - 3_600_000 - now).max(0))) {
        return Err(CaseError::skipped("the store declined the clock"));
    }
    holds(suite, &repo.id, &[loose]).await?;
    if !(control.advance_clock(millis(3_600_000 + 60_000)) && control.collect()) {
        return Err(CaseError::skipped("the store declined the collector"));
    }
    let found = holds(suite, &repo.id, &[loose]).await?;
    ensure(
        found == [v1::ObjectHold::None],
        format!("asking about an object kept it past its time: {found:?}"),
    )
}

fn entry<'a>(name: &'a str, value: EntryValue<'a>) -> Entry<'a> {
    Entry {
        name,
        value,
        git_mode: None,
    }
}

/// `a_have_skips_an_equal_file`: a file or symlink equal to a have's at the
/// same path is not sent, a chunked file's chunks included, and one that only
/// moved is.
pub(crate) async fn a_have_skips_an_equal_file(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("have-files", "").await?;
    let blobs: Vec<(ObjectId, Vec<u8>)> = [
        "same",
        "moved",
        "before",
        "after",
        "kept",
        "edited",
        "edited again",
        "left",
        "right",
    ]
    .iter()
    .map(|content| fixtures::blob(content.as_bytes()))
    .collect();
    let [
        same,
        moved,
        before,
        after,
        kept,
        edited,
        edited_again,
        left,
        right,
    ] = std::array::from_fn(|index| blobs[index].0);
    let size = |content: &str| content.len() as u64;
    let link = fixtures::symlink(b"same");
    let chunked = fixtures::chunk_list(
        0,
        size("left") + size("right"),
        vec![(left, size("left")), (right, size("right"))],
    );
    let file = |id: ObjectId, content: &str| EntryValue::File {
        id,
        executable: false,
        size: size(content),
    };
    let big = || file(chunked.0, "leftright");
    let dir_old = fixtures::tree(vec![
        entry("edited", file(edited, "edited")),
        entry("kept", file(kept, "kept")),
    ]);
    let dir_new = fixtures::tree(vec![
        entry("edited", file(edited_again, "edited again")),
        entry("kept", file(kept, "kept")),
    ]);
    let old = fixtures::tree(vec![
        entry("big", big()),
        entry("changed", file(before, "before")),
        entry("dir", EntryValue::Tree(dir_old.0)),
        entry("link", EntryValue::Symlink(link.0)),
        entry("moved", file(moved, "moved")),
        entry("same", file(same, "same")),
    ]);
    let new = fixtures::tree(vec![
        entry("big", big()),
        entry("changed", file(after, "after")),
        entry("dir", EntryValue::Tree(dir_new.0)),
        entry("link", EntryValue::Symlink(link.0)),
        entry("renamed", file(moved, "moved")),
        entry("same", file(same, "same")),
    ]);
    let mut uploads: Vec<Vec<u8>> = blobs.iter().map(|(_, bytes)| bytes.clone()).collect();
    uploads.extend(
        [&link, &chunked, &dir_old, &dir_new, &old, &new]
            .iter()
            .map(|(_, bytes)| bytes.clone()),
    );
    ok(
        "PutObjects of two trees",
        suite
            .put_objects(&suite.tokens.write, &repo.id, uploads, Vec::new())
            .await,
    )?;
    let fetched = fetch_all_objects(
        suite,
        &v1::FetchObjectsRequest {
            repository: repo.id.clone(),
            ids: vec![new.0.as_bytes().to_vec()],
            closure: i32::from(v1::Closure::Files),
            path_prefixes: Vec::new(),
            have_ids: vec![old.0.as_bytes().to_vec()],
            resume_token: String::new(),
        },
        false,
    )
    .await?;
    let sent: BTreeSet<String> = fetched
        .messages
        .iter()
        .map(|message| ObjectId::of(message).hex())
        .collect();
    let wanted: BTreeSet<String> = [new.0, after, dir_new.0, edited_again, moved]
        .iter()
        .map(ObjectId::hex)
        .collect();
    ensure(
        sent == wanted,
        format!(
            "a fetch with a have sent {} objects too many: {:?}; missing {:?}",
            sent.difference(&wanted).count(),
            sent.difference(&wanted).collect::<Vec<_>>(),
            wanted.difference(&sent).collect::<Vec<_>>(),
        ),
    )
}
