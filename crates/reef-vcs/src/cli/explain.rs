//! `reef explain` (R3.37, ADR 0101): why lines of a file exist, or which
//! changes touched a symbol, with each change's agent, task, instruction,
//! landing and evidence.

use std::io;

use reef_api::v1::{self, ExplainChangesRequest, ExplainLinesRequest, QueryChangesRequest};
use reef_client::brief;
use reef_client::json::{self, HistoryCoverage, Signature, SymbolTouch};
use schemars::JsonSchema;
use serde::Serialize;

use super::advice::AdviceCtx;
use super::comment::{self, parse_lines};
use super::conflict::{self, ConflictSideProvenance};
use super::history::when;
use super::land::{self, Landing};
use super::out::TextRender;
use super::scope::{self, ReadArgs, Scope, ScopeArgs};
use super::{CliError, Ctx};

/// How many changes `--symbol` explains unless `--limit` says.
const DEFAULT_LIMIT: usize = 20;
/// The most changes one `--symbol` page may ask for.
const MAX_LIMIT: usize = 100;

/// `reef explain`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The file, relative to the current directory.
    #[arg(value_name = "PATH", conflicts_with = "symbol")]
    path: Option<String>,
    /// Lines to explain: `N` or `N-M`, 1-based.
    #[arg(long, value_name = "N[-M]", conflicts_with = "symbol")]
    lines: Option<String>,
    /// The revision; default `@` in a workspace, else `trunk()`.
    #[arg(short = 'r', long, value_name = "REV", conflicts_with = "symbol")]
    revision: Option<String>,
    /// Print each span's lines.
    #[arg(long, conflicts_with = "symbol")]
    text: bool,
    #[command(flatten)]
    read: ReadArgs,
    /// A symbol: `Class#method()` suffix, or a name.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with_all = ["path", "at_op", "at", "no_snapshot"]
    )]
    symbol: Option<String>,
    /// Only changes this agent wrote; repeatable.
    #[arg(long, value_name = "AGENT", conflicts_with = "path")]
    by: Vec<String>,
    /// Only changes whose provenance declared this model; repeatable.
    #[arg(long, value_name = "MODEL", conflicts_with = "path")]
    model: Vec<String>,
    /// Only changes written since then: an RFC 3339 time, or a duration ago (7d, 36h).
    #[arg(long, value_name = "WHEN", value_parser = when, conflicts_with = "path")]
    since: Option<std::time::SystemTime>,
    /// Only changes written before then, as --since.
    #[arg(long, value_name = "WHEN", value_parser = when, conflicts_with = "path")]
    until: Option<std::time::SystemTime>,
    /// Changes to explain, at most 100.
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_LIMIT,
        conflicts_with = "path"
    )]
    limit: usize,
    #[command(flatten)]
    scope: ScopeArgs,
}

fn short(change: &str) -> String {
    json::reverse_hex(change).chars().take(12).collect()
}

/// A tree id, whose hex is not reversed as a change's is.
fn short_tree(tree: &str) -> &str {
    &tree[..tree.len().min(12)]
}

/// One span, in JSON.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Span {
    /// The first line, from 1.
    pub(crate) start_line: u32,
    /// The last line, inclusive.
    pub(crate) end_line: u32,
    /// The commit that wrote them.
    pub(crate) commit_id: String,
    /// Its change, in hex.
    pub(crate) change_id: String,
    /// Where the first line is in that commit's version.
    pub(crate) origin_line: u32,
    /// The lines, with `--text`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
}

/// One declared instruction, in JSON.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Instruction {
    /// The declared SHA-256.
    pub(crate) sha256: String,
    /// How many records read declared it.
    pub(crate) records: u32,
    /// The first of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) first_recorded_at: Option<String>,
    /// The last of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_recorded_at: Option<String>,
    /// The newest instruction comment whose text has this hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) comment: Option<comment::Comment>,
}

/// One change explained, in JSON.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Explanation {
    /// The change, in hex.
    pub(crate) change_id: String,
    /// The same, in jj's reverse hex.
    pub(crate) change_id_reverse_hex: String,
    /// The commit explained; `null` when the change has no visible commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit_id: Option<String>,
    /// Its description's first line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subject: Option<String>,
    /// Its author.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<Signature>,
    /// `open`, `landed` or `abandoned`.
    pub(crate) outcome: String,
    /// R3.04's records of the change, re-verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provenance: Option<ConflictSideProvenance>,
    /// The instructions its verified records declared.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) instructions: Vec<Instruction>,
    /// How many distinct hashes they declared.
    pub(crate) instructions_total: u32,
    /// The newest landing that landed the change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) landing: Option<Landing>,
    /// The evidence that landing pinned.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) evidence: Vec<json::Evidence>,
    /// How many objects it pinned.
    pub(crate) evidence_total: u32,
    /// The symbol touches, in symbol mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) touches: Vec<SymbolTouch>,
}

/// `reef explain`'s answer, in JSON.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Explained {
    /// The revision's commit, in lines mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit_id: Option<String>,
    /// The file, in lines mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    /// How many lines the file has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) line_count: Option<u32>,
    /// The spans, in lines mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) spans: Vec<Span>,
    /// More than 1,000 spans: ask again from the next line.
    pub(crate) spans_truncated: bool,
    /// The symbol, in symbol mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symbol: Option<String>,
    /// Each change the answer explains.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) changes: Vec<Explanation>,
    /// How many changes the spans or the query named.
    pub(crate) changes_total: u32,
    /// How much history the query's answer covers, in symbol mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) coverage: Option<HistoryCoverage>,
    /// The operation the file was read at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) at_operation: Option<String>,
}

pub(crate) fn explanation_of(
    change: &v1::ChangeExplanation,
    touches: Vec<SymbolTouch>,
) -> Explanation {
    Explanation {
        change_id_reverse_hex: json::reverse_hex(&change.change_id),
        change_id: change.change_id.clone(),
        commit_id: (!change.commit_id.is_empty()).then(|| change.commit_id.clone()),
        subject: (!change.subject.is_empty()).then(|| change.subject.clone()),
        author: change.author.as_ref().map(Signature::from),
        outcome: json::change_outcome_name(change.outcome)
            .unwrap_or_default()
            .to_owned(),
        provenance: change.provenance.as_ref().map(conflict::provenance_of),
        instructions: change
            .instructions
            .iter()
            .map(|instruction| Instruction {
                sha256: instruction.sha256.clone(),
                records: instruction.records,
                first_recorded_at: instruction.first_recorded_at.as_ref().map(json::rfc3339),
                last_recorded_at: instruction.last_recorded_at.as_ref().map(json::rfc3339),
                comment: instruction.comment.as_ref().map(comment::Comment::from),
            })
            .collect(),
        instructions_total: change.instructions_total,
        landing: change.landing.as_ref().map(land::landing_of),
        evidence: change.evidence.iter().map(json::Evidence::from).collect(),
        evidence_total: change.evidence_total,
        touches,
    }
}

/// A lines answer as [`Explained`].
pub(crate) fn explained_lines(
    answer: v1::ExplainLinesResponse,
    at_operation: Option<String>,
) -> Explained {
    Explained {
        commit_id: Some(answer.commit_id),
        path: Some(answer.path),
        line_count: Some(answer.line_count),
        spans: answer
            .spans
            .iter()
            .map(|span| Span {
                start_line: span.start_line,
                end_line: span.end_line,
                commit_id: span.commit_id.clone(),
                change_id: span.change_id.clone(),
                origin_line: span.origin_line,
                text: (!span.text.is_empty()).then(|| span.text.clone()),
            })
            .collect(),
        spans_truncated: answer.spans_truncated,
        symbol: None,
        changes: answer
            .changes
            .into_iter()
            .map(|change| explanation_of(&change, Vec::new()))
            .collect(),
        changes_total: answer.changes_total,
        coverage: None,
        at_operation,
    }
}

/// Changes explained for `symbol` as [`Explained`].
pub(crate) fn explained_symbol(
    symbol: String,
    changes: Vec<v1::ChangeExplanation>,
    changes_total: u32,
    coverage: Option<HistoryCoverage>,
    touches: &std::collections::HashMap<String, Vec<SymbolTouch>>,
) -> Explained {
    Explained {
        commit_id: None,
        path: None,
        line_count: None,
        spans: Vec::new(),
        spans_truncated: false,
        symbol: Some(symbol),
        changes: changes
            .into_iter()
            .map(|change| {
                let touches = touches.get(&change.change_id).cloned().unwrap_or_default();
                explanation_of(&change, touches)
            })
            .collect(),
        changes_total,
        coverage,
        at_operation: None,
    }
}

/// The brief view of one span.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefSpan<'a> {
    start_line: u32,
    end_line: u32,
    change_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
}

/// The brief view of one instruction.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefInstruction<'a> {
    sha256: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    comment: Option<comment::BriefComment<'a>>,
}

/// The brief view of a change's provenance.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefProvenance<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_record: Option<brief::ProvenanceRecord<'a>>,
    records: u64,
    invalid_records: u64,
}

/// The brief view of one change.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefExplanation<'a> {
    change_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<&'a str>,
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    provenance: Option<BriefProvenance<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    instructions: Vec<BriefInstruction<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    landing: Option<land::BriefLanding<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    evidence: Vec<brief::Evidence<'a>>,
    #[serde(skip_serializing_if = "is_empty_slice")]
    touches: &'a [SymbolTouch],
}

fn is_empty_slice<T>(slice: &&[T]) -> bool {
    slice.is_empty()
}

/// `reef explain`'s brief view.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefExplained<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line_count: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    spans: Vec<BriefSpan<'a>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    spans_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<BriefExplanation<'a>>,
    changes_total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    at_operation: Option<&'a str>,
}

impl<'a> BriefExplained<'a> {
    fn of(explained: &'a Explained) -> Self {
        Self {
            commit_id: explained.commit_id.as_deref(),
            path: explained.path.as_deref(),
            line_count: explained.line_count,
            spans: explained
                .spans
                .iter()
                .map(|span| BriefSpan {
                    start_line: span.start_line,
                    end_line: span.end_line,
                    change_id: &span.change_id,
                    text: span.text.as_deref(),
                })
                .collect(),
            spans_truncated: explained.spans_truncated,
            symbol: explained.symbol.as_deref(),
            changes: explained
                .changes
                .iter()
                .map(|change| BriefExplanation {
                    change_id: &change.change_id,
                    subject: change.subject.as_deref(),
                    outcome: &change.outcome,
                    provenance: change
                        .provenance
                        .as_ref()
                        .map(|provenance| BriefProvenance {
                            latest_record: provenance
                                .latest_record
                                .as_ref()
                                .map(brief::ProvenanceRecord::from),
                            records: provenance.records,
                            invalid_records: provenance.invalid_records,
                        }),
                    instructions: change
                        .instructions
                        .iter()
                        .map(|instruction| BriefInstruction {
                            sha256: &instruction.sha256,
                            comment: instruction
                                .comment
                                .as_ref()
                                .map(comment::BriefComment::from),
                        })
                        .collect(),
                    landing: change.landing.as_ref().map(land::BriefLanding::of),
                    evidence: change.evidence.iter().map(brief::Evidence::from).collect(),
                    touches: &change.touches,
                })
                .collect(),
            changes_total: explained.changes_total,
            at_operation: explained.at_operation.as_deref(),
        }
    }
}

impl TextRender for Explained {
    #[expect(
        clippy::too_many_lines,
        reason = "one line per span, then one block per change"
    )]
    fn render(&self, w: &mut dyn io::Write) -> io::Result<()> {
        let subjects: std::collections::HashMap<&str, &str> = self
            .changes
            .iter()
            .map(|change| {
                (
                    change.change_id.as_str(),
                    change.subject.as_deref().unwrap_or(""),
                )
            })
            .collect();
        for span in &self.spans {
            let lines = if span.end_line > span.start_line {
                format!("{}-{}", span.start_line, span.end_line)
            } else {
                span.start_line.to_string()
            };
            writeln!(
                w,
                "{lines}  {:<12}  {}",
                short(&span.change_id),
                subjects.get(span.change_id.as_str()).copied().unwrap_or("")
            )?;
            if let Some(text) = &span.text {
                for line in text.split_inclusive('\n') {
                    write!(w, "  {line}")?;
                }
                if !text.ends_with('\n') {
                    writeln!(w)?;
                }
            }
        }
        for change in &self.changes {
            let Some(provenance) = &change.provenance else {
                writeln!(
                    w,
                    "{}  no provenance: written outside a Reef workspace",
                    short(&change.change_id)
                )?;
                if let Some(author) = &change.author {
                    writeln!(w, "  author {} <{}>", author.name, author.email)?;
                }
                continue;
            };
            let latest = provenance.latest_record.as_ref();
            let context = latest.map(|record| &record.context);
            let landing = change.landing.as_ref().map_or_else(String::new, |landing| {
                let when = landing
                    .finished_at
                    .clone()
                    .unwrap_or_else(|| landing.created_at.clone().unwrap_or_default());
                format!(
                    "  {} ({} into {}, {})",
                    landing.outcome, landing.id, landing.destination, when
                )
            });
            writeln!(
                w,
                "{}  {}{}",
                short(&change.change_id),
                change.subject.as_deref().unwrap_or(""),
                landing
            )?;
            if let Some(latest) = latest {
                let agent = latest.agent.as_deref().unwrap_or("an agent");
                let identity = latest
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.key.as_ref().map(|key| (identity, key)))
                    .map(|(identity, key)| {
                        format!(
                            " as {} {} ({})",
                            key.identity_kind.as_deref().unwrap_or("identity"),
                            key.identity,
                            identity.status.as_deref().unwrap_or("unbound")
                        )
                    })
                    .unwrap_or_default();
                let context = context.cloned().unwrap_or_default();
                let mut facts = Vec::new();
                if let Some(model) = context.model {
                    facts.push(format!("model {model}"));
                }
                if let Some(harness) = context.harness {
                    facts.push(format!("harness {harness}"));
                }
                if let Some(task) = context.task {
                    facts.push(format!("task {task}"));
                }
                writeln!(
                    w,
                    "  agent {agent}{identity}{}",
                    if facts.is_empty() {
                        String::new()
                    } else {
                        format!(", {}", facts.join(", "))
                    }
                )?;
            }
            for instruction in &change.instructions {
                match instruction
                    .comment
                    .as_ref()
                    .map(|comment| (&comment.text, &comment.id, comment.author.as_ref()))
                {
                    Some((text, id, author)) => writeln!(
                        w,
                        "  instruction {}  {:?} ({}, {})",
                        &instruction.sha256[..12.min(instruction.sha256.len())],
                        text,
                        id,
                        author
                            .and_then(|author| author.actor.as_deref())
                            .unwrap_or("unknown")
                    )?,
                    None => writeln!(
                        w,
                        "  instruction {}  (text not in Reef)",
                        &instruction.sha256[..12.min(instruction.sha256.len())]
                    )?,
                }
            }
            if change.evidence.is_empty() {
                writeln!(w, "  evidence: none pinned")?;
            } else {
                writeln!(w, "  evidence:")?;
                // The change's own trees: an object about another tree was
                // reused from it (R3.18), not given on this change.
                let own_trees: Vec<&str> = change
                    .landing
                    .as_ref()
                    .map(|landing| {
                        landing
                            .changes
                            .iter()
                            .flat_map(|landed| {
                                [
                                    Some(landed.queued_tree_id.as_str()),
                                    landed.tested_tree_id.as_deref(),
                                    landed.landed_tree_id.as_deref(),
                                ]
                                .into_iter()
                                .flatten()
                                .filter(|tree| !tree.is_empty())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for evidence in &change.evidence {
                    let target = evidence
                        .target
                        .as_deref()
                        .filter(|target| !target.is_empty())
                        .map(|target| format!("{target} "))
                        .unwrap_or_default();
                    let reused = if evidence.tree_id.is_empty()
                        || own_trees.contains(&evidence.tree_id.as_str())
                    {
                        String::new()
                    } else {
                        format!("  reused from tree {}", short_tree(&evidence.tree_id))
                    };
                    writeln!(
                        w,
                        "    {} {target}{} {}{reused}",
                        evidence.kind,
                        evidence.result.as_deref().unwrap_or(""),
                        evidence
                            .identity
                            .as_ref()
                            .and_then(|identity| identity.key.as_ref())
                            .map_or("", |key| key.identity.as_str())
                    )?;
                }
            }
            writeln!(
                w,
                "  {} records in {} session{}",
                provenance.records,
                provenance.sessions_total,
                if provenance.sessions_total == 1 {
                    ""
                } else {
                    "s"
                }
            )?;
            if provenance.invalid_records > 0 {
                writeln!(
                    w,
                    "  {} record{} do not verify",
                    provenance.invalid_records,
                    if provenance.invalid_records == 1 {
                        ""
                    } else {
                        "s"
                    }
                )?;
            }
            for touch in &change.touches {
                writeln!(
                    w,
                    "  {} {}",
                    touch.change.as_deref().unwrap_or("touched"),
                    touch.symbol
                )?;
            }
        }
        Ok(())
    }
}

/// What `reef explain` and the MCP `explain` tool ask for: a file's lines,
/// or the changes that touched a symbol.
#[derive(Debug, Default)]
pub(crate) struct Ask {
    /// The file, repository-relative (lines mode).
    pub(crate) path: Option<String>,
    /// `N` or `N-M`, 1-based; `None` for the whole file (lines mode).
    pub(crate) lines: Option<String>,
    /// The revision; `None` for `@` in a workspace, else `trunk()`.
    pub(crate) revision: Option<String>,
    /// Return each span's lines (lines mode).
    pub(crate) text: bool,
    /// The operation to read at; empty for the head (lines mode).
    pub(crate) at_operation: String,
    /// Read the last snapshot instead of snapshotting first (lines mode).
    pub(crate) skip_snapshot: bool,
    /// The symbol (symbol mode).
    pub(crate) symbol: Option<String>,
    /// Only changes these agents wrote (symbol mode).
    pub(crate) agents: Vec<String>,
    /// Only changes whose provenance declared these models (symbol mode).
    pub(crate) models: Vec<String>,
    /// Only changes written since then (symbol mode).
    pub(crate) since: Option<std::time::SystemTime>,
    /// Only changes written before then (symbol mode).
    pub(crate) until: Option<std::time::SystemTime>,
    /// Changes to explain, at most [`MAX_LIMIT`] (symbol mode).
    pub(crate) limit: usize,
}

impl Ask {
    /// The one mode `path` and `symbol` name: exactly one is required.
    pub(crate) fn of(path: Option<String>, symbol: Option<String>) -> Result<Self, CliError> {
        match (path, symbol) {
            (Some(path), None) => Ok(Self {
                path: Some(path),
                ..Self::default()
            }),
            (None, Some(symbol)) => Ok(Self {
                symbol: Some(symbol),
                ..Self::default()
            }),
            _ => Err(CliError::Usage("give a file, or --symbol".to_owned())),
        }
    }
}

/// One `explain` answer.
pub(crate) struct Answer {
    /// The spans or changes, as JSON.
    pub(crate) explained: Explained,
    /// Symbol mode: the query named another page.
    pub(crate) more: bool,
}

/// The one explanation the CLI and the MCP tool share: build the request,
/// call the RPC, and shape the answer.
pub(crate) async fn explain(ctx: &Ctx, scope: &Scope, ask: Ask) -> Result<Answer, CliError> {
    if let Some(path) = ask.path {
        let (start_line, end_line) = match &ask.lines {
            Some(lines) => parse_lines(lines)?,
            None => (0, 0),
        };
        let revision = ask.revision.unwrap_or_else(|| {
            if scope.workspace.is_some() {
                "@".to_owned()
            } else {
                "trunk()".to_owned()
            }
        });
        let at_operation = ask.at_operation;
        let answer = ctx
            .call(ctx.client.explain_lines(ExplainLinesRequest {
                repo: scope.repo_id.clone(),
                workspace: scope.workspace_id(),
                revision,
                path,
                start_line,
                end_line,
                include_text: ask.text,
                at_operation: at_operation.clone(),
                skip_snapshot: ask.skip_snapshot,
            }))
            .await?;
        return Ok(Answer {
            explained: explained_lines(answer, (!at_operation.is_empty()).then_some(at_operation)),
            more: false,
        });
    }
    let symbol = ask.symbol.unwrap_or_default();
    let limit = ask.limit.clamp(1, MAX_LIMIT);
    let page = ctx
        .call(ctx.client.query_changes(QueryChangesRequest {
            repo: scope.repo_id.clone(),
            symbols: vec![symbol.clone()],
            agents: ask.agents,
            models: ask.models,
            since: ask.since.map(prost_types::Timestamp::from),
            until: ask.until.map(prost_types::Timestamp::from),
            page_size: i32::try_from(limit).unwrap_or(i32::MAX),
            ..QueryChangesRequest::default()
        }))
        .await?;
    let more = !page.next_page_token.is_empty();
    let ids: Vec<String> = page
        .changes
        .iter()
        .map(|change| change.change_id.clone())
        .collect();
    let touches: std::collections::HashMap<String, Vec<SymbolTouch>> = page
        .changes
        .iter()
        .map(|change| {
            (
                change.change_id.clone(),
                change.touches.iter().map(SymbolTouch::from).collect(),
            )
        })
        .collect();
    let changes = if ids.is_empty() {
        Vec::new()
    } else {
        ctx.call(ctx.client.explain_changes(ExplainChangesRequest {
            repo: scope.repo_id.clone(),
            change_ids: ids.clone(),
        }))
        .await?
        .changes
    };
    Ok(Answer {
        explained: explained_symbol(
            symbol,
            changes,
            u32::try_from(ids.len()).unwrap_or(u32::MAX),
            page.coverage.as_ref().map(HistoryCoverage::from),
            &touches,
        ),
        more,
    })
}

pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<(), CliError> {
    let ask = Ask::of(args.path, args.symbol)?;
    if let Some(path) = ask.path.clone() {
        let scope = scope::resolve(ctx, &args.scope).await?;
        let advice = AdviceCtx {
            operation_given: args.read.at.given(),
            snapshots_first: !args.read.no_snapshot,
            ..AdviceCtx::new(&scope)
        };
        let path = scope::given_paths(&scope, &[path])?
            .pop()
            .unwrap_or_default();
        let at_operation = args.read.at_operation(ctx, &scope).await?;
        let answer = explain(
            ctx,
            &scope,
            Ask {
                path: Some(path),
                lines: args.lines,
                revision: args.revision,
                text: args.text,
                at_operation,
                skip_snapshot: args.read.no_snapshot,
                ..Ask::default()
            },
        )
        .await
        .map_err(|error| advice.refine(error))?;
        return ctx.out.object_with(&answer.explained, BriefExplained::of);
    }
    let scope = scope::resolve_repo_only(ctx, args.scope.repo.as_deref()).await?;
    let advice = AdviceCtx::new(&scope);
    let answer = explain(
        ctx,
        &scope,
        Ask {
            symbol: ask.symbol,
            agents: args.by,
            models: args.model,
            since: args.since,
            until: args.until,
            limit: args.limit,
            ..Ask::default()
        },
    )
    .await
    .map_err(|error| advice.refine(error))?;
    if answer.more {
        ctx.out
            .note("reef: more changes touched it; raise --limit or narrow with --since");
    }
    ctx.out.object_with(&answer.explained, BriefExplained::of)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 32: an evidence line names its target, and an object about a tree
    // other than the change's queued, tested or landed tree says the tree it
    // was reused from.
    #[test]
    fn evidence_names_its_target_and_reused_tree() {
        let queued = "1111111111111111111111111111111111111111";
        let tested = "2222222222222222222222222222222222222222";
        let landed = "3333333333333333333333333333333333333333";
        let parent = "8f2c0b7d5e4a39182736455463728190a1b2c3d4";
        let evidence = |tree: &str, target: &str| v1::Evidence {
            evidence_id: format!("e-{target}"),
            tree_id: tree.to_owned(),
            kind: "test".to_owned(),
            result: v1::EvidenceResult::Pass.into(),
            target: target.to_owned(),
            identity: Some(v1::KeyIdentity {
                key: Some(v1::SessionKey {
                    identity: "ci".to_owned(),
                    ..v1::SessionKey::default()
                }),
                ..v1::KeyIdentity::default()
            }),
            ..v1::Evidence::default()
        };
        let message = v1::ChangeExplanation {
            change_id: "0123456789abcdef0123456789abcdef".to_owned(),
            commit_id: "4444444444444444444444444444444444444444".to_owned(),
            outcome: v1::ChangeOutcome::Landed.into(),
            provenance: Some(v1::ConflictSideProvenance::default()),
            landing: Some(v1::Landing {
                changes: vec![v1::LandedChange {
                    change_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    queued_tree_id: queued.to_owned(),
                    tested_tree_id: tested.to_owned(),
                    landed_tree_id: landed.to_owned(),
                    ..v1::LandedChange::default()
                }],
                ..v1::Landing::default()
            }),
            evidence: vec![evidence(tested, "crates/a"), evidence(parent, "crates/b")],
            ..v1::ChangeExplanation::default()
        };
        let explained = Explained {
            commit_id: None,
            path: None,
            line_count: None,
            spans: Vec::new(),
            spans_truncated: false,
            symbol: None,
            changes: vec![explanation_of(&message, Vec::new())],
            changes_total: 1,
            coverage: None,
            at_operation: None,
        };
        let mut out = Vec::new();
        explained.render(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        for line in [
            "    test crates/a pass ci",
            "    test crates/b pass ci  reused from tree 8f2c0b7d5e4a",
        ] {
            assert!(text.lines().any(|got| got == line), "{line:?} in\n{text}");
        }
    }
}
