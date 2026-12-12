//! `reef conflict` (R3.25, ADR 0065): jj's stored conflicts as data.
//!
//! A conflict is one conflicted commit's: every term of jj's merge (sides
//! and bases) with jj's label and the commit it came from, each side's
//! provenance, and every conflicted path with each term's value and, with
//! `--hunks`, its hunks. A term's source is `verified` only when that
//! commit holds the term's content at the conflicted paths; a `label`
//! source is only what jj's label, which any client writes, says.
//!
//! `show --policy-input` prints the conflict as R3.07's `ConflictInput`,
//! as the daemon builds it to look the conflict's tier up (R3.28), for
//! `reef policy check --input`. Who resolves
//! each conflict is `conflict_assign`'s (R3.27).

use std::io::{self, Write};

use reef_api::v1::{self, GetCommentRequest, GetConflictRequest, ListConflictsRequest};
use reef_client::json::{self, reverse_hex};
use reef_policy::input::ConflictInput;
use schemars::JsonSchema;
use serde::Serialize;

use super::advice::AdviceCtx;
use super::out::{TextRender, TextRow};
use super::scope::{self, ScopeArgs};
use super::{CliError, Ctx};

/// Ids in text, by their first characters.
const ID_WIDTH: usize = 12;
/// Paths a listing's text row names.
const ROW_PATHS: usize = 3;

/// `reef conflict`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    command: ConflictCommand,
}

#[derive(Debug, clap::Subcommand)]
enum ConflictCommand {
    /// List conflicted changes: their sides, where each came from, and their paths.
    #[command(
        visible_alias = "ls",
        after_help = "Example: reef conflict list --introduced"
    )]
    List(ListArgs),
    /// Show one conflict: each side's source and provenance, and each file's terms and hunks.
    #[command(after_help = "Example: reef conflict show -r @ --hunks")]
    Show(ShowArgs),
    /// List the resolver queue: conflicts whose owner's session ended, in the order resolvers take them.
    #[command(after_help = "Example: reef conflict queue")]
    Queue(super::conflict_assign::QueueArgs),
    /// List resolver assignments: who resolves each conflict a change introduces.
    #[command(after_help = "Example: reef conflict assignments --mine")]
    Assignments(super::conflict_assign::AssignmentsArgs),
    /// Show one resolver assignment and its history.
    #[command(after_help = "Example: reef conflict assignment asg_0123456789abcdef")]
    Assignment(super::conflict_assign::AssignmentArgs),
    /// Claim a queued conflict for your workspace, or for a new one editing its change.
    #[command(after_help = "Example: reef conflict claim --next")]
    Claim(super::conflict_assign::ClaimArgs),
    /// Give a conflict you hold back to the queue.
    #[command(after_help = "Example: reef conflict release --reason \"needs a product decision\"")]
    Release(super::conflict_assign::ReleaseArgs),
    /// Assign a conflict to a workspace, queue it, or set its priority.
    #[command(
        after_help = "Example: reef conflict assign asg_0123456789abcdef --queue --priority 10"
    )]
    Assign(super::conflict_assign::AssignArgs),
    /// Take a conflict over yourself, as a person.
    #[command(after_help = "Example: reef conflict take asg_0123456789abcdef")]
    Take(super::conflict_assign::TakeArgs),
    /// Let a conflict that waits for a person go on, as a person: its go-ahead, or more attempts.
    #[command(after_help = "Example: reef conflict allow asg_0123456789abcdef --attempts 2")]
    Allow(super::conflict_assign::AllowArgs),
}

/// `reef conflict list`.
#[derive(Debug, clap::Args)]
struct ListArgs {
    /// The commits to look at; `mutable() & conflicts()` when not given.
    #[arg(short = 'r', long = "revisions", value_name = "REVSET")]
    revisions: Option<String>,
    /// Leave out commits whose every conflicted path is inherited from a parent.
    #[arg(long)]
    introduced: bool,
    /// At most this many (0 for all).
    #[arg(long, default_value_t = 50)]
    limit: usize,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef conflict show`.
#[derive(Debug, clap::Args)]
struct ShowArgs {
    /// The kind to show: `tree` (jj's stored conflict), `dependency`
    /// (`missing_dependency`: a change below it was declined or withdrawn),
    /// or `undone_operation` (an undo rebased it).
    #[arg(long, value_name = "KIND", default_value = "tree", value_parser = ["tree", "dependency", "missing_dependency", "undone_operation"])]
    kind: String,
    /// The conflicted revision [default: the workspace's change].
    #[arg(short = 'r', long = "revision", value_name = "REV")]
    revision: Option<String>,
    /// Only files equal to, or under, this repository-relative path (repeatable).
    #[arg(long = "path", value_name = "PATH")]
    paths: Vec<String>,
    /// Also split each file into resolved and conflicted hunks.
    #[arg(long)]
    hunks: bool,
    /// Print the conflict as a policy's conflict input, for `reef policy check --input`.
    #[arg(long, conflicts_with = "hunks")]
    policy_input: bool,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// A conflict's kind: `tree` (jj's stored conflict), `missing_dependency`
/// (R3.11) or `undone_operation` (R3.26).
pub(crate) fn kind_name(kind: i32) -> Option<&'static str> {
    match v1::ConflictKind::try_from(kind) {
        Ok(v1::ConflictKind::Tree) => Some("tree"),
        Ok(v1::ConflictKind::MissingDependency) => Some("missing_dependency"),
        Ok(v1::ConflictKind::UndoneOperation) => Some("undone_operation"),
        Ok(v1::ConflictKind::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

/// A term's role: `side` or `base`.
pub(crate) fn role_name(role: i32) -> Option<&'static str> {
    match v1::ConflictTermRole::try_from(role) {
        Ok(v1::ConflictTermRole::Side) => Some("side"),
        Ok(v1::ConflictTermRole::Base) => Some("base"),
        Ok(v1::ConflictTermRole::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

/// How a source was decided: `verified`, `label` or `none`.
pub(crate) fn attribution_name(attribution: i32) -> Option<&'static str> {
    match v1::ConflictAttribution::try_from(attribution) {
        Ok(v1::ConflictAttribution::Verified) => Some("verified"),
        Ok(v1::ConflictAttribution::Label) => Some("label"),
        Ok(v1::ConflictAttribution::None) => Some("none"),
        Ok(v1::ConflictAttribution::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

/// How a path conflicts.
pub(crate) fn file_kind_name(kind: i32) -> Option<&'static str> {
    match v1::ConflictFileKind::try_from(kind) {
        Ok(v1::ConflictFileKind::Content) => Some("content"),
        Ok(v1::ConflictFileKind::Executable) => Some("executable"),
        Ok(v1::ConflictFileKind::AddAdd) => Some("add-add"),
        Ok(v1::ConflictFileKind::ModifyDelete) => Some("modify-delete"),
        Ok(v1::ConflictFileKind::Type) => Some("type"),
        Ok(v1::ConflictFileKind::Other) => Some("other"),
        Ok(v1::ConflictFileKind::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

/// What an intent signal found (R3.29): `removal` or `assertions`.
pub(crate) fn signal_kind_name(kind: i32) -> Option<&'static str> {
    match v1::IntentSignalKind::try_from(kind) {
        Ok(v1::IntentSignalKind::Removal) => Some("removal"),
        Ok(v1::IntentSignalKind::Assertions) => Some("assertions"),
        Ok(v1::IntentSignalKind::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

/// What a term holds at a path.
pub(crate) fn value_type_name(kind: i32) -> Option<&'static str> {
    match v1::ConflictValueType::try_from(kind) {
        Ok(v1::ConflictValueType::Absent) => Some("absent"),
        Ok(v1::ConflictValueType::File) => Some("file"),
        Ok(v1::ConflictValueType::Symlink) => Some("symlink"),
        Ok(v1::ConflictValueType::Tree) => Some("tree"),
        Ok(v1::ConflictValueType::Submodule) => Some("submodule"),
        Ok(v1::ConflictValueType::Unspecified) => None,
        Err(_) => Some(json::UNKNOWN),
    }
}

macro_rules! names_schema {
    ($($schema:ident = $name:ident;)*) => {$(
        fn $schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            reef_client::schema::names($name, true)
        }
    )*};
}

names_schema! {
    kind_schema = kind_name;
    role_schema = role_name;
    attribution_schema = attribution_name;
    file_kind_schema = file_kind_name;
    value_type_schema = value_type_name;
    signal_kind_schema = signal_kind_name;
}

fn text(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn time(value: Option<&prost_types::Timestamp>) -> Option<String> {
    value.map(json::rfc3339)
}

/// The commit a term came from.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct ConflictSource {
    /// The commit; `null` when no source was found. It may be hidden.
    commit_id: Option<String>,
    /// Its change, in hex.
    change_id: Option<String>,
    /// `verified` when the commit holds the term's content at every
    /// checked conflicted path; `label` when only jj's label names it;
    /// `none`.
    #[schemars(schema_with = "attribution_schema")]
    attribution: Option<String>,
    /// Its full description.
    description: Option<String>,
    /// Its author.
    author: Option<json::Signature>,
    /// When it was committed.
    committed_at: Option<String>,
}

/// Who produced a side: provenance records of the side's change.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct ConflictSideProvenance {
    /// The change the records are of.
    pub(crate) change_id: String,
    /// The record of the source commit itself, when one exists.
    pub(crate) commit_record: Option<json::ProvenanceRecord>,
    /// The change's newest record at or before the source commit.
    pub(crate) latest_record: Option<json::ProvenanceRecord>,
    /// The sessions with records of the change, newest first, at most 10;
    /// `records` counts each one's records of this change.
    pub(crate) sessions: Vec<json::ProvenanceSession>,
    /// Sessions with records of the change, in all.
    pub(crate) sessions_total: u32,
    /// Records of the change, in all.
    pub(crate) records: u64,
    /// Of the newest 200, those that do not verify.
    pub(crate) invalid_records: u64,
}

/// One term of the conflicted tree.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct ConflictTerm {
    /// Its index in jj's order: side 0, base 0, side 1, ….
    index: u32,
    /// `side` or `base`.
    #[schemars(schema_with = "role_schema")]
    role: Option<String>,
    /// jj's label, verbatim; free text any client can write.
    label: Option<String>,
    /// The label's last parenthesized suffix, as written.
    origin: Option<String>,
    /// The commit it came from.
    source: Option<ConflictSource>,
    /// Sides with a source: who produced it.
    provenance: Option<ConflictSideProvenance>,
}

/// One term's value at a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct ConflictValue {
    /// The term's index.
    index: u32,
    /// What it holds.
    #[serde(rename = "type")]
    #[schemars(schema_with = "value_type_schema")]
    value_type: Option<String>,
    /// The object id; `null` when absent.
    id: Option<String>,
    /// The executable bit, for a file.
    executable: bool,
}

/// One hunk's text on one term.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct ConflictHunkTerm {
    /// The term's index.
    index: u32,
    /// Its text.
    text: String,
    /// Its first line in that term's file, from 1.
    start_line: u32,
    /// Its lines.
    line_count: u32,
}

/// One hunk of a conflicted file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct ConflictHunk {
    /// Every term agrees here.
    resolved: bool,
    /// The agreed text, for a resolved hunk.
    text: Option<String>,
    /// Each term's text, for a conflicted hunk.
    terms: Vec<ConflictHunkTerm>,
}

/// A pattern in a conflicted file that often means the sides want different
/// behavior (R3.29). Advice, never a block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct IntentSignal {
    /// What it found.
    #[schemars(schema_with = "signal_kind_schema")]
    kind: Option<String>,
    /// An index into the file's `hunks`; `null` for the whole file.
    hunk: Option<u32>,
    /// The sides it names, as term indexes.
    terms: Vec<u32>,
}

/// One conflicted path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct ConflictFile {
    /// The path, repository-relative.
    path: String,
    /// SHA-256 of the path and its simplified terms.
    id: String,
    /// How it conflicts.
    #[schemars(schema_with = "file_kind_schema")]
    kind: Option<String>,
    /// A parent carries the same conflict at this path.
    inherited: bool,
    /// Each term's value (`show` only).
    terms: Vec<ConflictValue>,
    /// The file as hunks (`show --hunks` only).
    hunks: Vec<ConflictHunk>,
    /// A term is binary: no hunks.
    binary: bool,
    /// A term is too large: no hunks.
    too_large: bool,
    /// What often means the sides want different behavior (R3.29):
    /// `show` only, and the hunk-level ones only with `--hunks`.
    signals: Vec<IntentSignal>,
}

/// One conflicted commit's conflict (R3.25).
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct Conflict {
    /// `cfl_` and 32 hex digits.
    id: String,
    /// `tree`: jj's stored conflict; `missing_dependency`: a change below
    /// the proposal was declined or withdrawn (R3.11).
    #[schemars(schema_with = "kind_schema")]
    kind: Option<String>,
    /// The conflicted commit.
    change: Option<json::Change>,
    /// Its number of sides.
    arity: u32,
    /// Every term, in jj's order.
    terms: Vec<ConflictTerm>,
    /// Who produced the conflicted change itself.
    change_provenance: Option<ConflictSideProvenance>,
    /// Conflicted paths: all of them in `show`, the first 20 in `list`.
    files: Vec<ConflictFile>,
    /// Conflicted paths, in all.
    files_total: u32,
    /// Conflicted paths no parent carries.
    introduced: u32,
    /// More than 64 terms: terms and sources are not reported.
    too_wide: bool,
    /// The change's open resolver assignment (R3.27), as it is now.
    #[serde(skip_serializing_if = "Option::is_none")]
    assignment: Option<json::ConflictAssignment>,
    /// `missing_dependency`: the change below that was declined or
    /// withdrawn, and the command that moves off it (R3.11).
    #[serde(skip_serializing_if = "Option::is_none")]
    dependency: Option<json::MissingDependency>,
    /// `undone_operation`: what was undone under it (R3.26).
    #[serde(skip_serializing_if = "Option::is_none")]
    undone: Option<json::UndoneOperation>,
    /// R3.29: the escalation's question and answer, in the asker's and the
    /// person's own words. `show` only; agent text, never markup.
    #[serde(skip_serializing_if = "Option::is_none")]
    intent: Option<IntentShown>,
}

/// A resolver's escalation as `reef conflict show` prints it (R3.29): the
/// question, and the answer that let it go on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct IntentShown {
    /// The help request that is the question.
    help_request_id: String,
    /// Its question, or what is wrong when it asks none.
    question: String,
    /// The answer that let the resolver go on, and who wrote it.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<IntentAnswer>,
}

/// The answer to an escalation (R3.29).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct IntentAnswer {
    /// The instruction's id.
    id: String,
    /// Who wrote it.
    by: Option<String>,
    /// Its text.
    text: String,
}

pub(crate) fn provenance_of(summary: &v1::ConflictSideProvenance) -> ConflictSideProvenance {
    ConflictSideProvenance {
        change_id: summary.change_id.clone(),
        commit_record: summary
            .commit_record
            .as_ref()
            .map(json::ProvenanceRecord::from),
        latest_record: summary
            .latest_record
            .as_ref()
            .map(json::ProvenanceRecord::from),
        sessions: summary
            .sessions
            .iter()
            .map(json::ProvenanceSession::from)
            .collect(),
        sessions_total: summary.sessions_total,
        records: summary.records,
        invalid_records: summary.invalid_records,
    }
}

impl From<&v1::Conflict> for Conflict {
    fn from(conflict: &v1::Conflict) -> Self {
        Self {
            id: conflict.id.clone(),
            kind: kind_name(conflict.kind).map(str::to_owned),
            change: conflict.change.as_ref().map(json::Change::from),
            arity: conflict.arity,
            terms: conflict
                .terms
                .iter()
                .map(|term| ConflictTerm {
                    index: term.index,
                    role: role_name(term.role).map(str::to_owned),
                    label: text(&term.label),
                    origin: text(&term.origin),
                    source: term.source.as_ref().map(|source| ConflictSource {
                        commit_id: text(&source.commit_id),
                        change_id: text(&source.change_id),
                        attribution: attribution_name(source.attribution).map(str::to_owned),
                        description: text(&source.description),
                        author: source.author.as_ref().map(json::Signature::from),
                        committed_at: time(source.committed_at.as_ref()),
                    }),
                    provenance: term.provenance.as_ref().map(provenance_of),
                })
                .collect(),
            change_provenance: conflict.change_provenance.as_ref().map(provenance_of),
            files: conflict
                .files
                .iter()
                .map(|file| ConflictFile {
                    path: file.path.clone(),
                    id: file.id.clone(),
                    kind: file_kind_name(file.kind).map(str::to_owned),
                    inherited: file.inherited,
                    terms: file
                        .terms
                        .iter()
                        .map(|value| ConflictValue {
                            index: value.index,
                            value_type: value_type_name(value.r#type).map(str::to_owned),
                            id: text(&value.id),
                            executable: value.executable,
                        })
                        .collect(),
                    hunks: file
                        .hunks
                        .iter()
                        .map(|hunk| ConflictHunk {
                            resolved: hunk.resolved,
                            text: hunk.resolved.then(|| hunk.text.clone()),
                            terms: hunk
                                .terms
                                .iter()
                                .map(|term| ConflictHunkTerm {
                                    index: term.index,
                                    text: term.text.clone(),
                                    start_line: term.start_line,
                                    line_count: term.line_count,
                                })
                                .collect(),
                        })
                        .collect(),
                    binary: file.binary,
                    too_large: file.too_large,
                    signals: file
                        .signals
                        .iter()
                        .map(|signal| IntentSignal {
                            kind: signal_kind_name(signal.kind).map(str::to_owned),
                            hunk: signal.hunk,
                            terms: signal.terms.clone(),
                        })
                        .collect(),
                })
                .collect(),
            files_total: conflict.files_total,
            introduced: conflict.introduced,
            too_wide: conflict.too_wide,
            assignment: conflict
                .assignment
                .as_ref()
                .map(json::ConflictAssignment::from),
            dependency: conflict
                .dependency
                .as_ref()
                .map(json::MissingDependency::from),
            undone: conflict.undone.as_ref().map(json::UndoneOperation::from),
            intent: None,
        }
    }
}

/// A side in brief: where it came from, how surely, and its newest agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct BriefSide<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'a str>,
}

/// A conflict in brief. Always `id`, `arity`, `files_total` and
/// `introduced`; `change_id` and `sides` (`origin`, `change_id`,
/// `attribution`, and the newest record's `agent`). Dropped: everything
/// else; `-o json` has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct BriefConflict<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<&'a str>,
    arity: u32,
    files_total: u32,
    introduced: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sides: Vec<BriefSide<'a>>,
    /// The open assignment's id and state (R3.27).
    #[serde(skip_serializing_if = "Option::is_none")]
    assignment: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assignment_state: Option<&'a str>,
    /// `missing_dependency` (R3.11): the missing change and the command
    /// that moves off it.
    #[serde(skip_serializing_if = "Option::is_none")]
    dependency: Option<&'a str>,
    /// `undone_operation` (R3.26): the operation undone under it.
    #[serde(skip_serializing_if = "Option::is_none")]
    undone: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<&'a [String]>,
}

impl<'a> From<&'a Conflict> for BriefConflict<'a> {
    fn from(conflict: &'a Conflict) -> Self {
        Self {
            id: &conflict.id,
            change_id: conflict.change.as_ref().map(|c| c.change_id.as_str()),
            arity: conflict.arity,
            files_total: conflict.files_total,
            introduced: conflict.introduced,
            sides: conflict
                .terms
                .iter()
                .filter(|term| term.role.as_deref() == Some("side"))
                .map(|term| BriefSide {
                    origin: term.origin.as_deref(),
                    change_id: term.source.as_ref().and_then(|s| s.change_id.as_deref()),
                    attribution: term.source.as_ref().and_then(|s| s.attribution.as_deref()),
                    agent: agent_of(term),
                })
                .collect(),
            assignment: conflict.assignment.as_ref().map(|a| a.id.as_str()),
            dependency: conflict
                .dependency
                .as_ref()
                .map(|missing| missing.change_id.as_str()),
            undone: conflict
                .undone
                .as_ref()
                .map(|undone| undone.operation_id.as_str()),
            next: conflict
                .dependency
                .as_ref()
                .map(|missing| missing.next.as_slice()),
            assignment_state: conflict
                .assignment
                .as_ref()
                .and_then(|a| a.state.as_deref()),
        }
    }
}

/// The agent of a side's newest record.
fn agent_of(term: &ConflictTerm) -> Option<&str> {
    term.provenance
        .as_ref()
        .and_then(|p| p.latest_record.as_ref())
        .and_then(|record| record.agent.as_deref())
}

/// `text` with control characters escaped, for a terminal: labels,
/// descriptions and paths come from whoever wrote them (S-130).
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // Controls, and the bidirectional overrides and isolates that
        // reorder what a terminal shows.
        let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if c.is_control() || bidi {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// `text`'s first line, as an escalation prints it.
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}

fn short(id: &str) -> String {
    id.chars().take(ID_WIDTH).collect()
}

fn short_change(change_id: &str) -> String {
    short(&reverse_hex(change_id))
}

/// One term's heading: `side 0  rebase destination`.
fn term_name(term: &ConflictTerm, terms: &[ConflictTerm]) -> String {
    let role = term.role.as_deref().unwrap_or("term");
    let ordinal = terms
        .iter()
        .filter(|t| t.role == term.role && t.index < term.index)
        .count();
    format!("{role} {ordinal}")
}

fn source_text(source: Option<&ConflictSource>) -> String {
    let Some(source) = source else {
        return "source unknown".to_owned();
    };
    match (&source.commit_id, &source.change_id) {
        (Some(commit), Some(change)) => format!(
            "change {}  commit {}  {}",
            short_change(change),
            short(commit),
            source.attribution.as_deref().unwrap_or("none")
        ),
        _ => "no source found".to_owned(),
    }
}

fn provenance_text(provenance: Option<&ConflictSideProvenance>) -> Option<String> {
    let provenance = provenance?;
    let Some(record) = provenance.latest_record.as_ref() else {
        return Some("no provenance records".to_owned());
    };
    let mut parts = Vec::new();
    if let Some(agent) = &record.agent {
        parts.push(format!("agent {}", clean(agent)));
    }
    if let Some(identity) = record
        .identity
        .as_ref()
        .and_then(|identity| identity.key.as_ref())
        .map(|key| key.identity.as_str())
        .filter(|identity| !identity.is_empty())
    {
        parts.push(format!("identity {}", clean(identity)));
    }
    let session = provenance
        .sessions
        .iter()
        .find(|session| session.session_id == record.session_id);
    match session {
        Some(session) if session.ended_at.is_some() => {
            parts.push(format!("session {} (ended)", record.session_id));
        }
        Some(_) => parts.push(format!("session {} (live)", record.session_id)),
        None => parts.push(format!("session {}", record.session_id)),
    }
    let context = &record.context;
    if let Some(task) = &context.task {
        parts.push(format!("task {}", clean(task)));
    }
    if let Some(model) = &context.model {
        parts.push(format!("model {}", clean(model)));
    }
    if let Some(hash) = &context.instruction_sha256 {
        parts.push(format!("instruction {}", short(hash)));
    }
    if provenance.invalid_records > 0 {
        parts.push(format!(
            "{} records do not verify",
            provenance.invalid_records
        ));
    }
    Some(parts.join("  "))
}

impl Conflict {
    /// The heading of the term at `index`: `side 1`.
    fn name_of(&self, index: u32) -> String {
        self.terms
            .iter()
            .find(|term| term.index == index)
            .map_or_else(|| format!("term {index}"), |t| term_name(t, &self.terms))
    }

    /// One signal in words (R3.29): sides numbered as `reef conflict show`
    /// numbers them, `term index / 2`.
    fn signal_text(signal: &IntentSignal) -> String {
        let side = |index: usize| {
            signal
                .terms
                .get(index)
                .map_or_else(|| "?".to_owned(), |term| (term / 2).to_string())
        };
        match (signal.kind.as_deref(), signal.hunk) {
            (Some("assertions"), Some(hunk)) => format!(
                "signal  sides {} and {} change the same assertion differently (hunk {hunk})",
                side(0),
                side(1)
            ),
            (_, Some(hunk)) => format!(
                "signal  side {} removes what side {} changes (hunk {hunk})",
                side(0),
                side(1)
            ),
            (_, None) => format!(
                "signal  side {} deletes the file side {} changes",
                side(0),
                side(1)
            ),
        }
    }

    /// One file: its kind, each term's value, and its conflicted hunks.
    fn render_file(&self, file: &ConflictFile, w: &mut dyn Write) -> io::Result<()> {
        let inherited = if file.inherited { "  (inherited)" } else { "" };
        writeln!(
            w,
            "{}  {}{inherited}",
            clean(&file.path),
            file.kind.as_deref().unwrap_or("-")
        )?;
        for value in &file.terms {
            let name = self.name_of(value.index);
            writeln!(
                w,
                "  {name:<7} {}{}{}",
                value.value_type.as_deref().unwrap_or("-"),
                value
                    .id
                    .as_deref()
                    .map(|id| format!(" {}", short(id)))
                    .unwrap_or_default(),
                if value.executable {
                    " (executable)"
                } else {
                    ""
                }
            )?;
        }
        for signal in &file.signals {
            writeln!(w, "  {}", Self::signal_text(signal))?;
        }
        if file.binary {
            writeln!(w, "  (binary: no hunks)")?;
        }
        if file.too_large {
            writeln!(w, "  (too large: no hunks)")?;
        }
        for hunk in file.hunks.iter().filter(|hunk| !hunk.resolved) {
            for term in &hunk.terms {
                let name = self.name_of(term.index);
                let origin = self
                    .terms
                    .iter()
                    .find(|t| t.index == term.index)
                    .and_then(|t| t.origin.as_deref())
                    .map(|o| format!("{}, ", clean(o)))
                    .unwrap_or_default();
                let last = term.start_line + term.line_count.saturating_sub(1);
                writeln!(w, "  --- {name} ({origin}lines {}-{last})", term.start_line)?;
                for line in term.text.lines() {
                    writeln!(w, "  {}", clean(line))?;
                }
            }
            writeln!(w, "  ---")?;
        }
        Ok(())
    }
}

/// An `undone_operation` conflict: what was undone, by whom, and what the
/// dependent's owner does (R3.26).
fn render_undone(
    conflict: &Conflict,
    undone: &json::UndoneOperation,
    w: &mut dyn Write,
) -> io::Result<()> {
    writeln!(
        w,
        "conflict {}  change {}  undone operation: {} was undone by {} {} ({})",
        conflict.id,
        conflict
            .change
            .as_ref()
            .map_or_else(String::new, |change| short_change(&change.change_id)),
        short(&undone.operation_id),
        undone.actor.as_deref().unwrap_or("someone"),
        clean(
            undone
                .agent
                .as_deref()
                .or(undone.remote_token_name.as_deref())
                .unwrap_or("")
        ),
        undone.undone_at.as_deref().unwrap_or(""),
    )?;
    writeln!(
        w,
        "  it was rebased onto change {} without what it did{}",
        short_change(&undone.below_change_id),
        if undone.conflicted {
            ", and it no longer applies"
        } else {
            ""
        }
    )?;
    writeln!(w, "  propose it again to clear this (reef propose)")
}

impl Conflict {
    /// What a resolver applies to `assignment`, and the escalation's
    /// question and answer (R3.29).
    fn render_escalation(
        &self,
        assignment: &json::ConflictAssignment,
        w: &mut dyn Write,
    ) -> io::Result<()> {
        // The test a resolver applies, while it is the one to resolve a
        // tree conflict.
        if assignment.state.as_deref() == Some("assigned") && self.kind.as_deref() == Some("tree") {
            writeln!(
                w,
                "what or how  same behavior, different code: resolve it. Different behavior: a person decides, so ask first:"
            )?;
            writeln!(
                w,
                "             reef ask --reason intent --conflict {} --tried \"<what each side does>\" -m \"<the choice>\"",
                assignment.id
            )?;
        }
        let Some(escalation) = &assignment.escalation else {
            return Ok(());
        };
        let question = self
            .intent
            .as_ref()
            .map_or(String::new(), |intent| first_line(&intent.question));
        writeln!(
            w,
            "escalated  {} by {}: {}  \"{}\"",
            escalation.escalated_at.as_deref().unwrap_or("-"),
            clean(&escalation.agent),
            escalation.help_request_id,
            clean(&question)
        )?;
        match (
            self.intent
                .as_ref()
                .and_then(|intent| intent.answer.as_ref()),
            &escalation.answer_id,
        ) {
            (Some(answer), _) => writeln!(
                w,
                "answered   {} by {}: \"{}\"",
                answer.id,
                clean(answer.by.as_deref().unwrap_or("a person")),
                clean(&first_line(&answer.text))
            )?,
            (None, Some(answer_id)) => writeln!(w, "answered   {answer_id}")?,
            (None, None) => {}
        }
        Ok(())
    }
}

impl TextRender for Conflict {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let change = self.change.as_ref();
        if let Some(undone) = &self.undone {
            return render_undone(self, undone, w);
        }
        if let Some(missing) = &self.dependency {
            let transition = missing.transition.as_ref();
            writeln!(
                w,
                "conflict {}  change {}  missing dependency: change {} was {}",
                self.id,
                change.map_or_else(String::new, |c| short_change(&c.change_id)),
                short_change(&missing.change_id),
                missing.state.as_deref().unwrap_or("declined"),
            )?;
            if let Some(transition) = transition {
                writeln!(
                    w,
                    "  by {} {} at {}",
                    transition.actor.as_deref().unwrap_or("someone"),
                    clean(
                        transition
                            .agent
                            .as_deref()
                            .or(transition.identity.as_deref())
                            .unwrap_or("")
                    ),
                    transition.recorded_at.as_deref().unwrap_or("")
                )?;
                if let Some(reason) = &transition.reason {
                    writeln!(w, "  reason (untrusted): {}", clean(reason))?;
                }
            }
            if !missing.next.is_empty() {
                writeln!(w, "  move off it: {}", missing.next.join(" "))?;
            }
            return Ok(());
        }
        writeln!(
            w,
            "conflict {}  change {}  commit {}  {} sides  {} files ({} introduced)",
            self.id,
            change.map_or_else(String::new, |c| short_change(&c.change_id)),
            change.map_or_else(String::new, |c| short(&c.commit_id)),
            self.arity,
            self.files_total,
            self.introduced
        )?;
        if let Some(subject) = change.and_then(|c| c.description.lines().next()) {
            writeln!(w, "  {}", clean(subject))?;
        }
        if self.too_wide {
            writeln!(w, "more than 64 terms: sources are not reported")?;
        }
        for term in &self.terms {
            writeln!(
                w,
                "{:<7} {}  {}",
                term_name(term, &self.terms),
                clean(term.origin.as_deref().unwrap_or("-")),
                source_text(term.source.as_ref())
            )?;
            if let Some(line) = provenance_text(term.provenance.as_ref()) {
                writeln!(w, "        {line}")?;
            }
        }
        if let Some(line) = provenance_text(self.change_provenance.as_ref()) {
            writeln!(w, "owner   {line}")?;
        }
        if let Some(assignment) = &self.assignment {
            writeln!(
                w,
                "resolver {}  ({})",
                super::conflict_assign::resolver_text(assignment),
                assignment.id
            )?;
            self.render_escalation(assignment, w)?;
        }
        for file in &self.files {
            self.render_file(file, w)?;
        }
        if (self.files.len() as u64) < u64::from(self.files_total) {
            writeln!(
                w,
                "({} of {} conflicted files shown)",
                self.files.len(),
                self.files_total
            )?;
        }
        if self.files.iter().any(|file| !file.signals.is_empty()) {
            writeln!(
                w,
                "signals are found by line pattern; they suggest where to look and never decide"
            )?;
        }
        writeln!(
            w,
            "`verified`: the commit holds that side's content at the conflicted paths; `label`: only jj's label says so"
        )
    }
}

impl TextRow for Conflict {
    const HEADER: &'static [&'static str] =
        &["CHANGE", "CONFLICT", "SIDES", "FILES", "RESOLVER", "PATHS"];

    fn row(&self) -> Vec<String> {
        let sides: Vec<String> = self
            .terms
            .iter()
            .filter(|term| term.role.as_deref() == Some("side"))
            .map(|term| {
                let attribution = term
                    .source
                    .as_ref()
                    .and_then(|s| s.attribution.as_deref())
                    .unwrap_or("none");
                match agent_of(term) {
                    Some(agent) => format!("{} ({attribution})", clean(agent)),
                    None => attribution.to_owned(),
                }
            })
            .collect();
        let mut paths: Vec<String> = self
            .files
            .iter()
            .take(ROW_PATHS)
            .map(|file| clean(&file.path))
            .collect();
        if self.files_total as usize > paths.len() {
            paths.push("…".to_owned());
        }
        vec![
            self.change
                .as_ref()
                .map_or_else(String::new, |c| short_change(&c.change_id)),
            short(&self.id),
            sides.join(", "),
            format!("{} ({} new)", self.files_total, self.introduced),
            self.assignment
                .as_ref()
                .map_or_else(|| "-".to_owned(), super::conflict_assign::resolver_text),
            paths.join(" "),
        ]
    }
}

/// What `show --policy-input` prints: an input `reef policy check --input`
/// reads.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
struct PolicyInput {
    conflict: ConflictInput,
}

impl TextRender for PolicyInput {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        writeln!(w, "{text}")
    }
}

pub(crate) async fn run(ctx: &Ctx, global: &super::Global, args: Args) -> Result<(), CliError> {
    use super::conflict_assign as assign;
    match args.command {
        ConflictCommand::List(args) => Box::pin(list(ctx, args)).await,
        ConflictCommand::Show(args) => Box::pin(show(ctx, args)).await,
        ConflictCommand::Queue(args) => Box::pin(assign::queue(ctx, args)).await,
        ConflictCommand::Assignments(args) => Box::pin(assign::assignments(ctx, args)).await,
        ConflictCommand::Assignment(args) => Box::pin(assign::assignment(ctx, args)).await,
        ConflictCommand::Claim(args) => Box::pin(assign::claim(ctx, global, args)).await,
        ConflictCommand::Release(args) => Box::pin(assign::release(ctx, args)).await,
        ConflictCommand::Assign(args) => Box::pin(assign::assign(ctx, args)).await,
        ConflictCommand::Take(args) => Box::pin(assign::take(ctx, args)).await,
        ConflictCommand::Allow(args) => Box::pin(assign::allow(ctx, args)).await,
    }
}

async fn list(ctx: &Ctx, args: ListArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let found = ctx
        .call(Box::pin(ctx.client.list_conflicts(
            ListConflictsRequest {
                repo: scope.repo_id.clone(),
                workspace: scope.workspace_id(),
                revset: args.revisions.unwrap_or_default(),
                introduced_only: args.introduced,
                ..ListConflictsRequest::default()
            },
            args.limit,
        )))
        .await
        .map_err(|error| advice.refine(error))?;
    if found.more {
        ctx.out.note(&format!(
            "reef: more conflicts than --limit {}; raise it, or 0 for all",
            args.limit
        ));
    }
    let listed: Vec<Conflict> = found.items.iter().map(Conflict::from).collect();
    ctx.out.list_with(&listed, |listed| {
        listed.iter().map(BriefConflict::from).collect::<Vec<_>>()
    })
}

async fn show(ctx: &Ctx, args: ShowArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let revision = args.revision.unwrap_or_else(|| "@".to_owned());
    let found = ctx
        .call(Box::pin(ctx.client.get_conflict(GetConflictRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            revision,
            paths: args.paths,
            hunks: args.hunks,
            policy_input: args.policy_input,
            kind: match args.kind.as_str() {
                "tree" => v1::ConflictKind::Tree.into(),
                "undone_operation" => v1::ConflictKind::UndoneOperation.into(),
                _ => v1::ConflictKind::MissingDependency.into(),
            },
            ..GetConflictRequest::default()
        })))
        .await
        .map_err(|error| advice.refine(error))?;
    let conflict = found.conflict.unwrap_or_default();
    if args.policy_input {
        let input: PolicyInput = serde_json::from_str(&found.policy_input)
            .map_err(|_| super::repo::missing("policy input"))?;
        return ctx.out.object_with(&input, |input| input);
    }
    let mut shown = Conflict::from(&conflict);
    shown.intent = escalation_texts(ctx, &scope.repo_id, &shown).await?;
    ctx.out.object_with(&shown, BriefConflict::from)
}

/// R3.29: the escalation's question and answer, each one `GetComment`,
/// rendered as data. `None` when the conflict was never escalated.
async fn escalation_texts(
    ctx: &Ctx,
    repo: &str,
    conflict: &Conflict,
) -> Result<Option<IntentShown>, CliError> {
    let Some(escalation) = conflict
        .assignment
        .as_ref()
        .and_then(|assignment| assignment.escalation.as_ref())
    else {
        return Ok(None);
    };
    let read = |id: String| {
        let repo = repo.to_owned();
        let client = &ctx.client;
        ctx.call(Box::pin(client.get_comment(GetCommentRequest { repo, id })))
    };
    let question = read(escalation.help_request_id.clone()).await?;
    let comment = question.comment.unwrap_or_default();
    let asked = comment
        .help
        .as_ref()
        .map(|help| help.question.clone())
        .filter(|question| !question.trim().is_empty())
        .unwrap_or_else(|| comment.text.clone());
    let answer = match escalation.answer_id.clone() {
        None => None,
        Some(answer_id) => {
            let answered = read(answer_id).await?;
            answered.comment.map(|comment| IntentAnswer {
                id: comment.id.clone(),
                by: comment.author.as_ref().and_then(|author| {
                    [&author.agent, &author.identity]
                        .into_iter()
                        .find(|who| !who.is_empty())
                        .cloned()
                }),
                text: comment.text.clone(),
            })
        }
    };
    Ok(Some(IntentShown {
        help_request_id: escalation.help_request_id.clone(),
        question: asked,
        answer,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(clean("a\u{1b}[31mred"), "a\\u{1b}[31mred");
        assert_eq!(clean("tab\there"), "tab\\there");
        assert_eq!(clean("plain é"), "plain é");
        assert_eq!(clean("a\u{202e}b"), "a\\u{202e}b");
    }

    #[test]
    fn names_cover_every_value() {
        for n in 1..=2 {
            assert!(kind_name(n).is_some_and(|name| name != json::UNKNOWN));
        }
        for n in 1..=2 {
            assert!(role_name(n).is_some_and(|name| name != json::UNKNOWN));
        }
        for n in 1..=3 {
            assert!(attribution_name(n).is_some_and(|name| name != json::UNKNOWN));
        }
        for n in 1..=6 {
            assert!(file_kind_name(n).is_some_and(|name| name != json::UNKNOWN));
        }
        for n in 1..=5 {
            assert!(value_type_name(n).is_some_and(|name| name != json::UNKNOWN));
        }
    }
}
