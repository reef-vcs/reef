//! `reef.api.v1.ConflictService` (R3.25, ADR 0065): jj's stored conflicts
//! as structured records, read-only.
//!
//! Every read derives the objects from jj again (`reef_lib::jj::conflict`):
//! the terms, each term's source (proposed by jj's label, verified by
//! content), the conflicted files and, on request, their hunks. Each side's
//! provenance is R3.04's records of the source's change, read and
//! re-verified with `provenance::read::read_records` on the blocking pool,
//! once per change and commit a response names.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use prost::Message as _;
use reef_api::v1::conflict_service_server::ConflictService;
use reef_api::v1::{
    self, GetConflictRequest, GetConflictResponse, ListConflictsRequest, ListConflictsResponse,
};
use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::conflict::{
    self, Attribution, ConflictObject, FileHunks, FileKind, ReadOptions, Role, Source, ValueType,
};
use reef_lib::jj::diff;
use reef_lib::jj::log::Describer;
use reef_lib::jj::old_ids::OldIds;
use reef_lib::jj::revset::{self, RevisionError};
use reef_policy::input::{ConflictInput, ConflictSide};
use tonic::{Request, Response, Status};

use super::convert;
use super::page::{MAX_PAGE_BYTES, PageRequest};
use super::reading::{
    bad_token, op_id, positional, repo_at, snapshot_first, target, uses_working_copy,
};
use crate::daemon::AppState;
use crate::db::DbError;
use crate::error::{Advice, Advise, status};
use crate::model::{RepoId, Timestamp};
use crate::provenance::summary::{ChangeRecords, change_records, commit_provenance};

const LIST_CONFLICTS: &str = "/reef.api.v1.ConflictService/ListConflicts";
const GET_CONFLICT: &str = "/reef.api.v1.ConflictService/GetConflict";
/// `ListConflicts`' revset when the request leaves it empty.
pub const DEFAULT_REVSET: &str = "mutable() & conflicts()";
/// Conflicts per `ListConflicts` page when the request says 0, and at most.
const LIST_DEFAULT: usize = 50;
const LIST_MAX: usize = 200;
/// Files per `ListConflicts` entry.
const LIST_FILES: usize = 20;
/// Files per `GetConflict` page when the request says 0, and at most.
const GET_DEFAULT: usize = 200;
const GET_MAX: usize = 1000;
/// Bytes of each term a file's hunks read by default, and at most.
const DEFAULT_FILE_BYTES: usize = 1 << 20;
const MAX_FILE_BYTES: u64 = 16 << 20;
/// Changes whose provenance one response reads, at most (S-129).
const PROVENANCE_CHANGES: usize = 64;
/// Bytes of hunks one `GetConflict` page computes before it ends.
const PAGE_HUNK_BYTES: usize = 2 << 20;

/// A conflict read that could not be asked for, or failed outside jj.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConflictReadError {
    /// `max_file_bytes` over 16 MiB.
    #[error("max_file_bytes is {got}; at most {max}")]
    MaxFileBytes {
        /// What was asked.
        got: u64,
        /// The limit.
        max: u64,
    },
    /// A blocking task failed.
    #[error("conflict read failed: {0}")]
    Task(String),
}

impl Classify for ConflictReadError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::MaxFileBytes { .. } => ErrorKind::InvalidArgument,
            Self::Task(_) => ErrorKind::Internal,
        }
    }
}

impl Advise for ConflictReadError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::MaxFileBytes { .. } => Some(Advice::hint(
                "Ask for at most 16 MiB per term; a larger file is reported `too_large`, and `reef file read -r <source commit>` reads it whole.",
            )),
            Self::Task(_) => None,
        }
    }
}

impl ConflictReadError {
    /// The reason and metadata of `ErrorDetail`, for `crate::error`.
    pub(crate) fn reason(&self) -> Option<(&'static str, Vec<(&'static str, String)>)> {
        match self {
            Self::MaxFileBytes { max, .. } => Some((
                reef_api::error::MAX_FILE_BYTES_TOO_LARGE,
                vec![("max", max.to_string())],
            )),
            Self::Task(_) => None,
        }
    }
}

fn task(error: &tokio::task::JoinError) -> Status {
    status(ConflictReadError::Task(error.to_string()))
}

/// Serves `ConflictService`.
#[derive(Debug)]
pub struct ConflictHandler {
    state: Arc<AppState>,
}

impl ConflictHandler {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> ConflictHandler {
        ConflictHandler { state }
    }
}

/// One conflict as read on the repository thread, before its provenance.
struct Read {
    change: v1::Change,
    object: ConflictObject,
    sources: Vec<Option<Source>>,
    hunks: HashMap<String, FileHunks>,
    committed_at: SystemTime,
}

/// A change and the commit its provenance summary is about.
type ProvenanceKey = (String, String);

/// The most conflicted paths a policy input lists (R3.28); a wider
/// conflict's lookup fails, which is `ask`.
const INPUT_FILES: usize = 10_000;

/// A conflict read for its policy input (R3.28): every conflicted path, up
/// to [`INPUT_FILES`], and each term's source.
pub(crate) struct InputRead(Read);

/// Reads the conflict at `commit` for its policy input. On the repository
/// thread.
pub(crate) async fn read_for_input(
    repo: &reef_lib::jj::ReadonlyRepo,
    scope: &revset::RevsetScope<'_>,
    commit: &CommitIdHex,
) -> Result<InputRead, Status> {
    let options = ReadOptions {
        paths: Vec::new(),
        after: None,
        limit: INPUT_FILES,
    };
    let object = conflict::read(repo, commit, &options)
        .await
        .map_err(status)?;
    if object.more {
        // A rule for a path past the cut would be skipped: fail the
        // lookup, which is `ask`, rather than open.
        return Err(Status::resource_exhausted(format!(
            "the conflict has more than {INPUT_FILES} conflicted paths; its tier cannot be looked up"
        )));
    }
    let sources = conflict::attribute(repo, commit, &object)
        .await
        .map_err(status)?;
    let info = Describer::new(repo, scope)
        .map_err(status)?
        .describe(commit)
        .await
        .map_err(status)?;
    Ok(InputRead(Read {
        committed_at: info.committer.at,
        change: convert::change(&info),
        object,
        sources,
        hunks: HashMap::new(),
    }))
}

/// The policy input of `read`, its sides' provenance read and verified.
/// Blocking.
pub(crate) fn input_of(
    state: &AppState,
    repo: RepoId,
    read: InputRead,
) -> Result<ConflictInput, DbError> {
    let reads = vec![read.0];
    // The input reads each side's newest record, found by change: no old commit id.
    let summaries = provenance_for(state, repo, &reads, None)?;
    Ok(reads
        .into_iter()
        .next()
        .map(|read| policy_input(&message(read, &summaries, false, false)))
        .unwrap_or_default())
}

/// R3.07's conflict input from `conflict` (R3.28, one mapping for the
/// daemon and `reef conflict show --policy-input`): its change, every
/// conflicted path it lists, and per side its source's change and the
/// identity, agent and actor of the side's newest provenance record that
/// verifies, for a `verified` source only (empty otherwise, S-127).
pub(crate) fn policy_input(conflict: &v1::Conflict) -> ConflictInput {
    ConflictInput {
        change_id: conflict
            .change
            .as_ref()
            .map(|c| c.change_id.clone())
            .unwrap_or_default(),
        paths: conflict.files.iter().map(|f| f.path.clone()).collect(),
        sides: conflict
            .terms
            .iter()
            .filter(|term| term.role() == v1::ConflictTermRole::Side)
            .map(|term| {
                let verified = term
                    .source
                    .as_ref()
                    .filter(|s| s.attribution() == v1::ConflictAttribution::Verified);
                let latest = verified
                    .and(term.provenance.as_ref())
                    .and_then(|p| p.latest_record.as_ref());
                let key = latest
                    .and_then(|r| r.identity.as_ref())
                    .and_then(|i| i.key.as_ref());
                ConflictSide {
                    change_id: verified.map(|s| s.change_id.clone()).unwrap_or_default(),
                    identity: key.map(|k| k.identity.clone()).unwrap_or_default(),
                    agent: latest.map(|r| r.agent.clone()).unwrap_or_default(),
                    actor: key
                        .map(|k| match k.actor() {
                            v1::SessionActor::Human => "human",
                            v1::SessionActor::Agent => "agent",
                            v1::SessionActor::Executor => "executor",
                            v1::SessionActor::Unspecified => "",
                        })
                        .unwrap_or_default()
                        .to_owned(),
                }
            })
            .collect(),
    }
}

/// The provenance summaries `reads` need: the conflicted changes', and
/// each `Verified` side's, each change's records read once, and at most
/// [`PROVENANCE_CHANGES`] changes a response. Blocking.
fn provenance_for(
    state: &AppState,
    repo: RepoId,
    reads: &[Read],
    old: Option<&OldIds>,
) -> Result<HashMap<ProvenanceKey, v1::ConflictSideProvenance>, DbError> {
    let mut wanted: Vec<(ProvenanceKey, SystemTime)> = Vec::new();
    let mut seen: HashSet<ProvenanceKey> = HashSet::new();
    for read in reads {
        let key = (read.change.change_id.clone(), read.change.commit_id.clone());
        if seen.insert(key.clone()) {
            wanted.push((key, read.committed_at));
        }
        for (term, source) in read.object.terms.iter().zip(&read.sources) {
            let Some(source) = source.as_ref().filter(|source| {
                term.role == Role::Side && source.attribution == Attribution::Verified
            }) else {
                continue;
            };
            let key = (source.change_id.to_string(), source.commit_id.to_string());
            if seen.insert(key.clone()) {
                wanted.push((key, source.committed_at));
            }
        }
    }
    let mut changes: HashMap<String, ChangeRecords> = HashMap::new();
    let mut found = HashMap::with_capacity(wanted.len());
    for ((change, commit), at) in wanted {
        if !changes.contains_key(&change) {
            if changes.len() >= PROVENANCE_CHANGES {
                continue;
            }
            let records = change_records(state, repo, &change)?;
            changes.insert(change.clone(), records);
        }
        let summary = commit_provenance(state, repo, &change, &changes[&change], &commit, old, at)?;
        found.insert((change, commit), summary);
    }
    Ok(found)
}

fn attribution(source: Option<&Source>) -> v1::ConflictAttribution {
    match source.map(|s| s.attribution) {
        Some(Attribution::Verified) => v1::ConflictAttribution::Verified,
        Some(Attribution::Label) => v1::ConflictAttribution::Label,
        None => v1::ConflictAttribution::None,
    }
}

fn file_kind(kind: FileKind) -> v1::ConflictFileKind {
    match kind {
        FileKind::Content => v1::ConflictFileKind::Content,
        FileKind::Executable => v1::ConflictFileKind::Executable,
        FileKind::AddAdd => v1::ConflictFileKind::AddAdd,
        FileKind::ModifyDelete => v1::ConflictFileKind::ModifyDelete,
        FileKind::Type => v1::ConflictFileKind::Type,
        FileKind::Other => v1::ConflictFileKind::Other,
    }
}

fn value_type(kind: ValueType) -> v1::ConflictValueType {
    match kind {
        ValueType::Absent => v1::ConflictValueType::Absent,
        ValueType::File => v1::ConflictValueType::File,
        ValueType::Symlink => v1::ConflictValueType::Symlink,
        ValueType::Tree => v1::ConflictValueType::Tree,
        ValueType::Submodule => v1::ConflictValueType::Submodule,
    }
}

fn hunk(hunk: &conflict::Hunk) -> v1::ConflictHunk {
    v1::ConflictHunk {
        resolved: hunk.resolved,
        text: hunk.text.clone(),
        terms: hunk
            .terms
            .iter()
            .map(|term| v1::ConflictHunkTerm {
                index: term.index,
                text: term.text.clone(),
                start_line: term.start_line,
                line_count: term.line_count,
            })
            .collect(),
    }
}

/// A term's source as a message; empty with `NONE` when there is none.
fn source_message(source: Option<&Source>) -> v1::ConflictSource {
    v1::ConflictSource {
        commit_id: source.map(|s| s.commit_id.to_string()).unwrap_or_default(),
        change_id: source.map(|s| s.change_id.to_string()).unwrap_or_default(),
        attribution: attribution(source).into(),
        description: source.map(|s| s.description.clone()).unwrap_or_default(),
        author: source.map(|s| v1::Signature {
            name: s.author.name.clone(),
            email: s.author.email.clone(),
            at: Some(convert::system_timestamp(s.author.at)),
        }),
        committed_at: source.map(|s| convert::system_timestamp(s.committed_at)),
    }
}

/// `read` as a message, with its files.
fn message(
    read: Read,
    provenance: &HashMap<ProvenanceKey, v1::ConflictSideProvenance>,
    values: bool,
    with_signals: bool,
) -> v1::Conflict {
    let Read {
        change,
        object,
        sources,
        hunks,
        ..
    } = read;
    let terms: Vec<v1::ConflictTerm> = object
        .terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            let source = sources.get(index).and_then(Option::as_ref);
            let mut message = v1::ConflictTerm {
                index: term.index,
                label: term.label.clone(),
                origin: term.origin.clone(),
                source: Some(source_message(source)),
                provenance: source
                    .filter(|s| term.role == Role::Side && s.attribution == Attribution::Verified)
                    .and_then(|s| {
                        provenance
                            .get(&(s.change_id.to_string(), s.commit_id.to_string()))
                            .cloned()
                    }),
                ..v1::ConflictTerm::default()
            };
            message.set_role(match term.role {
                Role::Side => v1::ConflictTermRole::Side,
                Role::Base => v1::ConflictTermRole::Base,
            });
            message
        })
        .collect();
    // R3.29: the intent signals are `GetConflict`'s; the hunk-level ones
    // read the hunks it attached, and `roles` is empty for a `too_wide`
    // conflict, which has none.
    let roles: Vec<v1::ConflictTermRole> = terms.iter().map(v1::ConflictTerm::role).collect();
    let files = object
        .files
        .iter()
        .map(|file| {
            let mut message = v1::ConflictFile {
                path: file.path.clone(),
                id: file.id.clone(),
                inherited: file.inherited,
                terms: if values {
                    file.terms
                        .iter()
                        .map(|value| {
                            let mut message = v1::ConflictValue {
                                index: value.index,
                                id: value.id.clone(),
                                executable: value.executable,
                                ..v1::ConflictValue::default()
                            };
                            message.set_type(value_type(value.kind));
                            message
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                ..v1::ConflictFile::default()
            };
            message.set_kind(file_kind(file.kind));
            match hunks.get(&file.path) {
                Some(FileHunks::Hunks(hunks)) => {
                    message.hunks = hunks.iter().map(hunk).collect();
                }
                Some(FileHunks::Binary) => message.binary = true,
                Some(FileHunks::TooLarge) => message.too_large = true,
                Some(FileHunks::NotFiles) | None => {}
            }
            if with_signals {
                message.signals = crate::conflict_signals::of(&message, &roles);
            }
            message
        })
        .collect();
    let change_provenance = provenance
        .get(&(change.change_id.clone(), change.commit_id.clone()))
        .cloned();
    let mut message = v1::Conflict {
        id: object.id.clone(),
        change: Some(change),
        arity: object.arity,
        terms,
        change_provenance,
        files,
        files_total: object.files_total,
        introduced: object.introduced,
        too_wide: object.too_wide,
        ..v1::Conflict::default()
    };
    message.set_kind(v1::ConflictKind::Tree);
    message
}

/// The page size a request asks for, between `default` and `max`.
fn size_of(page_size: i32, page: &PageRequest, default: usize, max: usize) -> usize {
    if page_size == 0 {
        default
    } else {
        page.size().min(max)
    }
}

/// The end of the operation `repo` is loaded at, for a lifecycle as of it.
fn op_end(repo: &reef_lib::jj::ReadonlyRepo) -> Timestamp {
    Timestamp::from(reef_lib::jj::oplog::entry(repo.operation()).end)
}

#[tonic::async_trait]
impl ConflictService for ConflictHandler {
    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn list_conflicts(
        &self,
        request: Request<ListConflictsRequest>,
    ) -> Result<Response<ListConflictsResponse>, Status> {
        let arrived = Instant::now();
        let agent = super::caller_of(&request)?;
        let request = request.into_inner();
        let page = PageRequest::new(
            LIST_CONFLICTS,
            request.page_size,
            &request.page_token,
            &ListConflictsRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let limit = size_of(request.page_size, &page, LIST_DEFAULT, LIST_MAX);
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let wants = |kind: v1::ConflictKind| {
            request.kinds.is_empty() || request.kinds.contains(&i32::from(kind))
        };
        // R3.11: a proposal's missing dependency, derived from its stack and
        // the lifecycle, on the first page of a read at head of every open
        // proposal (the default revset). R3.26: then each open
        // undone-operation mark.
        let first_page = page.cursor().is_none()
            && request.at_operation.is_empty()
            && request.revset.trim().is_empty();
        let mut dependencies = if wants(v1::ConflictKind::MissingDependency) && first_page {
            dependency_conflicts(state, &target, None).await?
        } else {
            Vec::new()
        };
        if wants(v1::ConflictKind::UndoneOperation) && first_page {
            dependencies.extend(undone_conflicts(state, &target, None).await?);
        }
        if !wants(v1::ConflictKind::Tree) {
            return Ok(Response::new(ListConflictsResponse {
                conflicts: dependencies,
                next_page_token: String::new(),
                at_operation: String::new(),
            }));
        }
        let revset_text = if request.revset.trim().is_empty() {
            DEFAULT_REVSET.to_owned()
        } else {
            request.revset.clone()
        };
        let (skip, expected) = match page.cursor() {
            Some(cursor) if page.pinned().is_some() => positional(cursor)?,
            Some(_) => return Err(bad_token()),
            None => (0, String::new()),
        };
        if page.pinned().is_none() && request.at_operation.is_empty() && !request.skip_snapshot {
            let needed = uses_working_copy(state, &target, vec![revset_text.clone()]).await?;
            snapshot_first(state, &target, needed, arrived, agent, None).await?;
        }
        let head = state.reads.current(&target.handle).await.map_err(status)?;
        let reads = Arc::clone(&state.reads);
        let (stop, _guard) = state.reads.stop();
        let pinned = page.pinned().map(str::to_owned);
        let at_operation = request.at_operation.clone();
        let introduced_only = request.introduced_only;
        let read_target = target.clone();
        let (found, positions, more, resume, at, ended) = state
            .reads
            .run(&target.handle, move || async move {
                let target = read_target;
                let repo = repo_at(
                    &reads,
                    target.repo.id,
                    &head,
                    pinned.as_deref(),
                    &at_operation,
                )
                .await?;
                let parsed = revset::parse(&repo, &revset_text, &target.scope()).map_err(status)?;
                let listed = conflict::list(
                    &repo,
                    &parsed,
                    skip,
                    limit,
                    LIST_FILES,
                    introduced_only,
                    &|| stop.requested(),
                )
                .await
                .map_err(status)?;
                if skip > 0
                    && listed
                        .last_skipped
                        .as_ref()
                        .map(ToString::to_string)
                        .as_deref()
                        != Some(expected.as_str())
                {
                    return Err(bad_token());
                }
                let describer = Describer::new(&repo, &target.scope()).map_err(status)?;
                let mut found = Vec::with_capacity(listed.conflicts.len());
                let positions: Vec<usize> =
                    listed.conflicts.iter().map(|item| item.position).collect();
                for item in listed.conflicts {
                    let info = describer.describe(&item.commit_id).await.map_err(status)?;
                    let sources = conflict::attribute(&repo, &item.commit_id, &item.object)
                        .await
                        .map_err(status)?;
                    found.push(Read {
                        committed_at: info.committer.at,
                        change: convert::change(&info),
                        object: item.object,
                        sources,
                        hunks: HashMap::new(),
                    });
                }
                let resume = listed
                    .resume
                    .map(|(position, commit)| (position, commit.to_string()));
                Ok::<_, Status>((
                    found,
                    positions,
                    listed.more,
                    resume,
                    op_id(&repo),
                    op_end(&repo),
                ))
            })
            .await
            .map_err(status)??;
        let mut found = found;
        let as_of = (!request.at_operation.is_empty() || page.pinned().is_some())
            .then(|| (ended, at.clone()));
        let mut changes: Vec<v1::Change> = found.iter().map(|read| read.change.clone()).collect();
        crate::lifecycle::messages::fill(state, target.repo.id, changes.iter_mut(), as_of).await;
        for (read, change) in found.iter_mut().zip(changes) {
            read.change = change;
        }
        let summaries = {
            let state = Arc::clone(state);
            let repo = target.repo.id;
            let old = crate::old_ids::of(&state, repo).await?;
            tokio::task::spawn_blocking(move || {
                let summaries = provenance_for(&state, repo, &found, old.as_ref());
                (found, summaries)
            })
            .await
            .map_err(|error| task(&error))?
        };
        let (found, summaries) = summaries;
        let summaries = summaries.map_err(status)?;
        let mut conflicts = Vec::with_capacity(found.len());
        let mut bytes = 0;
        let mut trimmed = false;
        let mut last_kept: Option<(usize, String)> = None;
        for (read, position) in found.into_iter().zip(positions) {
            let commit = read.change.commit_id.clone();
            let message = message(read, &summaries, false, false);
            let size = message.encoded_len();
            if !conflicts.is_empty() && bytes + size > MAX_PAGE_BYTES {
                trimmed = true;
                break;
            }
            bytes += size;
            conflicts.push(message);
            last_kept = Some((position, commit));
        }
        let resume = if trimmed {
            last_kept
        } else if more {
            resume
        } else {
            None
        };
        if let Err(error) = crate::assign::look(state, target.repo.id).await {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot bring conflict assignments up to date");
        }
        super::assignments::fill(state, target.repo.id, &mut conflicts);
        dependencies.append(&mut conflicts);
        let conflicts = dependencies;
        let next_page_token = match resume {
            Some((position, commit)) => page.token_at(&format!("{position}:{commit}"), &at),
            None => String::new(),
        };
        Ok(Response::new(ListConflictsResponse {
            conflicts,
            next_page_token,
            at_operation: at,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn get_conflict(
        &self,
        request: Request<GetConflictRequest>,
    ) -> Result<Response<GetConflictResponse>, Status> {
        let arrived = Instant::now();
        let agent = super::caller_of(&request)?;
        let request = request.into_inner();
        let page = PageRequest::new(
            GET_CONFLICT,
            request.page_size,
            &request.page_token,
            &GetConflictRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let limit = size_of(request.page_size, &page, GET_DEFAULT, GET_MAX);
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let revision = if request.revision.trim().is_empty() {
            if target.workspace.is_none() {
                return Err(status(RevisionError::Required));
            }
            "@".to_owned()
        } else {
            request.revision.clone()
        };
        if request.kind() == v1::ConflictKind::MissingDependency {
            return dependency_conflict(state, &target, &revision).await;
        }
        if request.kind() == v1::ConflictKind::UndoneOperation {
            return undone_conflict(state, &target, &revision).await;
        }
        if request.max_file_bytes > MAX_FILE_BYTES {
            return Err(status(ConflictReadError::MaxFileBytes {
                got: request.max_file_bytes,
                max: MAX_FILE_BYTES,
            }));
        }
        let max_file_bytes = match request.max_file_bytes {
            0 => DEFAULT_FILE_BYTES,
            n => usize::try_from(n).unwrap_or(usize::MAX),
        };
        diff::check_paths(&request.paths).map_err(status)?;
        if let Some(cursor) = page.cursor() {
            diff::check_paths(&[cursor.to_owned()]).map_err(|_| bad_token())?;
        }
        if page.pinned().is_none() && request.at_operation.is_empty() && !request.skip_snapshot {
            let needed = uses_working_copy(state, &target, vec![revision.clone()]).await?;
            snapshot_first(state, &target, needed, arrived, agent, None).await?;
        }
        let head = state.reads.current(&target.handle).await.map_err(status)?;
        let reads = Arc::clone(&state.reads);
        let pinned = page.pinned().map(str::to_owned);
        let at_operation = request.at_operation.clone();
        let options = ReadOptions {
            paths: request.paths.clone(),
            after: page.cursor().map(str::to_owned),
            limit,
        };
        let want_hunks = request.hunks;
        let want_input = request.policy_input;
        let read_target = target.clone();
        let (read, more, at, ended, input_read) = state
            .reads
            .run(&target.handle, move || async move {
                let target = read_target;
                let repo = repo_at(
                    &reads,
                    target.repo.id,
                    &head,
                    pinned.as_deref(),
                    &at_operation,
                )
                .await?;
                let resolved = revset::resolve_revision(&repo, &revision, &target.scope())
                    .await
                    .map_err(status)?;
                let commit: CommitIdHex = resolved.commit_id.clone();
                let mut object = conflict::read(&repo, &commit, &options)
                    .await
                    .map_err(status)?;
                let sources = conflict::attribute(&repo, &commit, &object)
                    .await
                    .map_err(status)?;
                let mut hunks = HashMap::new();
                if want_hunks && !object.too_wide {
                    let merge = repo
                        .settings()
                        .merge_options()
                        .map_err(|error| status(diff::DiffError::Settings(error)))?;
                    let tree = reef_lib::jj::files::commit_tree(&repo, &commit)
                        .await
                        .map_err(status)?;
                    // The page ends after the file whose hunks pass the
                    // page's budget (S-129); the next page starts after it.
                    let mut computed = 0usize;
                    let mut kept = object.files.len();
                    for (position, file) in object.files.iter().enumerate() {
                        if computed > PAGE_HUNK_BYTES {
                            kept = position;
                            break;
                        }
                        if !matches!(file.kind, FileKind::Content | FileKind::AddAdd) {
                            continue;
                        }
                        let found = conflict::hunks(&tree, &file.path, &merge, max_file_bytes)
                            .await
                            .map_err(status)?;
                        if let FileHunks::Hunks(hunks) = &found {
                            computed += hunks
                                .iter()
                                .map(|hunk| {
                                    hunk.text.len()
                                        + hunk.terms.iter().map(|t| t.text.len()).sum::<usize>()
                                })
                                .sum::<usize>();
                        }
                        hunks.insert(file.path.clone(), found);
                    }
                    if kept < object.files.len() {
                        object.files.truncate(kept);
                        object.more = true;
                    }
                }
                let describer = Describer::new(&repo, &target.scope()).map_err(status)?;
                let info = describer.describe(&commit).await.map_err(status)?;
                let more = object.more;
                let input_read = if want_input {
                    Some(read_for_input(&repo, &target.scope(), &commit).await?)
                } else {
                    None
                };
                Ok::<_, Status>((
                    Read {
                        committed_at: info.committer.at,
                        change: convert::change(&info),
                        object,
                        sources,
                        hunks,
                    },
                    more,
                    op_id(&repo),
                    op_end(&repo),
                    input_read,
                ))
            })
            .await
            .map_err(status)??;
        let mut read = read;
        let as_of = (!request.at_operation.is_empty() || page.pinned().is_some())
            .then(|| (ended, at.clone()));
        crate::lifecycle::messages::fill(
            state,
            target.repo.id,
            std::iter::once(&mut read.change),
            as_of,
        )
        .await;
        let (read, summaries, input) = {
            let state = Arc::clone(state);
            let repo = target.repo.id;
            let old = crate::old_ids::of(&state, repo).await?;
            tokio::task::spawn_blocking(move || {
                let reads = vec![read];
                let summaries = provenance_for(&state, repo, &reads, old.as_ref());
                let input = input_read.map(|read| input_of(&state, repo, read));
                (reads, summaries, input)
            })
            .await
            .map_err(|error| task(&error))?
        };
        let summaries = summaries.map_err(status)?;
        let policy_input = match input.transpose().map_err(status)? {
            Some(input) => serde_json::to_string(&serde_json::json!({ "conflict": input }))
                .map_err(|error| status(ConflictReadError::Task(error.to_string())))?,
            None => String::new(),
        };
        let read = read
            .into_iter()
            .next()
            .ok_or_else(|| status(ConflictReadError::Task("the read was lost".to_owned())))?;
        let mut conflict = message(read, &summaries, true, true);
        // Trim the page's files to the response limit.
        let mut trimmed = false;
        let mut size = conflict.encoded_len();
        while size > MAX_PAGE_BYTES && conflict.files.len() > 1 {
            conflict.files.pop();
            trimmed = true;
            size = conflict.encoded_len();
        }
        // One file still over: it goes without its hunks.
        if size > MAX_PAGE_BYTES
            && let Some(file) = conflict.files.last_mut()
        {
            file.hunks.clear();
            file.too_large = true;
        }
        let next_page_token = match conflict.files.last() {
            Some(last) if more || trimmed => page.token_at(&last.path, &at),
            _ => String::new(),
        };
        if let Err(error) = crate::assign::look(state, target.repo.id).await {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot bring conflict assignments up to date");
        }
        super::assignments::fill(state, target.repo.id, std::slice::from_mut(&mut conflict));
        Ok(Response::new(GetConflictResponse {
            conflict: Some(conflict),
            next_page_token,
            at_operation: at,
            policy_input,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn list_conflict_assignments(
        &self,
        request: Request<v1::ListConflictAssignmentsRequest>,
    ) -> Result<Response<v1::ListConflictAssignmentsResponse>, Status> {
        super::assignments::list(&self.state, request).await
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn get_conflict_assignment(
        &self,
        request: Request<v1::GetConflictAssignmentRequest>,
    ) -> Result<Response<v1::GetConflictAssignmentResponse>, Status> {
        super::assignments::get(&self.state, request).await
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn claim_conflict(
        &self,
        request: Request<v1::ClaimConflictRequest>,
    ) -> Result<Response<v1::ClaimConflictResponse>, Status> {
        super::assignments::claim(&self.state, request).await
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn release_conflict(
        &self,
        request: Request<v1::ReleaseConflictRequest>,
    ) -> Result<Response<v1::ReleaseConflictResponse>, Status> {
        super::assignments::release(&self.state, request).await
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn assign_conflict(
        &self,
        request: Request<v1::AssignConflictRequest>,
    ) -> Result<Response<v1::AssignConflictResponse>, Status> {
        super::assignments::assign(&self.state, request).await
    }
}

/// The `missing_dependency` conflicts of `target`'s open proposals (of
/// `only`, full change ids), by change, at most 200, each with its
/// assignment (R3.11).
async fn dependency_conflicts(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    only: Option<&[String]>,
) -> Result<Vec<v1::Conflict>, Status> {
    let repo = target.repo.id;
    let mut held: Vec<_> = crate::lifecycle::dependents::held(state, repo, only)
        .await
        .into_iter()
        .collect();
    if held.is_empty() {
        return Ok(Vec::new());
    }
    held.sort_by(|a, b| a.0.cmp(&b.0));
    held.truncate(200);
    let ids: Vec<String> = held.iter().map(|(change, _)| change.clone()).collect();
    let mut changes = super::changes::changes_at_head(state, target, &ids).await?;
    crate::lifecycle::messages::fill(state, repo, changes.values_mut(), None).await;
    let mut conflicts: Vec<v1::Conflict> = held
        .iter()
        .filter_map(|(change, (missing, _))| {
            let mut conflict = v1::Conflict {
                id: crate::lifecycle::dependents::conflict_id(change, missing),
                change: Some(changes.remove(change)?),
                dependency: Some(crate::lifecycle::dependents::missing_message(
                    state, repo, missing,
                )),
                ..v1::Conflict::default()
            };
            conflict.set_kind(v1::ConflictKind::MissingDependency);
            Some(conflict)
        })
        .collect();
    if let Err(error) = crate::assign::look(state, repo).await {
        tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot bring conflict assignments up to date");
    }
    super::assignments::fill(state, repo, &mut conflicts);
    Ok(conflicts)
}

/// `GetConflict` of kind `MISSING_DEPENDENCY`: `revision`'s change's, or
/// `NOT_CONFLICTED` (R3.11).
async fn dependency_conflict(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    revision: &str,
) -> Result<Response<GetConflictResponse>, Status> {
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let read_target = target.clone();
    let revision = revision.to_owned();
    let resolved = state
        .reads
        .run(&target.handle, move || async move {
            revset::resolve_revision(&head, &revision, &read_target.scope()).await
        })
        .await
        .map_err(status)?
        .map_err(status)?;
    let only = [resolved.change_id.to_string()];
    let conflict = dependency_conflicts(state, target, Some(&only))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            status(conflict::ConflictError::NotConflicted {
                commit_id: resolved.commit_id.clone(),
            })
        })?;
    Ok(Response::new(GetConflictResponse {
        conflict: Some(conflict),
        next_page_token: String::new(),
        ..GetConflictResponse::default()
    }))
}

/// The `undone_operation` conflicts of `target`'s open marks (of `only`,
/// full change ids), by change, at most 200, each with its assignment
/// (R3.26).
async fn undone_conflicts(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    only: Option<&[String]>,
) -> Result<Vec<v1::Conflict>, Status> {
    let repo = target.repo.id;
    let mut held = crate::undo::dependents::held(state, repo, only).await;
    if held.is_empty() {
        return Ok(Vec::new());
    }
    held.sort_by(|a, b| a.dependent.change_id.cmp(&b.dependent.change_id));
    held.truncate(200);
    let ids: Vec<String> = held
        .iter()
        .map(|held| held.dependent.change_id.clone())
        .collect();
    let mut changes = super::changes::changes_at_head(state, target, &ids).await?;
    crate::lifecycle::messages::fill(state, repo, changes.values_mut(), None).await;
    let mut conflicts: Vec<v1::Conflict> = held
        .iter()
        .filter_map(|held| {
            let mut conflict = v1::Conflict {
                id: crate::undo::dependents::conflict_id(
                    &held.dependent.change_id,
                    &held.record.id,
                ),
                change: Some(changes.remove(&held.dependent.change_id)?),
                undone: Some(crate::undo::dependents::undone_message(held)),
                ..v1::Conflict::default()
            };
            conflict.set_kind(v1::ConflictKind::UndoneOperation);
            Some(conflict)
        })
        .collect();
    if let Err(error) = crate::assign::look(state, repo).await {
        tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot bring conflict assignments up to date");
    }
    super::assignments::fill(state, repo, &mut conflicts);
    Ok(conflicts)
}

/// `GetConflict` of kind `UNDONE_OPERATION`: `revision`'s change's, or
/// `NOT_CONFLICTED` (R3.26).
async fn undone_conflict(
    state: &Arc<AppState>,
    target: &super::reading::Target,
    revision: &str,
) -> Result<Response<GetConflictResponse>, Status> {
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let read_target = target.clone();
    let revision = revision.to_owned();
    let resolved = state
        .reads
        .run(&target.handle, move || async move {
            revset::resolve_revision(&head, &revision, &read_target.scope()).await
        })
        .await
        .map_err(status)?
        .map_err(status)?;
    let only = [resolved.change_id.to_string()];
    let conflict = undone_conflicts(state, target, Some(&only))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            status(conflict::ConflictError::NotConflicted {
                commit_id: resolved.commit_id.clone(),
            })
        })?;
    Ok(Response::new(GetConflictResponse {
        conflict: Some(conflict),
        next_page_token: String::new(),
        ..GetConflictResponse::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_input_takes_sides_and_paths() {
        let record = v1::ProvenanceRecord {
            agent: "bot".into(),
            identity: Some(v1::KeyIdentity {
                key: Some(v1::SessionKey {
                    identity: "alice".into(),
                    actor: v1::SessionActor::Human.into(),
                    ..v1::SessionKey::default()
                }),
                ..v1::KeyIdentity::default()
            }),
            ..v1::ProvenanceRecord::default()
        };
        let side = |index: u32,
                    change: &str,
                    attribution: v1::ConflictAttribution,
                    record: Option<v1::ProvenanceRecord>| v1::ConflictTerm {
            index,
            role: v1::ConflictTermRole::Side.into(),
            source: Some(v1::ConflictSource {
                change_id: change.into(),
                attribution: attribution.into(),
                ..v1::ConflictSource::default()
            }),
            provenance: record.map(|record| v1::ConflictSideProvenance {
                latest_record: Some(record),
                ..v1::ConflictSideProvenance::default()
            }),
            ..v1::ConflictTerm::default()
        };
        let conflict = v1::Conflict {
            change: Some(v1::Change {
                change_id: "c".into(),
                ..v1::Change::default()
            }),
            terms: vec![
                side(
                    0,
                    "a",
                    v1::ConflictAttribution::Verified,
                    Some(record.clone()),
                ),
                v1::ConflictTerm {
                    index: 1,
                    role: v1::ConflictTermRole::Base.into(),
                    ..v1::ConflictTerm::default()
                },
                side(2, "b", v1::ConflictAttribution::Label, Some(record)),
            ],
            files: vec![v1::ConflictFile {
                path: "docs/a.md".into(),
                ..v1::ConflictFile::default()
            }],
            ..v1::Conflict::default()
        };
        let input = policy_input(&conflict);
        assert_eq!(input.change_id, "c");
        assert_eq!(input.paths, ["docs/a.md"]);
        assert_eq!(input.sides.len(), 2);
        assert_eq!(
            (
                input.sides[0].change_id.as_str(),
                input.sides[0].identity.as_str(),
                input.sides[0].agent.as_str(),
                input.sides[0].actor.as_str()
            ),
            ("a", "alice", "bot", "human")
        );
        // A side only its label names says nothing.
        assert_eq!(
            (
                input.sides[1].change_id.as_str(),
                input.sides[1].identity.as_str(),
                input.sides[1].agent.as_str(),
                input.sides[1].actor.as_str()
            ),
            ("", "", "", "")
        );
    }
}
