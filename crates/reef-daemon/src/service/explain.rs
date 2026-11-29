//! `ExplainLines` and `ExplainChanges` (R3.37, ADR 0101): a file's lines
//! to the commits that wrote them, and each change to what Reef recorded
//! about it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use reef_api::v1::{
    self, ChangeExplanation, ExplainChangesRequest, ExplainChangesResponse, ExplainLinesRequest,
    ExplainLinesResponse, ExplainedInstruction, LineSpan,
};
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::ReadonlyRepo;
use reef_lib::jj::annotate::{self, Lines};
use reef_lib::jj::files;
use reef_lib::jj::log::{Describer, SignatureInfo};
use reef_lib::jj::revset::{self, RevisionError};
use tonic::{Request, Response, Status};

use super::convert;
use super::reading::{op_id, repo_at, snapshot_first, target, uses_working_copy};
use crate::daemon::AppState;
use crate::db::StoredEvidence;
use crate::error::status;
use crate::history::HistoryError;
use crate::landing::messages::landing_message;
use crate::model::RepoId;
use crate::provenance::summary::{change_records, commit_provenance};

/// Changes one `ExplainLines` answer explains.
const CHANGES_EXPLAINED: usize = 50;
/// Change ids one `ExplainChanges` request may name.
const MAX_CHANGE_IDS: usize = 100;
/// Instruction hashes listed per change.
const INSTRUCTIONS_LISTED: usize = 10;
/// Evidence objects listed per change.
const EVIDENCE_LISTED: usize = 20;
/// Bytes of a subject kept.
const SUBJECT_BYTES: usize = 200;

/// What jj says about one change, read on the read thread.
#[expect(
    clippy::struct_field_names,
    reason = "`subject` is the commit's subject line"
)]
struct Subject {
    change_id: String,
    commit_id: Option<String>,
    subject: String,
    author: Option<SignatureInfo>,
    committed_at: SystemTime,
    outcome: v1::ChangeOutcome,
}

/// The first line of `description`, cut at a char boundary at
/// [`SUBJECT_BYTES`].
fn subject(description: &str) -> String {
    let line = description.lines().next().unwrap_or_default();
    let mut end = line.len().min(SUBJECT_BYTES);
    while !line.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    line[..end].to_owned()
}

/// What jj says about `commit`, whether it landed on `landed` (where trunk
/// has landed).
async fn subject_of(
    repo: &ReadonlyRepo,
    describer: &Describer<'_>,
    commit: &CommitIdHex,
    landed: Option<&CommitIdHex>,
) -> Result<Subject, Status> {
    let info = describer.describe(commit).await.map_err(status)?;
    let outcome = match landed {
        Some(trunk)
            if revset::is_ancestor(repo, commit, trunk)
                .await
                .map_err(|error| Status::internal(error.to_string()))? =>
        {
            v1::ChangeOutcome::Landed
        }
        _ => v1::ChangeOutcome::Open,
    };
    Ok(Subject {
        change_id: info.change_id.to_string(),
        commit_id: Some(info.commit_id.to_string()),
        subject: subject(&info.description),
        author: Some(info.author),
        committed_at: info.committer.at,
        outcome,
    })
}

/// A change with no visible commit.
fn abandoned(change_id: &str) -> Subject {
    Subject {
        change_id: change_id.to_owned(),
        commit_id: None,
        subject: String::new(),
        author: None,
        committed_at: SystemTime::now(),
        outcome: v1::ChangeOutcome::Abandoned,
    }
}

fn timestamp_millis(time: &prost_types::Timestamp) -> i64 {
    time.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(time.nanos.div_euclid(1_000_000)))
}

fn to_timestamp(millis: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: millis.div_euclid(1000),
        nanos: i32::try_from(millis.rem_euclid(1000) * 1_000_000).unwrap_or(0),
    }
}

/// One declared instruction and the records that named it, as they are
/// read.
struct Declared {
    sha256: String,
    records: u32,
    first: i64,
    last: i64,
}

/// Explain each subject from Reef's records. Blocking.
#[expect(
    clippy::too_many_lines,
    reason = "one pass over each change's records, landing and evidence"
)]
fn explain(
    state: &AppState,
    repo: RepoId,
    subjects: Vec<Subject>,
) -> Result<Vec<(ChangeExplanation, Vec<StoredEvidence>)>, Status> {
    let mut explanations = Vec::with_capacity(subjects.len());
    let mut declared_by_change: Vec<Vec<Declared>> = Vec::with_capacity(subjects.len());
    let mut all_shas: Vec<String> = Vec::new();
    for subject in subjects {
        let change = change_records(state, repo, &subject.change_id).map_err(status)?;
        let provenance = if change.total > 0 {
            Some(
                commit_provenance(
                    state,
                    repo,
                    &subject.change_id,
                    &change,
                    subject.commit_id.as_deref().unwrap_or(""),
                    subject.committed_at,
                )
                .map_err(status)?,
            )
        } else {
            None
        };
        let mut declared: Vec<Declared> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut all: HashSet<String> = HashSet::new();
        for record in &change.records {
            if record.signature() != v1::SignatureCheck::Valid {
                continue;
            }
            let Some(sha) = record
                .context
                .as_ref()
                .map(|context| context.instruction_sha256.as_str())
                .filter(|sha| !sha.is_empty())
            else {
                continue;
            };
            let at = record
                .recorded_at
                .as_ref()
                .map(timestamp_millis)
                .unwrap_or_default();
            all.insert(sha.to_owned());
            if let Some(&at_index) = index.get(sha) {
                let entry = &mut declared[at_index];
                entry.records = entry.records.saturating_add(1);
                entry.last = at;
            } else {
                index.insert(sha.to_owned(), declared.len());
                declared.push(Declared {
                    sha256: sha.to_owned(),
                    records: 1,
                    first: at,
                    last: at,
                });
            }
        }
        let instructions_total = u32::try_from(all.len()).unwrap_or(u32::MAX);
        declared.truncate(INSTRUCTIONS_LISTED);
        all_shas.extend(declared.iter().map(|declared| declared.sha256.clone()));

        let landing = state
            .db
            .landed_landing_of(
                repo,
                &subject.change_id,
                subject.commit_id.as_deref().unwrap_or(""),
            )
            .map_err(status)?;
        let mut pinned: Vec<String> = Vec::new();
        let landing = match landing {
            Some(stored) => {
                let mut message = landing_message(&stored, false);
                message
                    .changes
                    .retain(|change| change.change_id == subject.change_id);
                message.push = None;
                if let Some(change) = message.changes.first() {
                    pinned.clone_from(&change.pinned_evidence_ids);
                }
                Some(message)
            }
            None => None,
        };
        let evidence_total = u32::try_from(pinned.len()).unwrap_or(u32::MAX);
        let mut evidence = Vec::new();
        for id in pinned.iter().take(EVIDENCE_LISTED) {
            if let Some(stored) = state.db.evidence_by_id(repo, id).map_err(status)? {
                evidence.push(stored);
            } else {
                tracing::debug!(
                    evidence_id = %id,
                    "a pinned evidence object was collected; explain reports the count only"
                );
            }
        }
        declared_by_change.push(declared);
        explanations.push((
            ChangeExplanation {
                change_id: subject.change_id,
                commit_id: subject.commit_id.unwrap_or_default(),
                subject: subject.subject,
                author: subject.author.as_ref().map(convert::signature),
                outcome: i32::from(subject.outcome),
                provenance,
                instructions: Vec::new(),
                instructions_total,
                landing,
                evidence: Vec::new(),
                evidence_total,
            },
            evidence,
        ));
    }
    let shas: Vec<String> = {
        let mut seen = HashSet::new();
        all_shas
            .into_iter()
            .filter(|sha| seen.insert(sha.clone()))
            .collect()
    };
    let mut comments: HashMap<String, v1::Comment> = HashMap::new();
    if !shas.is_empty() {
        for row in state
            .db
            .instruction_comments_by_sha(repo, &shas)
            .map_err(status)?
        {
            comments.entry(row.text_sha256.clone()).or_insert_with(|| {
                crate::comments::messages::comment_message(&row, None, false, false)
            });
        }
    }
    for ((explanation, _), declared) in explanations.iter_mut().zip(declared_by_change) {
        explanation.instructions = declared
            .into_iter()
            .map(|declared| ExplainedInstruction {
                comment: comments.get(&declared.sha256).cloned(),
                sha256: declared.sha256,
                records: declared.records,
                first_recorded_at: Some(to_timestamp(declared.first)),
                last_recorded_at: Some(to_timestamp(declared.last)),
            })
            .collect();
    }
    Ok(explanations)
}

/// `ExplainLines`: a file's lines and the change each span names.
#[expect(
    clippy::too_many_lines,
    reason = "the read, one subject per change, and the answers' assembly"
)]
pub(super) async fn lines(
    state: &Arc<AppState>,
    request: Request<ExplainLinesRequest>,
) -> Result<Response<ExplainLinesResponse>, Status> {
    let arrived = Instant::now();
    let agent = super::caller_of(&request)?;
    let request = request.into_inner();
    if request.revision.trim().is_empty() {
        return Err(status(RevisionError::Required));
    }
    let path = files::check_path(&request.path, false).map_err(status)?;
    let target = target(state, &request.repo, &request.workspace)?;
    if request.at_operation.is_empty() && !request.skip_snapshot {
        let needed = uses_working_copy(state, &target, vec![request.revision.clone()]).await?;
        snapshot_first(state, &target, needed, arrived, agent).await?;
    }
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let reads = Arc::clone(&state.reads);
    let read_target = target.clone();
    let revision = request.revision.clone();
    let at_operation = request.at_operation.clone();
    let line_range = if request.start_line == 0 && request.end_line == 0 {
        Lines::Whole
    } else {
        Lines::Range {
            start: request.start_line,
            end: if request.end_line == 0 {
                request.start_line
            } else {
                request.end_line
            },
        }
    };
    let with_text = request.include_text;
    let (annotation, commit_id, changes_total, subjects, at) = state
        .reads
        .run(&target.handle, move || async move {
            let target = read_target;
            let repo = repo_at(&reads, target.repo.id, &head, None, &at_operation).await?;
            let resolved = revset::resolve_revision(&repo, &revision, &target.scope())
                .await
                .map_err(status)?;
            let annotation =
                annotate::annotate(&repo, &resolved.commit_id, &path, line_range, with_text)
                    .await
                    .map_err(status)?;
            let landed = revset::landed_trunk(&repo)
                .await
                .map_err(|error| Status::internal(error.to_string()))?
                .map(|trunk| trunk.commit_id);
            let mut order: Vec<String> = Vec::new();
            let mut seen = HashSet::new();
            for span in &annotation.spans {
                let change = span.change.to_string();
                if seen.insert(change.clone()) {
                    order.push(change);
                }
            }
            let changes_total = u32::try_from(order.len()).unwrap_or(u32::MAX);
            let describer = Describer::new(&repo, &target.scope()).map_err(status)?;
            let mut subjects = Vec::new();
            for change in order.iter().take(CHANGES_EXPLAINED) {
                let commit = annotation
                    .spans
                    .iter()
                    .find(|span| span.change.as_str() == change)
                    .map(|span| span.commit.clone());
                if let Some(commit) = commit {
                    subjects.push(subject_of(&repo, &describer, &commit, landed.as_ref()).await?);
                }
            }
            Ok::<_, Status>((
                annotation,
                resolved.commit_id,
                changes_total,
                subjects,
                op_id(&repo),
            ))
        })
        .await
        .map_err(status)??;

    let state_clone = Arc::clone(state);
    let repo_id = target.repo.id;
    let explained = crate::work::blocking(move || explain(&state_clone, repo_id, subjects))
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
    let mut messages = Vec::with_capacity(explained.len());
    for (explanation, evidence) in explained {
        let issued = super::evidence::messages(state, repo_id, evidence, false, None, None).await?;
        let mut explanation = explanation;
        explanation.evidence = issued;
        messages.push(explanation);
    }
    let mut by_change: HashMap<String, ChangeExplanation> = messages
        .into_iter()
        .map(|explanation| (explanation.change_id.clone(), explanation))
        .collect();
    let changes = {
        let mut seen = HashSet::new();
        annotation
            .spans
            .iter()
            .map(|span| span.change.to_string())
            .filter(|change| seen.insert(change.clone()))
            .filter_map(|change| by_change.remove(&change))
            .collect()
    };
    Ok(Response::new(ExplainLinesResponse {
        commit_id: commit_id.to_string(),
        path: request.path,
        line_count: annotation.line_count,
        spans: annotation
            .spans
            .into_iter()
            .map(|span| LineSpan {
                start_line: span.start,
                end_line: span.end,
                commit_id: span.commit.to_string(),
                change_id: span.change.to_string(),
                origin_line: span.origin,
                text: span
                    .text
                    .map(|text| String::from_utf8_lossy(&text).into_owned())
                    .unwrap_or_default(),
            })
            .collect(),
        spans_truncated: annotation.truncated,
        changes,
        changes_total,
        at_operation: at,
    }))
}

/// `ExplainChanges`: what Reef recorded about each change.
pub(super) async fn changes(
    state: &Arc<AppState>,
    request: Request<ExplainChangesRequest>,
) -> Result<Response<ExplainChangesResponse>, Status> {
    let request = request.into_inner();
    if request.change_ids.is_empty() || request.change_ids.len() > MAX_CHANGE_IDS {
        return Err(status(HistoryError::InvalidQuery {
            field: "change_ids",
            message: format!("give 1 to {MAX_CHANGE_IDS} change ids"),
        }));
    }
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for text in &request.change_ids {
        let id = super::evidence::full_change_id(text)?;
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    }
    let target = target(state, &request.repo, "")?;
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let reads = Arc::clone(&state.reads);
    let read_target = target.clone();
    let wanted = ids.clone();
    let subjects = state
        .reads
        .run(&target.handle, move || async move {
            let target = read_target;
            let repo = repo_at(&reads, target.repo.id, &head, None, "").await?;
            let visible = files::visible_commits_of_changes(&repo, &wanted)
                .await
                .map_err(status)?;
            let landed = revset::landed_trunk(&repo)
                .await
                .map_err(|error| Status::internal(error.to_string()))?
                .map(|trunk| trunk.commit_id);
            let describer = Describer::new(&repo, &target.scope()).map_err(status)?;
            let mut subjects = Vec::with_capacity(wanted.len());
            for change in &wanted {
                let first = visible.get(change).and_then(|commits| commits.first());
                match first {
                    Some(commit) => {
                        let commit: CommitIdHex = commit
                            .parse()
                            .map_err(|_| Status::internal("a visible commit id is not hex"))?;
                        subjects
                            .push(subject_of(&repo, &describer, &commit, landed.as_ref()).await?);
                    }
                    None => subjects.push(abandoned(change)),
                }
            }
            Ok::<_, Status>(subjects)
        })
        .await
        .map_err(status)??;
    let state_clone = Arc::clone(state);
    let repo_id = target.repo.id;
    let explained = crate::work::blocking(move || explain(&state_clone, repo_id, subjects))
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
    let mut changes = Vec::with_capacity(explained.len());
    for (explanation, evidence) in explained {
        let issued = super::evidence::messages(state, repo_id, evidence, false, None, None).await?;
        let mut explanation = explanation;
        explanation.evidence = issued;
        changes.push(explanation);
    }
    Ok(Response::new(ExplainChangesResponse { changes }))
}
