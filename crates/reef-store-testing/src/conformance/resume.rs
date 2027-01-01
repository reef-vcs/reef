//! A resume token is a position in a plan the store may make again. Each case
//! changes what the plan is made from between a stream and the one that
//! resumes it. A store passes by refusing the token, or by a stream after
//! which the client has, or was told it lacks, every object asked for.

use std::collections::{HashMap, HashSet};

use reef_api::store::v1;
use reef_objects::ObjectId;

use super::Control;
use super::fixtures::{self, file_entry};
use super::suite::{CaseError, Suite, ensure, ok};

/// What one stream, cut or not, gave.
#[derive(Default)]
struct Got {
    objects: HashSet<ObjectId>,
    missing: HashSet<ObjectId>,
    token: String,
    done: bool,
}

/// One `CLOSURE_FILES` stream of `root`, or `None` where the store refuses
/// `token` as it must refuse one it cannot go on from.
async fn stream(
    suite: &Suite,
    repository: &str,
    root: ObjectId,
    token: &str,
) -> Result<Option<Got>, CaseError> {
    let request = v1::FetchObjectsRequest {
        repository: repository.to_owned(),
        ids: vec![root.as_bytes().to_vec()],
        closure: i32::from(v1::Closure::Files),
        path_prefixes: Vec::new(),
        have_ids: Vec::new(),
        resume_token: token.to_owned(),
    };
    let refused = |status: &tonic::Status| {
        let detail = reef_api::error::detail(status);
        !token.is_empty()
            && detail.is_some_and(|it| it.reason == reef_api::error::INVALID_RESUME_TOKEN)
    };
    let mut frames = match suite.fetch_objects(&suite.tokens.read, request).await {
        Ok(frames) => frames,
        Err(status) if refused(&status) => return Ok(None),
        Err(status) => return Err(status.into()),
    };
    let mut got = Got::default();
    let id = |bytes: &[u8]| {
        ObjectId::from_bytes(bytes).map_err(|_| CaseError::failed("an id that is not 32 bytes"))
    };
    loop {
        let frame = match suite.next_frame_status(&mut frames).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(Some(got)),
            Err(status) if refused(&status) => return Ok(None),
            Err(status) => return Err(status.into()),
        };
        got.objects
            .extend(frame.objects.iter().map(|object| ObjectId::of(object)));
        for missing in &frame.missing_ids {
            got.missing.insert(id(missing)?);
        }
        got.token = frame.resume_token;
        got.done = frame.done;
    }
}

/// The hooks that cut a stream after `frames` frames of one object each, or
/// the skip.
fn cut_after(suite: &Suite, frames: u32) -> Result<&dyn Control, CaseError> {
    let control = suite.control()?.as_ref();
    if !(control.set_frame_bytes(Some(1)) && control.cut_after(Some(frames))) {
        return Err(CaseError::skipped("the store declined the frame hooks"));
    }
    Ok(control)
}

fn uncut(control: &dyn Control) {
    let _ = control.cut_after(None);
    let _ = control.set_frame_bytes(None);
}

fn corrupt(control: &dyn Control, repository: &str, id: ObjectId) -> Result<(), CaseError> {
    if control.corrupt_object(repository, id) {
        return Ok(());
    }
    Err(CaseError::skipped("the store declined the corruption hook"))
}

async fn put(suite: &Suite, repository: &str, objects: Vec<Vec<u8>>) -> Result<(), CaseError> {
    let token = &suite.tokens.write;
    ok(
        "PutObjects",
        suite
            .put_objects(token, repository, objects, Vec::new())
            .await,
    )?;
    Ok(())
}

/// Every object `root` names, through `trees`, is one the client has or one
/// it was told is missing, with what is under it.
fn covered(
    root: ObjectId,
    trees: &HashMap<ObjectId, Vec<ObjectId>>,
    has: &HashSet<ObjectId>,
    missing: &HashSet<ObjectId>,
) -> Result<(), CaseError> {
    let mut named = vec![root];
    while let Some(id) = named.pop() {
        if missing.contains(&id) {
            continue;
        }
        ensure(
            has.contains(&id),
            format!(
                "the resumed stream ended done, and {} was neither sent nor listed",
                id.hex()
            ),
        )?;
        named.extend(trees.get(&id).into_iter().flatten());
    }
    Ok(())
}

/// A tree that was absent is uploaded, and it holds a file that the plan had
/// further on.
pub(super) async fn after_an_upload(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("resume-upload", "main").await?.id;
    let [shared, y, b, c] = [b"shared".as_slice(), b"y", b"b", b"c"].map(fixtures::blob);
    let absent = fixtures::tree(vec![
        file_entry("x", shared.0, false, 6),
        file_entry("y", y.0, false, 1),
    ]);
    let root = fixtures::tree(vec![
        fixtures::tree_entry("a", absent.0),
        file_entry("b", b.0, false, 1),
        file_entry("c", c.0, false, 1),
        file_entry("d", shared.0, false, 6),
    ]);
    let trees = HashMap::from([
        (root.0, vec![absent.0, b.0, c.0, shared.0]),
        (absent.0, vec![shared.0, y.0]),
    ]);
    let (shared, y, b, c) = (shared.1, y.1, b.1, c.1);
    put(suite, &repo, vec![shared, y, b, c, root.1]).await?;
    let control = cut_after(suite, 3)?;
    let first = stream(suite, &repo, root.0, "").await;
    uncut(control);
    let first = first?.unwrap_or_default();
    ensure(!first.done, "the stream was not cut")?;
    put(suite, &repo, vec![absent.1]).await?;
    let Some(rest) = stream(suite, &repo, root.0, &first.token).await? else {
        return Ok(());
    };
    ensure(rest.done, "the resumed stream ended before done")?;
    let has = first.objects.union(&rest.objects).copied().collect();
    covered(root.0, &trees, &has, &rest.missing)
}

/// A tree the client has already is lost, so the plan made again is shorter.
pub(super) async fn after_a_lost_tree(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("resume-lost", "main").await?.id;
    let files = ["b", "c", "d", "x", "y"].map(|name| (name, fixtures::blob(name.as_bytes())));
    let entry = |at: usize| file_entry(files[at].0, files[at].1.0, false, 1);
    let lost = fixtures::tree(vec![entry(3), entry(4)]);
    let root = fixtures::tree(vec![
        fixtures::tree_entry("a", lost.0),
        entry(0),
        entry(1),
        entry(2),
    ]);
    let ids = files.each_ref().map(|(_, (id, _))| *id);
    let trees = HashMap::from([
        (root.0, vec![lost.0, ids[0], ids[1], ids[2]]),
        (lost.0, vec![ids[3], ids[4]]),
    ]);
    let mut objects: Vec<Vec<u8>> = files.iter().map(|(_, (_, bytes))| bytes.clone()).collect();
    objects.extend([lost.1, root.1]);
    put(suite, &repo, objects).await?;
    let control = cut_after(suite, 3)?;
    let first = stream(suite, &repo, root.0, "").await;
    uncut(control);
    let first = first?.unwrap_or_default();
    ensure(!first.done, "the stream was not cut")?;
    corrupt(control, &repo, lost.0)?;
    let Some(rest) = stream(suite, &repo, root.0, &first.token).await? else {
        return Ok(());
    };
    ensure(rest.done, "the resumed stream ended before done")?;
    let has = first.objects.union(&rest.objects).copied().collect();
    covered(root.0, &trees, &has, &rest.missing)
}

/// More ids the plan lacks than one frame lists, and one object that is found
/// bad only as it is sent.
pub(super) async fn past_a_corrupt_object(suite: &Suite) -> Result<(), CaseError> {
    /// Over the 16,384 ids of one frame, and a tree that is still one object.
    const ABSENT: u32 = 17_000;
    let repo = suite.fresh_repo("resume-corrupt", "main").await?.id;
    let bad = fixtures::blob(b"bad");
    let names: Vec<String> = (0..ABSENT).map(|at| format!("f{at:05}")).collect();
    let mut entries = vec![file_entry("a", bad.0, false, 3)];
    entries.extend(names.iter().zip(0..ABSENT).map(|(name, at)| {
        let absent = fixtures::blob(&at.to_le_bytes());
        file_entry(name, absent.0, false, 4)
    }));
    let root = fixtures::tree(entries);
    put(suite, &repo, vec![bad.1, root.1]).await?;
    corrupt(suite.control()?.as_ref(), &repo, bad.0)?;
    let control = cut_after(suite, 1)?;
    let first = stream(suite, &repo, root.0, "").await;
    uncut(control);
    let first = first?.unwrap_or_default();
    let Some(rest) = stream(suite, &repo, root.0, &first.token).await? else {
        return Ok(());
    };
    ensure(rest.done, "the resumed stream ended before done")?;
    ensure(
        first.missing.contains(&bad.0) || rest.missing.contains(&bad.0),
        "the object that cannot be read was neither sent nor listed",
    )
}
