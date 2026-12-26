//! Cases about objects: states, streams, parts, per-caller uploads and
//! retention.

use reef_api::store::v1;
use reef_objects::ObjectId;

use crate::conformance::fixtures;
use crate::conformance::suite::millis;
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, need, ok};

const PART: usize = 1 << 20;

fn ts_ms(timestamp: Option<&prost_types::Timestamp>) -> Option<i64> {
    timestamp.map(|t| t.seconds * 1000 + i64::from(t.nanos) / 1_000_000)
}

/// `object_states`: MISSING, PRESENT, COMPLETE, and the kind and size
/// checks that keep a lying tree out of COMPLETE.
pub(crate) async fn object_states(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("states", "").await?;
    let write = &suite.tokens.write;
    let missing = ObjectId::of(b"an object never stored");
    let states = ok(
        "CheckObjects of a missing id",
        suite
            .check_objects(write, &repo.id, vec![missing.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Missing)],
        format!("a missing object is {states:?}"),
    )?;

    let (blob_id, blob_enc) = fixtures::blob(b"hello");
    let (tree_id, tree_enc) = fixtures::tree(vec![fixtures::file_entry("a", blob_id, false, 5)]);
    // The tree alone is PRESENT: its child is absent.
    let put = ok(
        "PutObjects of a tree whose child is absent",
        suite
            .put_objects(write, &repo.id, vec![tree_enc], Vec::new())
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present)],
        format!("a tree with a missing child is {:?}", put.states),
    )?;
    let states = ok(
        "CheckObjects of PRESENT and MISSING",
        suite
            .check_objects(
                write,
                &repo.id,
                vec![tree_id.as_bytes().to_vec(), blob_id.as_bytes().to_vec()],
            )
            .await,
    )?
    .states;
    ensure(
        states
            == vec![
                i32::from(v1::ObjectState::Present),
                i32::from(v1::ObjectState::Missing),
            ],
        format!("PRESENT/MISSING answered {states:?}"),
    )?;
    ok(
        "PutObjects of the child",
        suite
            .put_objects(write, &repo.id, vec![blob_enc], Vec::new())
            .await,
    )?;
    let states = ok(
        "CheckObjects after the child arrives",
        suite
            .check_objects(write, &repo.id, vec![tree_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Complete)],
        format!("the tree is {states:?}, not COMPLETE"),
    )?;

    // A tree whose file entry's size lies never becomes COMPLETE.
    let (lying_id, lying_enc) = fixtures::tree(vec![fixtures::file_entry("a", blob_id, false, 6)]);
    let put = ok(
        "PutObjects of a lying tree",
        suite
            .put_objects(write, &repo.id, vec![lying_enc], Vec::new())
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present)],
        format!("a lying size tree is {:?}, not PRESENT", put.states),
    )?;
    let states = ok(
        "CheckObjects of the lying tree",
        suite
            .check_objects(write, &repo.id, vec![lying_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Present)],
        format!("a lying size tree became {states:?}"),
    )?;

    // A tree that names a symlink where a file belongs never becomes COMPLETE.
    let (symlink_id, symlink_enc) = fixtures::symlink(b"target");
    let (wrong_id, wrong_enc) =
        fixtures::tree(vec![fixtures::file_entry("a", symlink_id, false, 6)]);
    ok(
        "PutObjects of a symlink",
        suite
            .put_objects(write, &repo.id, vec![symlink_enc], Vec::new())
            .await,
    )?;
    let put = ok(
        "PutObjects of a tree naming a symlink as a file",
        suite
            .put_objects(write, &repo.id, vec![wrong_enc], Vec::new())
            .await,
    )?;
    ensure(
        put.states == vec![i32::from(v1::ObjectState::Present)],
        format!("a symlink-as-file tree is {:?}, not PRESENT", put.states),
    )?;
    let states = ok(
        "CheckObjects of the symlink-as-file tree",
        suite
            .check_objects(write, &repo.id, vec![wrong_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Present)],
        format!("a symlink-as-file tree became {states:?}"),
    )?;
    Ok(())
}

struct Fetched {
    messages: Vec<Vec<u8>>,
    frames: usize,
    requests: usize,
}

/// Collects whole objects from a `FetchObjects` stream, resuming after each
/// frame when `cut` is set.
async fn fetch_all_objects(
    suite: &Suite,
    request: &v1::FetchObjectsRequest,
    cut: bool,
) -> Result<Fetched, CaseError> {
    let mut messages = Vec::new();
    let mut frames = 0usize;
    let mut requests = 0usize;
    let mut resume = request.resume_token.clone();
    loop {
        let mut request = request.clone();
        request.resume_token = resume.clone();
        let mut stream = ok(
            "FetchObjects",
            suite.fetch_objects(&suite.tokens.read, request).await,
        )?;
        requests += 1;
        let mut last_token = resume.clone();
        loop {
            let Some(frame) = suite.next_frame(&mut stream).await? else {
                ensure(cut, "an uncut FetchObjects stream ended before done")?;
                ensure(
                    !last_token.is_empty() && last_token != resume,
                    "a cut stream gave no new resume token",
                )?;
                resume = last_token;
                break;
            };
            frames += 1;
            ensure(
                frame.parts.is_empty(),
                "FetchObjects sent parts where whole objects were expected",
            )?;
            ensure(
                frame.objects.len() == frame.complete.len(),
                "FetchObjects complete flags do not match its objects",
            )?;
            messages.extend(frame.objects);
            if frame.done {
                return Ok(Fetched {
                    messages,
                    frames,
                    requests,
                });
            }
            last_token = frame.resume_token;
        }
    }
}

/// Collects whole commits from a `FetchCommits` stream, resuming after each
/// frame when `cut` is set.
async fn fetch_all_commits(
    suite: &Suite,
    request: &v1::FetchCommitsRequest,
    cut: bool,
) -> Result<Fetched, CaseError> {
    let mut messages = Vec::new();
    let mut frames = 0usize;
    let mut requests = 0usize;
    let mut resume = request.resume_token.clone();
    loop {
        let mut request = request.clone();
        request.resume_token = resume.clone();
        let mut stream = ok(
            "FetchCommits",
            suite.fetch_commits(&suite.tokens.read, request).await,
        )?;
        requests += 1;
        let mut last_token = resume.clone();
        loop {
            let Some(frame) = suite.next_frame(&mut stream).await? else {
                ensure(cut, "an uncut FetchCommits stream ended before done")?;
                ensure(
                    !last_token.is_empty() && last_token != resume,
                    "a cut stream gave no new resume token",
                )?;
                resume = last_token;
                break;
            };
            frames += 1;
            ensure(
                frame.parts.is_empty(),
                "FetchCommits sent parts where whole commits were expected",
            )?;
            ensure(
                frame.commits.len() == frame.complete.len(),
                "FetchCommits complete flags do not match its commits",
            )?;
            messages.extend(frame.commits);
            if frame.done {
                return Ok(Fetched {
                    messages,
                    frames,
                    requests,
                });
            }
            last_token = frame.resume_token;
        }
    }
}

/// `streams_resume`: both download streams cut after each frame and resumed
/// by token give the same objects, and an unusable token is refused.
pub(crate) async fn streams_resume(suite: &Suite) -> Result<(), CaseError> {
    let result = streams_resume_inner(suite).await;
    if let Some(control) = suite.control.as_ref() {
        let _ = control.cut_after(None);
        let _ = control.set_frame_bytes(None);
    }
    result
}

async fn streams_resume_inner(suite: &Suite) -> Result<(), CaseError> {
    let control = suite.control()?;
    ensure(
        control.set_frame_bytes(Some(1)) && control.cut_after(None),
        "the store declined the frame hooks",
    )
    .map_err(|_| CaseError::skipped("the store declined the frame hooks"))?;
    let repo = suite.fresh_repo("streams", "main").await?;
    let write = &suite.tokens.write;
    let (noop_id, noop_enc) = fixtures::blob(b"abc");
    let (dir_id, dir_enc) = fixtures::tree(vec![
        fixtures::file_entry("a", noop_id, false, 3),
        fixtures::file_entry("b", noop_id, false, 3),
        fixtures::file_entry("c", noop_id, false, 3),
    ]);
    let (c0, c0_enc) =
        fixtures::commit(vec![ObjectId::ROOT_COMMIT], ObjectId::EMPTY_TREE, [0u8; 16]);
    let (c1, c1_enc) = fixtures::commit(vec![c0], dir_id, [1u8; 16]);
    let (c2, c2_enc) = fixtures::commit(vec![c1], dir_id, [2u8; 16]);
    ok(
        "PutObjects of the stream fixture",
        suite
            .put_objects(
                write,
                &repo.id,
                vec![
                    noop_enc.clone(),
                    dir_enc.clone(),
                    c0_enc.clone(),
                    c1_enc.clone(),
                    c2_enc.clone(),
                ],
                Vec::new(),
            )
            .await,
    )?;
    let _ = noop_id;
    // An unusable token.
    expect_error(
        "FetchObjects with an unusable token",
        suite
            .fetch_objects(
                &suite.tokens.read,
                v1::FetchObjectsRequest {
                    repository: repo.id.clone(),
                    ids: Vec::new(),
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: "0123456789abcdef01234567".to_owned(),
                },
            )
            .await
            .map(|_| ()),
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::INVALID_RESUME_TOKEN,
    )?;

    let commit_request = v1::FetchCommitsRequest {
        repository: repo.id.clone(),
        want_ids: vec![c2.as_bytes().to_vec()],
        have_ids: Vec::new(),
        resume_token: String::new(),
    };
    let object_request = v1::FetchObjectsRequest {
        repository: repo.id.clone(),
        ids: vec![dir_id.as_bytes().to_vec()],
        closure: i32::from(v1::Closure::Files),
        path_prefixes: Vec::new(),
        have_ids: Vec::new(),
        resume_token: String::new(),
    };
    // Whole streams first, then the same streams cut after every frame.
    let whole_commits = fetch_all_commits(suite, &commit_request, false).await?;
    let whole_objects = fetch_all_objects(suite, &object_request, false).await?;
    ensure(
        control.cut_after(Some(1)),
        "the store declined the stream-cut hook",
    )
    .map_err(|_| CaseError::skipped("the store declined the stream-cut hook"))?;
    let cut_commits = fetch_all_commits(suite, &commit_request, true).await?;
    let cut_objects = fetch_all_objects(suite, &object_request, true).await?;
    ensure(
        cut_commits.messages == whole_commits.messages,
        "resumed FetchCommits differs from the whole stream",
    )?;
    ensure(
        cut_commits.messages == vec![c0_enc.clone(), c1_enc.clone(), c2_enc.clone()],
        format!("FetchCommits gave {} commits", cut_commits.messages.len()),
    )?;
    ensure(
        cut_commits.frames >= 3 && whole_commits.frames >= 3,
        format!(
            "FetchCommits had fewer than 3 frames: {}, {}",
            cut_commits.frames, whole_commits.frames
        ),
    )?;
    ensure(
        cut_commits.requests == cut_commits.frames && whole_commits.requests == 1,
        format!(
            "FetchCommits was not cut after each frame: {} requests for {} frames, whole {}",
            cut_commits.requests, cut_commits.frames, whole_commits.requests
        ),
    )?;
    ensure(
        cut_objects.messages == whole_objects.messages,
        "resumed FetchObjects differs from the whole stream",
    )?;
    ensure(
        cut_objects.messages.len() == 2,
        format!(
            "FetchObjects CLOSURE_FILES gave {} objects, not tree and blob",
            cut_objects.messages.len()
        ),
    )?;
    ensure(
        cut_objects.frames >= 2 && whole_objects.frames >= 2,
        format!(
            "FetchObjects had fewer than 2 frames: {}, {}",
            cut_objects.frames, whole_objects.frames
        ),
    )?;
    ensure(
        cut_objects.requests == cut_objects.frames && whole_objects.requests == 1,
        format!(
            "FetchObjects was not cut after each frame: {} requests for {} frames, whole {}",
            cut_objects.requests, cut_objects.frames, whole_objects.requests
        ),
    )?;
    Ok(())
}

/// `large_objects_in_parts`: a 5 MiB tree put in parts, cut after the
/// second part, probed, resumed from `received`, and fetched back in parts.
pub(crate) async fn large_objects_in_parts(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("large", "").await?;
    let write = &suite.tokens.write;
    let (child_id, child_enc) = fixtures::blob(b"x");
    ok(
        "PutObjects of the tree's child",
        suite
            .put_objects(write, &repo.id, vec![child_enc], Vec::new())
            .await,
    )?;
    let names: Vec<String> = (0..120_000u32)
        .map(|index| format!("f{index:08}"))
        .collect();
    let entries: Vec<_> = names
        .iter()
        .map(|name| fixtures::file_entry(name.as_str(), child_id, false, 1))
        .collect();
    let (tree_id, tree_enc) = fixtures::tree(entries);
    let total = tree_enc.len();
    ensure(
        total > 5 * PART,
        format!("the tree is only {total} bytes, not over 5 MiB"),
    )?;
    let make_part = |offset: usize| -> v1::ObjectPart {
        let end = (offset + PART).min(total);
        v1::ObjectPart {
            id: tree_id.as_bytes().to_vec(),
            size: total as u64,
            offset: offset as u64,
            data: tree_enc[offset..end].to_vec(),
            complete: false,
        }
    };
    // Part 0, then part 1, then stop as a cut upload would.
    for part_index in 0..2 {
        let result = ok(
            "PutObjects of a large part",
            suite
                .put_objects(
                    write,
                    &repo.id,
                    Vec::new(),
                    vec![make_part(part_index * PART)],
                )
                .await,
        )?;
        ensure(
            result.parts.len() == 1
                && result.parts[0].received == (part_index + 1) as u64 * PART as u64
                && result.parts[0].state == 0,
            format!("part {part_index} answered {:?}", result.parts),
        )?;
    }
    // Probe.
    let probe = ok(
        "probing the partial upload",
        suite
            .put_objects(
                write,
                &repo.id,
                Vec::new(),
                vec![v1::ObjectPart {
                    id: tree_id.as_bytes().to_vec(),
                    size: total as u64,
                    offset: 0,
                    data: Vec::new(),
                    complete: false,
                }],
            )
            .await,
    )?;
    ensure(
        probe
            .parts
            .first()
            .is_some_and(|part| part.received == 2 * PART as u64),
        format!("the probe answered {:?}", probe.parts),
    )?;
    // Resume from `received`.
    let mut offset = 2 * PART;
    let mut state = 0;
    while offset < total {
        let result = ok(
            "PutObjects resuming from received",
            suite
                .put_objects(write, &repo.id, Vec::new(), vec![make_part(offset)])
                .await,
        )?;
        let end = (offset + PART).min(total);
        let part = need(result.parts.first(), "a part answered nothing")?;
        ensure(
            part.received == end as u64,
            format!(
                "resumed part at {offset} answered received {}",
                part.received
            ),
        )?;
        state = part.state;
        offset = end;
    }
    ensure(
        state == i32::from(v1::ObjectState::Complete),
        format!("the assembled tree is state {state}, not COMPLETE"),
    )?;
    // Fetch it back in parts.
    let mut stream = ok(
        "FetchObjects of the large tree",
        suite
            .fetch_objects(
                &suite.tokens.read,
                v1::FetchObjectsRequest {
                    repository: repo.id.clone(),
                    ids: vec![tree_id.as_bytes().to_vec()],
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: String::new(),
                },
            )
            .await,
    )?;
    let mut assembled = vec![0u8; total];
    let mut next_offset = 0usize;
    let mut parts_seen = 0usize;
    loop {
        let frame = need(
            suite.next_frame(&mut stream).await?,
            "FetchObjects ended before done",
        )?;
        ensure(
            frame.objects.is_empty(),
            "a parts frame also carried whole objects",
        )?;
        for part in &frame.parts {
            parts_seen += 1;
            ensure(part.id == tree_id.as_bytes(), "a part names another object")?;
            ensure(
                usize::try_from(part.offset).unwrap_or(usize::MAX) == next_offset,
                format!("parts out of order: {} after {next_offset}", part.offset),
            )?;
            let end = next_offset + part.data.len();
            ensure(end <= total, "a part runs past the object")?;
            assembled[next_offset..end].copy_from_slice(&part.data);
            next_offset = end;
            ensure(
                part.complete,
                "the fetched part is not COMPLETE on the store",
            )?;
        }
        if frame.done {
            break;
        }
    }
    ensure(
        parts_seen >= 6,
        format!("the 5 MiB tree came back in only {parts_seen} parts"),
    )?;
    ensure(
        assembled == tree_enc,
        "the parts do not reassemble to the tree's encoding",
    )?;
    ensure(
        ObjectId::of(&assembled) == tree_id,
        "the reassembled bytes do not hash to the id",
    )?;
    Ok(())
}

/// `partial_uploads_are_per_caller`: a second token's garbage part for the
/// same object neither changes nor reveals the first token's `received`.
pub(crate) async fn partial_uploads_are_per_caller(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("partials", "").await?;
    let one = &suite.tokens.write;
    let two = &suite.tokens.write_two;
    let size = 3 * PART;
    let id = ObjectId::of(b"a large object two callers upload")
        .as_bytes()
        .to_vec();
    let part_at = |offset: usize, fill: u8| -> v1::ObjectPart {
        v1::ObjectPart {
            id: id.clone(),
            size: size as u64,
            offset: offset as u64,
            data: vec![fill; PART],
            complete: false,
        }
    };
    let probe = v1::ObjectPart {
        id: id.clone(),
        size: size as u64,
        offset: 0,
        data: Vec::new(),
        complete: false,
    };
    let first = ok(
        "first token's part",
        suite
            .put_objects(one, &repo.id, Vec::new(), vec![part_at(0, 1)])
            .await,
    )?;
    ensure(
        first
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!("the first token's part answered {:?}", first.parts),
    )?;
    // The second token's probe does not reveal the first token's bytes.
    let probe_two = ok(
        "second token's probe",
        suite
            .put_objects(two, &repo.id, Vec::new(), vec![probe.clone()])
            .await,
    )?;
    ensure(
        probe_two
            .parts
            .first()
            .is_some_and(|part| part.received == 0),
        format!(
            "the second token's probe revealed {} bytes",
            probe_two.parts.first().map_or(0, |p| p.received)
        ),
    )?;
    // A part at an offset the second token does not hold is ignored.
    let stray = ok(
        "second token's stray part",
        suite
            .put_objects(two, &repo.id, Vec::new(), vec![part_at(PART, 9)])
            .await,
    )?;
    ensure(
        stray.parts.first().is_some_and(|part| part.received == 0),
        format!("the second token's stray part answered {:?}", stray.parts),
    )?;
    // The second token's garbage part starts its own upload at 0.
    let garbage = ok(
        "second token's garbage part",
        suite
            .put_objects(two, &repo.id, Vec::new(), vec![part_at(0, 0xee)])
            .await,
    )?;
    ensure(
        garbage
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!("the second token's part answered {:?}", garbage.parts),
    )?;
    // The first token still holds exactly its first part.
    let probe_one = ok(
        "first token's probe",
        suite
            .put_objects(one, &repo.id, Vec::new(), vec![probe.clone()])
            .await,
    )?;
    ensure(
        probe_one
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!(
            "the second token changed the first token's received: {:?}",
            probe_one.parts
        ),
    )?;
    // The second token holds only its own garbage.
    let probe_two = ok(
        "second token's second probe",
        suite
            .put_objects(two, &repo.id, Vec::new(), vec![probe])
            .await,
    )?;
    ensure(
        probe_two
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!("the second token holds {:?}", probe_two.parts),
    )?;
    // The first token's part at the wrong offset is ignored and its own
    // part at the right offset advances it.
    let wrong = ok(
        "first token's out-of-order part",
        suite
            .put_objects(one, &repo.id, Vec::new(), vec![part_at(2 * PART, 7)])
            .await,
    )?;
    ensure(
        wrong
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!("an out-of-order part changed received: {:?}", wrong.parts),
    )?;
    let second = ok(
        "first token's next part",
        suite
            .put_objects(one, &repo.id, Vec::new(), vec![part_at(PART, 2)])
            .await,
    )?;
    ensure(
        second
            .parts
            .first()
            .is_some_and(|part| part.received == 2 * PART as u64),
        format!("the first token's next part answered {:?}", second.parts),
    )?;
    Ok(())
}

/// `retained_until_is_a_day_ahead`, and an object reported present is still
/// there after the collector runs before that time.
pub(crate) async fn retained_until_is_a_day_ahead(suite: &Suite) -> Result<(), CaseError> {
    let control = suite.control()?;
    let before = control
        .now_ms()
        .ok_or_else(|| CaseError::skipped("the store does not report its clock"))?;
    let repo = suite.fresh_repo("retained", "").await?;
    let write = &suite.tokens.write;
    let (blob_id, blob_enc) = fixtures::blob(b"retained");
    let put = ok(
        "PutObjects of a retained blob",
        suite
            .put_objects(write, &repo.id, vec![blob_enc], Vec::new())
            .await,
    )?;
    let retain = need(
        ts_ms(put.retained_until.as_ref()),
        "PutObjects gave no retained_until",
    )?;
    let day = crate::memory::RETAIN_MS;
    ensure(
        retain >= before + day,
        format!("retained_until is {retain}, under a day after {before}"),
    )?;
    let checked = ok(
        "CheckObjects of the retained blob",
        suite
            .check_objects(write, &repo.id, vec![blob_id.as_bytes().to_vec()])
            .await,
    )?;
    let checked_retain = need(
        ts_ms(checked.retained_until.as_ref()),
        "CheckObjects gave no retained_until",
    )?;
    ensure(
        checked_retain >= before + day,
        format!("CheckObjects retained_until {checked_retain} is under a day ahead"),
    )?;
    // A partial upload's received bytes are retained too.
    let partial_id = ObjectId::of(b"a partial upload retained")
        .as_bytes()
        .to_vec();
    let partial_size = 2 * PART;
    let partial = ok(
        "PutObjects of a partial upload",
        suite
            .put_objects(
                write,
                &repo.id,
                Vec::new(),
                vec![v1::ObjectPart {
                    id: partial_id.clone(),
                    size: partial_size as u64,
                    offset: 0,
                    data: vec![3u8; PART],
                    complete: false,
                }],
            )
            .await,
    )?;
    let partial_retain = need(
        ts_ms(partial.retained_until.as_ref()),
        "PutObjects gave no retained_until for a partial",
    )?;
    ensure(
        partial_retain >= before + day,
        format!("a partial's retained_until {partial_retain} is under a day ahead"),
    )?;
    let probe = v1::ObjectPart {
        id: partial_id,
        size: partial_size as u64,
        offset: 0,
        data: Vec::new(),
        complete: false,
    };
    // Before the deadline the collector keeps both.
    let now = control
        .now_ms()
        .ok_or_else(|| CaseError::skipped("the store does not report its clock"))?;
    let advance = (retain - 60_000 - now).max(0);
    ensure(
        control.advance_clock(millis(advance)) && control.collect(),
        "the store declined the clock or collector",
    )
    .map_err(|_| CaseError::skipped("the store declined the clock or collector"))?;
    let states = ok(
        "CheckObjects before retained_until",
        suite
            .check_objects(write, &repo.id, vec![blob_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Complete)],
        format!("the collector removed a retained object early: {states:?}"),
    )?;
    let probe_before = ok(
        "probe before retained_until",
        suite
            .put_objects(write, &repo.id, Vec::new(), vec![probe.clone()])
            .await,
    )?;
    ensure(
        probe_before
            .parts
            .first()
            .is_some_and(|part| part.received == PART as u64),
        format!(
            "the collector removed a partial early: {:?}",
            probe_before.parts
        ),
    )?;
    // After the deadline the collector drops both. Reading them before the
    // deadline extended their retention to a day from that read.
    let deadline = retain
        .max(checked_retain)
        .max(partial_retain)
        .max(ts_ms(probe_before.retained_until.as_ref()).unwrap_or(retain));
    let now = control
        .now_ms()
        .ok_or_else(|| CaseError::skipped("the store does not report its clock"))?;
    let advance = (deadline + 60_000 - now).max(0);
    ensure(
        control.advance_clock(millis(advance)) && control.collect(),
        "the store declined the clock or collector",
    )
    .map_err(|_| CaseError::skipped("the store declined the clock or collector"))?;
    let states = ok(
        "CheckObjects after retained_until",
        suite
            .check_objects(write, &repo.id, vec![blob_id.as_bytes().to_vec()])
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Missing)],
        format!("the collector did not collect an expired object: {states:?}"),
    )?;
    let probe_after = ok(
        "probe after retained_until",
        suite
            .put_objects(write, &repo.id, Vec::new(), vec![probe])
            .await,
    )?;
    ensure(
        probe_after
            .parts
            .first()
            .is_some_and(|part| part.received == 0),
        format!(
            "the collector did not drop an expired partial: {:?}",
            probe_after.parts
        ),
    )?;
    Ok(())
}
