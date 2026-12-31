//! Cases about what a client may skip fetching and what it may forget: the
//! haves of a fetch, and `ConfirmObjects`.

use std::collections::BTreeSet;

use reef_api::store::v1;
use reef_objects::{Entry, EntryValue, ObjectId};
use reef_store_core::names::hex_of;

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

/// A commit on a parent, whose tree holds a file of two chunks and a
/// subdirectory: every kind of thing a ref on it reaches.
struct History {
    tip: ObjectId,
    /// The tip's change id, and so the change ref it can stand under.
    change: [u8; 16],
    ids: Vec<ObjectId>,
    encodings: Vec<Vec<u8>>,
}

/// A history whose objects are `name`'s alone.
fn history(name: &str, change: u8) -> History {
    let part = |role: &str| {
        let content = format!("{name} {role}");
        (fixtures::blob(content.as_bytes()), content.len() as u64)
    };
    let (old, old_size) = part("parent");
    let (left, left_size) = part("left chunk");
    let (right, right_size) = part("right chunk");
    let size = left_size + right_size;
    let chunked = fixtures::chunk_list(0, size, vec![(left.0, left_size), (right.0, right_size)]);
    let old_tree = fixtures::tree(vec![fixtures::file_entry("a", old.0, false, old_size)]);
    let mut old_change = [0; 16];
    old_change.copy_from_slice(&old.0.as_bytes()[..16]);
    let parent = fixtures::commit(vec![ObjectId::ROOT_COMMIT], old_tree.0, old_change);
    let (deep, deep_size) = part("in a subdirectory");
    let dir = fixtures::tree(vec![fixtures::file_entry("deep", deep.0, false, deep_size)]);
    let tree = fixtures::tree(vec![
        fixtures::file_entry("big", chunked.0, false, size),
        Entry {
            name: "dir",
            value: EntryValue::Tree(dir.0),
            git_mode: None,
        },
    ]);
    let change = [change; 16];
    let tip = fixtures::commit(vec![parent.0], tree.0, change);
    let tip_id = tip.0;
    let (ids, encodings) = [
        old, old_tree, parent, left, right, chunked, deep, dir, tree, tip,
    ]
    .into_iter()
    .unzip();
    History {
        tip: tip_id,
        change,
        ids,
        encodings,
    }
}

async fn put(suite: &Suite, repository: &str, history: &History) -> Result<(), CaseError> {
    ok(
        "PutObjects of a history",
        suite
            .put_objects(
                &suite.tokens.write,
                repository,
                history.encodings.clone(),
                Vec::new(),
            )
            .await,
    )?;
    Ok(())
}

fn main_bookmark() -> v1::r#ref::Name {
    v1::r#ref::Name::Bookmark("main".to_owned())
}

fn change_ref(history: &History) -> v1::r#ref::Name {
    v1::r#ref::Name::ChangeId(hex_of(&history.change))
}

/// The update of the ref `name` from `old` to `new`, either of which may be
/// absent.
fn update(name: v1::r#ref::Name, old: Option<&History>, new: Option<&History>) -> v1::RefUpdate {
    let hex = |history: Option<&History>| history.map(|h| h.tip.hex()).unwrap_or_default();
    v1::RefUpdate {
        r#ref: Some(v1::Ref { name: Some(name) }),
        expected_commit_id: hex(old),
        new_commit_id: hex(new),
        visibility: 0,
    }
}

/// Moves every ref of `updates` in one call.
async fn move_refs(
    suite: &Suite,
    repository: &str,
    updates: Vec<v1::RefUpdate>,
) -> Result<(), CaseError> {
    ok(
        "UpdateRefs",
        suite
            .update_refs(
                &suite.tokens.write,
                v1::UpdateRefsRequest {
                    repository: repository.to_owned(),
                    updates,
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
    )?;
    Ok(())
}

async fn move_ref(
    suite: &Suite,
    repository: &str,
    name: v1::r#ref::Name,
    old: Option<&History>,
    new: Option<&History>,
) -> Result<(), CaseError> {
    move_refs(suite, repository, vec![update(name, old, new)]).await
}

/// Fails unless a ref's reach is ANCHORED, all of `history`.
async fn all_anchored(
    suite: &Suite,
    repository: &str,
    history: &History,
    what: &str,
) -> Result<(), CaseError> {
    let found = holds(suite, repository, &history.ids).await?;
    ensure(
        found.iter().all(|hold| *hold == v1::ObjectHold::Anchored),
        format!("{what}: holds under a ref are {found:?}"),
    )
}

/// Moves the store's clock on and runs its collector.
fn pass(suite: &Suite, ms: i64) -> Result<(), CaseError> {
    let control = suite.control()?;
    if control.advance_clock(millis(ms)) && control.collect() {
        Ok(())
    } else {
        Err(CaseError::skipped(
            "the store declined the clock or collector",
        ))
    }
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
    pass(suite, limits::RETAIN_MS - 60_000)?;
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
    let id = repo.id.as_str();
    let window = limits::RETAIN_MS;
    // All but the last minute of the window that starts when a ref goes.
    let within = window - 60_000;

    let first = history("first", 1);
    put(suite, id, &first).await?;
    let (loose, loose_enc) = fixtures::blob(b"reached by no ref");
    ok(
        "PutObjects of a loose blob",
        suite
            .put_objects(&suite.tokens.write, id, vec![loose_enc], Vec::new())
            .await,
    )?;
    move_ref(suite, id, main_bookmark(), None, Some(&first)).await?;
    all_anchored(suite, id, &first, "at once").await?;
    let (missing, _) = fixtures::blob(b"never uploaded");
    let found = holds(suite, id, &[first.tip, loose, missing]).await?;
    ensure(
        found == [Anchored, Temporary, Nothing],
        format!("a tip, a loose blob and a missing id are {found:?}"),
    )?;
    pass(suite, 30 * window)?;
    all_anchored(suite, id, &first, "a month later").await?;

    // A bookmark that moves away, and then goes.
    let second = history("second", 2);
    put(suite, id, &second).await?;
    move_ref(suite, id, main_bookmark(), Some(&first), Some(&second)).await?;
    pass(suite, within)?;
    still_served(suite, id, &first.ids, "a window after a bookmark moved").await?;
    pass(suite, 30 * window)?;
    move_ref(suite, id, main_bookmark(), Some(&second), None).await?;
    // Asked as the ref goes, and again nearly a window later: whatever is
    // still called ANCHORED then has a whole window from that answer.
    served_a_window_later(suite, id, &second.ids, "asked as a bookmark went").await?;
    still_served(suite, id, &second.ids, "a window after a bookmark went").await?;
    served_a_window_later(suite, id, &second.ids, "asked a window after that").await?;

    // A change ref that is rewritten, and then goes.
    let draft = history("draft", 3);
    let amended = history("amended", 3);
    put(suite, id, &draft).await?;
    move_ref(suite, id, change_ref(&draft), None, Some(&draft)).await?;
    all_anchored(suite, id, &draft, "under a change ref").await?;
    // A month, so that the upload's own retention keeps nothing below.
    pass(suite, 30 * window)?;
    put(suite, id, &amended).await?;
    move_ref(suite, id, change_ref(&draft), Some(&draft), Some(&amended)).await?;
    pass(suite, within)?;
    still_served(suite, id, &draft.ids, "a window after a change ref moved").await?;
    pass(suite, 30 * window)?;
    move_ref(suite, id, change_ref(&amended), Some(&amended), None).await?;
    pass(suite, within)?;
    still_served(suite, id, &amended.ids, "a window after a change ref went").await?;

    // Two refs on one history, which go a month apart.
    let shared = history("shared", 4);
    put(suite, id, &shared).await?;
    move_ref(suite, id, main_bookmark(), None, Some(&shared)).await?;
    move_ref(suite, id, change_ref(&shared), None, Some(&shared)).await?;
    move_ref(suite, id, main_bookmark(), Some(&shared), None).await?;
    pass(suite, 30 * window)?;
    all_anchored(suite, id, &shared, "a month after one of two refs went").await?;
    move_ref(suite, id, change_ref(&shared), Some(&shared), None).await?;
    pass(suite, within)?;
    still_served(suite, id, &shared.ids, "a window after the last ref went").await?;

    // Two refs that go in one call.
    let one = history("one of a pair", 5);
    let other = history("the other of a pair", 6);
    put(suite, id, &one).await?;
    put(suite, id, &other).await?;
    move_ref(suite, id, main_bookmark(), None, Some(&one)).await?;
    move_ref(suite, id, change_ref(&other), None, Some(&other)).await?;
    pass(suite, 30 * window)?;
    let both = vec![
        update(main_bookmark(), Some(&one), None),
        update(change_ref(&other), Some(&other), None),
    ];
    move_refs(suite, id, both).await?;
    pass(suite, within)?;
    still_served(suite, id, &one.ids, "a window after two refs went").await?;
    still_served(suite, id, &other.ids, "a window after two refs went").await?;

    // Asked an hour after a ref goes, a time no step above asks at.
    let late = history("asked late", 7);
    put(suite, id, &late).await?;
    move_ref(suite, id, main_bookmark(), None, Some(&late)).await?;
    pass(suite, 30 * window)?;
    move_ref(suite, id, main_bookmark(), Some(&late), None).await?;
    pass(suite, 3_600_000)?;
    served_a_window_later(suite, id, &late.ids, "asked an hour after a ref went").await?;

    // A ref that goes, comes back and goes again: the window is the last one.
    let back = history("back", 8);
    put(suite, id, &back).await?;
    move_ref(suite, id, main_bookmark(), None, Some(&back)).await?;
    move_ref(suite, id, main_bookmark(), Some(&back), None).await?;
    pass(suite, window / 2)?;
    move_ref(suite, id, main_bookmark(), None, Some(&back)).await?;
    pass(suite, 2 * window)?;
    all_anchored(suite, id, &back, "under the ref that came back").await?;
    move_ref(suite, id, main_bookmark(), Some(&back), None).await?;
    pass(suite, within)?;
    still_served(suite, id, &back.ids, "a window after a ref last went").await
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
