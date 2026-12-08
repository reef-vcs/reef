//! `reef policy` (R3.07, ADR 0061): a repository's `reef-policy.toml`,
//! checked offline, evaluated over a change by the daemon, and started
//! from a template.
//!
//! `check` needs no daemon: it loads a file with `reef-policy`, and with
//! `--input` evaluates it over an input as `reef schema policy input`
//! describes. `eval` asks the daemon (`EvaluatePolicy`), which reads the
//! policy from `trunk()` unless told otherwise, never from the change.
//! `simulate` (R3.08) asks the daemon (`SimulatePolicy`) how a proposed
//! policy would have judged recent landings, page by page.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use reef_api::v1::{self, EvaluatePolicyRequest, ReadFileRequest};
use reef_policy::{
    AffectedTarget, CachedTree, Case, ConflictDecision, Decision, Diagnostic, EarlierRule,
    EarlierVersion, Evaluation, InputSummary, Need, Policy, RuleKind, RuleResult, Selection,
    SignoffNeed, Status, Transferred, Unbound, VerifiedSigner,
};
use schemars::JsonSchema;
use serde::Serialize;

use super::out::{Out, TextRender};
use super::scope::{self, ScopeArgs};
use super::{CliError, Ctx};
use reef_error::{Advice, ErrorKind};

/// `reef policy`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    command: PolicyCommand,
}

#[derive(Debug, clap::Subcommand)]
enum PolicyCommand {
    /// Check a policy file without a daemon: its keys, references, patterns and CEL; --input evaluates it.
    #[command(after_help = "Example: reef policy check reef-policy.toml --input in.json")]
    Check(CheckArgs),
    /// Evaluate the repository's policy over a change: the decision, and what is missing.
    #[command(after_help = "Example: reef policy eval -r @ --require-allow")]
    Eval(EvalArgs),
    /// Judge recent landings with a proposed policy: what it would have blocked, and why.
    #[command(
        after_help = "Example: reef policy simulate --policy-file reef-policy.toml --limit 50"
    )]
    Simulate(SimulateArgs),
    /// Write a starter reef-policy.toml here: this machine's executor must pass `test`.
    #[command(after_help = "Example: reef policy init --stdout")]
    Init(InitArgs),
}

/// `reef policy check`.
#[derive(Debug, clap::Args)]
struct CheckArgs {
    /// The policy file; reef-policy.toml in this directory when not given.
    #[arg(value_name = "FILE", conflicts_with = "revision")]
    file: Option<PathBuf>,
    /// Check the reef-policy.toml at this revision instead, read through the daemon.
    #[arg(short = 'r', long = "revision", value_name = "REV")]
    revision: Option<String>,
    /// Also evaluate it over this input (JSON; - for stdin), as `reef schema policy input` describes.
    #[arg(long, value_name = "FILE")]
    input: Option<PathBuf>,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef policy eval`.
#[derive(Debug, clap::Args)]
struct EvalArgs {
    /// The change judged [default: the workspace's change].
    #[arg(short = 'r', long = "revision", value_name = "REV")]
    revision: Option<String>,
    /// Read reef-policy.toml at this revision instead of `trunk()`.
    #[arg(long, value_name = "REV", conflicts_with = "policy_file")]
    policy_revision: Option<String>,
    /// Evaluate this file's text instead of a revision's policy.
    #[arg(long, value_name = "FILE")]
    policy_file: Option<PathBuf>,
    /// Print the input the policy saw, as JSON (for `reef policy check --input`).
    #[arg(long)]
    input_json: bool,
    /// Exit 5 unless the decision is allow.
    #[arg(long)]
    require_allow: bool,
    /// Judge the change's stack as `reef land` would: each change not yet on the destination, bottom first; --policy-revision names the destination bookmark.
    #[arg(long, conflicts_with = "input_json")]
    stack: bool,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef policy simulate`.
#[derive(Debug, clap::Args)]
struct SimulateArgs {
    /// The proposed policy file; reef-policy.toml in this directory when neither this nor --policy-revision is given.
    #[arg(long, value_name = "FILE", conflicts_with = "policy_revision")]
    policy_file: Option<PathBuf>,
    /// Simulate the reef-policy.toml at this revision instead, such as a change that edits it.
    #[arg(long, value_name = "REV")]
    policy_revision: Option<String>,
    /// The landings, a revset read newest first; every non-merge ancestor of `trunk()` when not given.
    #[arg(short = 'r', long = "revisions", value_name = "REVSET")]
    revisions: Option<String>,
    /// The most landings to judge, newest first: 1 to 1000.
    #[arg(long, value_name = "N", default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    limit: u32,
    /// Compare with the reef-policy.toml at this revision instead of `trunk()`.
    #[arg(long, value_name = "REV", conflicts_with = "no_baseline")]
    baseline_revision: Option<String>,
    /// Judge with the proposed policy alone, with no baseline.
    #[arg(long)]
    no_baseline: bool,
    /// List every landing in text, not only those the proposed policy blocks.
    #[arg(long)]
    all: bool,
    /// Include each landing's full evaluations in JSON.
    #[arg(long)]
    evaluations: bool,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef policy init`.
#[derive(Debug, clap::Args)]
struct InitArgs {
    /// Print the starter file instead of writing it.
    #[arg(long)]
    stdout: bool,
}

impl Args {
    /// Whether the command needs no daemon: `check` of a file. (`init`
    /// asks one for the default identity's name, and names a placeholder
    /// when that call fails.)
    pub(crate) fn is_offline(&self) -> bool {
        matches!(&self.command, PolicyCommand::Check(args) if args.revision.is_none())
    }

    /// Runs an offline command.
    pub(crate) fn run_offline(self, out: &Out) -> Result<(), CliError> {
        match self.command {
            PolicyCommand::Check(args) => {
                let path = args
                    .file
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(reef_policy::POLICY_PATH));
                let bytes = std::fs::read(&path).map_err(|source| CliError::Io {
                    op: "read",
                    path: path.clone(),
                    source,
                })?;
                check(
                    out,
                    &path.display().to_string(),
                    &bytes,
                    args.input.as_deref(),
                )
            }
            _ => Ok(()),
        }
    }
}

/// What `reef policy check` prints.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyCheck {
    /// The file checked, as named, or `<rev>:reef-policy.toml`.
    pub(crate) path: String,
    /// The SHA-256 of its bytes.
    pub(crate) sha256: String,
    /// Its format version.
    pub(crate) version: u32,
    /// Its rules: the built-in ones first, then in file order.
    pub(crate) rules: Vec<String>,
    /// What loads but cannot work as written, such as a `presence =
    /// "user_verified"` no passkey in `[passkeys]` can meet (R3.43).
    pub(crate) warnings: Vec<Diagnostic>,
    /// With `--input`, the evaluation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) evaluation: Option<Evaluation>,
    /// With a conflict `--input`, the tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conflict: Option<ConflictDecision>,
}

/// Which policy an evaluation used.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub(crate) struct PolicySource {
    /// The policy revision as requested; empty for a file's text.
    pub(crate) revision: String,
    /// The commit it resolved to.
    pub(crate) commit_id: String,
    /// `reef-policy.toml`, or the file named.
    pub(crate) path: String,
    /// The file's blob id at that commit.
    pub(crate) blob_id: String,
    /// The SHA-256 of the bytes evaluated; empty for no file.
    pub(crate) sha256: String,
    /// The format version read.
    pub(crate) version: u32,
    /// The policy came from `--policy-file`.
    pub(crate) from_request: bool,
}

/// What `reef policy eval` prints.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyEvaluated {
    /// Which policy.
    pub(crate) source: PolicySource,
    /// The change judged.
    pub(crate) change_id: String,
    /// Its commit.
    pub(crate) commit_id: String,
    /// Its tree; empty when conflicted.
    pub(crate) tree_id: String,
    /// The operation it was read at.
    pub(crate) at_operation: String,
    /// The evaluation.
    #[serde(flatten)]
    pub(crate) evaluation: Evaluation,
    /// With `--input-json`, the input the policy saw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input_json: Option<serde_json::Value>,
    /// With `--stack` (R3.45): every change of the stack as `reef land`
    /// would judge it, bottom first. The evaluation above is the
    /// revision's own, or the first refused change's when the stack stops
    /// below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stack: Option<StackEvaluated>,
}

/// The stack `EvaluatePolicy` judged (R3.45).
fn stack_of(response: &v1::EvaluatePolicyResponse) -> StackEvaluated {
    StackEvaluated {
        prefix: response.prefix,
        members: response
            .members
            .iter()
            .map(|member| StackMember {
                change_id_reverse_hex: reef_client::json::reverse_hex(&member.change_id),
                commit_id: member.commit_id.clone(),
                passes: member.passes,
                reason: (!member.reason.is_empty()).then(|| member.reason.clone()),
                message: member.message.clone(),
            })
            .collect(),
    }
}

/// `reef policy eval --stack`: a stack as the gate would judge it.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct StackEvaluated {
    /// How many changes, from the bottom, landing would queue now.
    pub(crate) prefix: u32,
    /// Each change, bottom first.
    pub(crate) members: Vec<StackMember>,
}

/// One change of a judged stack.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct StackMember {
    /// The change, in jj's reverse hex.
    pub(crate) change_id_reverse_hex: String,
    /// Its commit.
    pub(crate) commit_id: String,
    /// Whether landing would queue it.
    pub(crate) passes: bool,
    /// Why not: `policy`, `conflicted`, `alone`, `unlanded_parents` and the
    /// other landing reasons; `null` when it passes.
    pub(crate) reason: Option<String>,
    /// What the gate would say.
    pub(crate) message: String,
}

/// What `reef policy init` prints.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyInit {
    /// The file written.
    pub(crate) path: String,
    /// The identity named as owner and attestor.
    pub(crate) owner: String,
    /// The owner is a placeholder: no daemon answered with a default
    /// identity.
    pub(crate) placeholder: bool,
}

/// The brief view of an evaluation: the decision, and each rule that
/// blocks with the evidence kinds it misses.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefEvaluation<'a> {
    decision: Decision,
    sha256: &'a str,
    blocking: Vec<BriefRule<'a>>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BriefRule<'a> {
    name: &'a str,
    status: Status,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing: Vec<&'a str>,
}

impl<'a> BriefEvaluation<'a> {
    pub(crate) fn of(evaluation: &'a Evaluation) -> BriefEvaluation<'a> {
        BriefEvaluation {
            decision: evaluation.decision,
            sha256: &evaluation.sha256,
            blocking: evaluation
                .rules
                .iter()
                .filter(|rule| matches!(rule.status, Status::Unsatisfied | Status::Error))
                .map(|rule| BriefRule {
                    name: &rule.name,
                    status: rule.status,
                    missing: rule.missing.iter().map(|need| need.kind.as_str()).collect(),
                })
                .collect(),
        }
    }
}

fn decision_word(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Block => "block",
        Decision::NoPolicy => "no policy",
        Decision::InvalidPolicy => "invalid policy",
    }
}

fn status_word(status: Status) -> &'static str {
    match status {
        Status::Satisfied => "satisfied",
        Status::Unsatisfied => "unsatisfied",
        Status::NotApplicable => "not applicable",
        Status::Error => "error",
    }
}

/// The most `missing:` or `failed:` lines one rule prints before the rest
/// are counted (R3.19): enough to act on, short enough to read.
const MAX_NEED_LINES: usize = 20;

/// The rules that are not satisfied, in text.
#[expect(
    clippy::too_many_lines,
    reason = "one block per field of a rule, in a fixed order"
)]
pub(crate) fn render_rules(w: &mut dyn Write, evaluation: &Evaluation) -> io::Result<()> {
    let mut rest = 0;
    for rule in &evaluation.rules {
        if !matches!(rule.status, Status::Unsatisfied | Status::Error) {
            rest += 1;
            continue;
        }
        writeln!(w, "{}: {}", rule.name, status_word(rule.status))?;
        if !rule.message.is_empty() {
            writeln!(w, "  {}", rule.message)?;
        }
        let need = |need: &Need| {
            let target = if need.target.is_empty() {
                String::new()
            } else {
                format!(" ({})", need.target)
            };
            format!("{}{target} from {}", need.kind, need.attestors.join(" or "))
        };
        for missing in rule.missing.iter().take(MAX_NEED_LINES) {
            writeln!(w, "  missing: {}", need(missing))?;
            for rejected in &missing.rejected {
                writeln!(
                    w,
                    "    rejected: {} ({})",
                    short(&rejected.evidence_id),
                    rejected.why
                )?;
            }
            let listed = i64::try_from(missing.rejected.len()).unwrap_or(i64::MAX);
            if missing.rejected_total > listed {
                writeln!(w, "    ... {} rejected in all", missing.rejected_total)?;
            }
        }
        if rule.missing.len() > MAX_NEED_LINES {
            writeln!(
                w,
                "  ... {} more missing",
                rule.missing.len() - MAX_NEED_LINES
            )?;
        }
        for failed in rule.failed.iter().take(MAX_NEED_LINES) {
            writeln!(
                w,
                "  failed: {} ({})",
                need(failed),
                failed.evidence_ids.join(", ")
            )?;
        }
        if rule.failed.len() > MAX_NEED_LINES {
            writeln!(
                w,
                "  ... {} more failed",
                rule.failed.len() - MAX_NEED_LINES
            )?;
        }
        for transferred in rule
            .transferred
            .iter()
            .filter(|transferred| transferred.from != "unaffected")
        {
            writeln!(w, "{}", transferred_line(transferred))?;
        }
        let (reused, more) = reused_lines(rule.transferred.iter());
        for line in &reused {
            writeln!(w, "  reused: {line}")?;
        }
        if more > 0 {
            writeln!(w, "  ... {more} more reused")?;
        }
        if let Some(signoff) = &rule.signoff
            && signoff.have < signoff.count
        {
            let mut who = signoff.groups.clone();
            who.extend(signoff.identities.iter().cloned());
            writeln!(
                w,
                "  sign-off: {} of {} from {}",
                signoff.have,
                signoff.count,
                who.join(", ")
            )?;
        }
        for path in &rule.paths {
            writeln!(w, "  path: {path}")?;
        }
        if rule.paths_total > i64::try_from(rule.paths.len()).unwrap_or(i64::MAX) {
            writeln!(w, "  ... {} paths in all", rule.paths_total)?;
        }
    }
    writeln!(
        w,
        "{rest} other rule{} satisfied or not applicable",
        if rest == 1 { "" } else { "s" }
    )?;
    for signer in &evaluation.verified {
        writeln!(
            w,
            "passkey {} of {} at {} on evidence {}: {}",
            signer.passkey.get(..12).unwrap_or(&signer.passkey),
            signer.identity,
            if signer.origin.is_empty() {
                "-"
            } else {
                &signer.origin
            },
            signer.evidence_id.get(..12).unwrap_or(&signer.evidence_id),
            match signer.unpinned.as_str() {
                _ if signer.pinned => "pinned, counts as user_verified",
                "origin" => "pinned in [passkeys] at another origin, counts as none",
                _ => "not pinned in [passkeys], counts as none",
            }
        )?;
    }
    render_earlier(w, evaluation)?;
    render_cached(w, evaluation)?;
    render_unbound(w, evaluation)?;
    for diagnostic in &evaluation.diagnostics {
        writeln!(w, "warning: {diagnostic}")?;
    }
    Ok(())
}

/// The most pairs one `reused:` line names before the rest are counted
/// (R3.18): enough to see what was reused, short enough to read.
const MAX_REUSED_PAIRS: usize = 10;

/// One `transferred:` line: from the submitted tree (R3.15), an earlier
/// version (R3.48), or one stored before revision 66, which has no `from`
/// and reads by `commit` (empty: submitted, set: earlier).
fn transferred_line(transferred: &Transferred) -> String {
    let target = if transferred.target.is_empty() {
        String::new()
    } else {
        format!(":{}", transferred.target)
    };
    match transferred.from.as_str() {
        "submitted" => format!(
            "  transferred: {}{target} from the submitted tree {} ({})",
            transferred.kind,
            short(&transferred.tree),
            transferred.rule
        ),
        "earlier" => format!(
            "  transferred: {}{target} from earlier {}, {} ({})",
            transferred.kind,
            short(&transferred.commit),
            transferred.edit,
            transferred.rule
        ),
        // An evaluation stored before revision 66 has no `from`.
        _ if transferred.commit.is_empty() => format!(
            "  transferred: {}{target} from the submitted tree {} ({})",
            transferred.kind,
            short(&transferred.tree),
            transferred.rule
        ),
        _ => format!(
            "  transferred: {}{target} from earlier {}, {} ({})",
            transferred.kind,
            short(&transferred.commit),
            transferred.edit,
            transferred.rule
        ),
    }
}

/// The pairs a rule reused from a related tree (R3.18), grouped by the tree
/// and rule they came from: `test:crates/b, test:crates/c from parent
/// 1a2b3c4d5e6f (unaffected-crates)`. At most [`MAX_REUSED_PAIRS`] pairs are
/// named; the rest are counted.
pub(crate) fn reused_lines<'a>(
    transferred: impl IntoIterator<Item = &'a Transferred>,
) -> (Vec<String>, i64) {
    type Group<'a> = ((&'a str, &'a str, &'a str), Vec<String>);
    let mut groups: Vec<Group<'_>> = Vec::new();
    for transferred in transferred
        .into_iter()
        .filter(|transferred| transferred.from == "unaffected")
    {
        let name = if transferred.target.is_empty() {
            transferred.kind.clone()
        } else {
            format!("{}:{}", transferred.kind, transferred.target)
        };
        match groups.last_mut() {
            Some(((relation, commit, rule), names))
                if *relation == transferred.relation.as_str()
                    && *commit == transferred.commit.as_str()
                    && *rule == transferred.rule.as_str() =>
            {
                names.push(name);
            }
            _ => groups.push((
                (
                    transferred.relation.as_str(),
                    transferred.commit.as_str(),
                    transferred.rule.as_str(),
                ),
                vec![name],
            )),
        }
    }
    let mut lines = Vec::new();
    let mut named = 0usize;
    let mut more = 0i64;
    for ((relation, commit, rule), names) in groups {
        let room = MAX_REUSED_PAIRS.saturating_sub(named);
        let taken = names.len().min(room);
        more += i64::try_from(names.len() - taken).unwrap_or(i64::MAX);
        if taken == 0 {
            continue;
        }
        named += taken;
        lines.push(format!(
            "{} from {relation} {} ({rule})",
            names[..taken].join(", "),
            short(commit)
        ));
    }
    (lines, more)
}

/// One line per related tree an evaluation was offered (R3.18), and what
/// each rule and kind made of its checks: how many targets run and which,
/// with why, or why every target does.
pub(crate) fn render_cached(w: &mut dyn Write, evaluation: &Evaluation) -> io::Result<()> {
    for tree in &evaluation.cached {
        for selection in &tree.selections {
            writeln!(w, "{}", selection_line(tree, selection))?;
        }
    }
    Ok(())
}

/// The words for why every target of a kind is affected.
fn full_words(tree: &CachedTree, selection: &Selection) -> String {
    match selection.full.as_str() {
        "unread" => "the trees could not be compared whole".to_owned(),
        "unchanged" => format!(
            "{} changed, which the rule's unchanged names",
            selection.path
        ),
        "outside" => format!("{} is in no target", selection.path),
        "whole" => format!(
            "{} is checked whole and {} changed",
            selection.kind, selection.path
        ),
        "not_indexed" => format!(
            "the symbol index has not indexed this tree yet (`reef symbols index -r {}`)",
            short(&tree.commit)
        ),
        "disabled" => "the symbol index is off".to_owned(),
        "too_many_files" => "more than 1,000 files differ".to_owned(),
        "capped" => "a changed name has more call sites than Reef reads".to_owned(),
        "failed" => "the symbol index failed (see the daemon log)".to_owned(),
        other => other.to_owned(),
    }
}

/// The words for why one target is affected: `crates/a (touched
/// crates/a/src/lib.rs)`, `crates/c (calls helper_b)`, `crates/c (uses
/// crates/b)`.
fn affected_words(affected: &AffectedTarget) -> String {
    let why = match affected.why.as_str() {
        "path" => format!("touched {}", affected.via),
        "calls" => format!("calls {}", affected.via),
        "uses" => format!("uses {}", affected.via),
        other => format!("{other} {}", affected.via),
    };
    format!("{} ({why})", affected.target)
}

/// `cached parent 1a2b3c4d5e6f: unaffected-crates test runs 1 of 3 targets:
/// crates/a (touched crates/a/src/lib.rs)`, or why every target runs, or
/// that the rule does not apply, with `(report: would reuse 2)` in report
/// mode.
fn selection_line(tree: &CachedTree, selection: &Selection) -> String {
    let head = format!(
        "cached {} {}: {} {}",
        tree.relation,
        short(&tree.commit),
        selection.rule,
        selection.kind
    );
    let report = if selection.mode == "report" {
        format!(" (report: would reuse {})", selection.reused)
    } else {
        String::new()
    };
    if !selection.applies {
        return format!("{head} does not apply ({})", selection.why);
    }
    if !selection.full.is_empty() {
        return format!(
            "{head} runs every target: {}{report}",
            full_words(tree, selection)
        );
    }
    let listed = i64::try_from(selection.affected.len()).unwrap_or(i64::MAX);
    let more = (selection.affected_total - listed).max(0);
    let names: Vec<String> = selection.affected.iter().map(affected_words).collect();
    let listed_names = if names.is_empty() {
        String::new()
    } else {
        let rest = if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        };
        format!(": {}{rest}", names.join(", "))
    };
    format!(
        "{head} runs {} of {} targets{listed_names}{report}",
        selection.affected_total, selection.targets_total
    )
}

/// One line per earlier version of the change (R3.48), and what each
/// `from = "earlier"` rule made of it.
pub(crate) fn render_earlier(w: &mut dyn Write, evaluation: &Evaluation) -> io::Result<()> {
    for version in &evaluation.earlier {
        writeln!(w, "{}", earlier_line(evaluation, version))?;
    }
    Ok(())
}

/// One line per person's pass on the judged tree that did not count, and how
/// many more there were (#477).
pub(crate) fn render_unbound(w: &mut dyn Write, evaluation: &Evaluation) -> io::Result<()> {
    for unbound in &evaluation.unbound {
        let given = match unbound.why.as_str() {
            "diff" => format!(", given on {}, whose diff differs", short(&unbound.commit)),
            "base_unknown" => format!(
                ", given on {}, from before Reef recorded its base",
                short(&unbound.commit)
            ),
            _ => ", stored without this change".to_owned(),
        };
        writeln!(
            w,
            "not counted: {} by {}{given}",
            unbound.kind, unbound.identity
        )?;
    }
    let listed = i64::try_from(evaluation.unbound.len()).unwrap_or(i64::MAX);
    if evaluation.unbound_total > listed {
        writeln!(
            w,
            "not counted: and {} more",
            evaluation.unbound_total - listed
        )?;
    }
    Ok(())
}

fn earlier_line(evaluation: &Evaluation, version: &EarlierVersion) -> String {
    let edit = match (version.edit.as_str(), version.edited.first()) {
        ("amended", Some(first)) if version.edited_total > 1 => {
            format!("amended at {first} and {} more", version.edited_total - 1)
        }
        ("amended", Some(first)) => format!("amended at {first}"),
        (edit, _) => edit.to_owned(),
    };
    let verdicts: Vec<String> = version
        .rules
        .iter()
        .map(|rule| {
            if !rule.applies {
                let path = if rule.path.is_empty() {
                    String::new()
                } else {
                    format!(" {}", rule.path)
                };
                return format!("{} does not apply ({}{path})", rule.rule, rule.why);
            }
            let mut pairs: Vec<String> = Vec::new();
            for transferred in evaluation
                .rules
                .iter()
                .flat_map(|result| &result.transferred)
            {
                if transferred.commit != version.commit || transferred.rule != rule.rule {
                    continue;
                }
                let pair = if transferred.target.is_empty() {
                    transferred.kind.clone()
                } else {
                    format!("{}:{}", transferred.kind, transferred.target)
                };
                if !pairs.contains(&pair) {
                    pairs.push(pair);
                }
            }
            if pairs.is_empty() {
                format!("{} carried nothing", rule.rule)
            } else {
                format!("{} carried {}", rule.rule, pairs.join(", "))
            }
        })
        .collect();
    format!(
        "earlier {} ({edit}): {}",
        short(&version.commit),
        verdicts.join("; ")
    )
}

impl TextRender for PolicyCheck {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}: policy version {} loads", self.path, self.version)?;
        writeln!(w, "rules: {}", self.rules.join(", "))?;
        for warning in &self.warnings {
            writeln!(w, "warning: {warning}")?;
        }
        if let Some(evaluation) = &self.evaluation {
            writeln!(w, "decision: {}", decision_word(evaluation.decision))?;
            render_rules(w, evaluation)?;
        }
        if let Some(conflict) = &self.conflict {
            let by = conflict.rule.map_or_else(
                || "[conflicts]".to_owned(),
                |rule| format!("conflicts.rule[{rule}]"),
            );
            writeln!(
                w,
                "conflict tier: {} ({} attempts; {by})",
                serde_json::to_value(conflict.tier)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                conflict.attempts
            )?;
        }
        Ok(())
    }
}

impl TextRender for PolicyEvaluated {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        if let Some(stack) = &self.stack {
            writeln!(
                w,
                "stack: {} of {} would be queued",
                stack.prefix,
                stack.members.len()
            )?;
            for member in &stack.members {
                let verdict = match &member.reason {
                    None => "allow".to_owned(),
                    Some(reason) => format!("{reason}: {}", member.message),
                };
                writeln!(w, "  {} {verdict}", short(&member.change_id_reverse_hex))?;
            }
        }
        writeln!(w, "decision: {}", decision_word(self.evaluation.decision))?;
        let source = &self.source;
        if source.from_request {
            writeln!(
                w,
                "policy: {} (sha256 {})",
                source.path,
                short(&source.sha256)
            )?;
        } else if source.blob_id.is_empty() {
            writeln!(
                w,
                "policy: none in {} at {}",
                reef_policy::POLICY_PATH,
                short(&source.commit_id)
            )?;
        } else {
            writeln!(
                w,
                "policy: {} at {} ({}, sha256 {})",
                source.path,
                source.revision,
                short(&source.commit_id),
                short(&source.sha256)
            )?;
        }
        writeln!(
            w,
            "change: {} at {}",
            short(&self.change_id),
            short(&self.commit_id)
        )?;
        match self.evaluation.decision {
            Decision::NoPolicy => writeln!(
                w,
                "nothing lands automatically without a policy; `reef policy init` writes a starter"
            )?,
            Decision::InvalidPolicy => {
                for diagnostic in &self.evaluation.diagnostics {
                    writeln!(w, "{}:{diagnostic}", reef_policy::POLICY_PATH)?;
                }
            }
            Decision::Allow | Decision::Block => render_rules(w, &self.evaluation)?,
        }
        if let Some(input) = &self.input_json {
            writeln!(w, "{input}")?;
        }
        Ok(())
    }
}

impl TextRender for PolicyInit {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "wrote {} (owner {})", self.path, self.owner)?;
        if self.placeholder {
            writeln!(
                w,
                "`{}` is a placeholder: no daemon answered; write your identity's name (`reef identity list`)",
                self.owner
            )?;
        }
        writeln!(w, "check it with `reef policy check`, then commit it")
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(12)]
}

/// A proposed policy file's bytes. An empty file is refused here as one
/// that does not load: sent as empty `policy`, it would mean no text at all.
fn policy_text(path: &Path) -> Result<Vec<u8>, CliError> {
    let bytes = std::fs::read(path).map_err(|source| CliError::Io {
        op: "read",
        path: path.to_owned(),
        source,
    })?;
    if bytes.is_empty() {
        let diagnostics = Policy::load(&bytes).err().unwrap_or_default();
        return Err(invalid(&path.display().to_string(), &diagnostics));
    }
    Ok(bytes)
}

/// The error for a file that does not load: the first problem as the
/// message, every problem in the hint.
fn invalid(path: &str, diagnostics: &[Diagnostic]) -> CliError {
    let first = diagnostics.first().cloned().unwrap_or_default();
    let all: Vec<String> = diagnostics
        .iter()
        .map(|diagnostic| format!("{path}:{diagnostic}"))
        .collect();
    CliError::Precheck {
        kind: ErrorKind::InvalidArgument,
        reason: reef_api::error::INVALID_POLICY,
        message: format!(
            "{path}:{first}{}",
            if diagnostics.len() > 1 {
                format!(" (and {} more)", diagnostics.len() - 1)
            } else {
                String::new()
            }
        ),
        advice: Advice::hint(format!(
            "Fix every problem, then check again (docs/policy.md describes the format):\n{}",
            all.join("\n")
        )),
    }
}

/// Loads `bytes`, and with `input` evaluates them, and prints the check.
fn check(out: &Out, path: &str, bytes: &[u8], input: Option<&Path>) -> Result<(), CliError> {
    let policy = Policy::load(bytes).map_err(|diagnostics| invalid(path, &diagnostics))?;
    let mut checked = PolicyCheck {
        path: path.to_owned(),
        sha256: policy.sha256().to_owned(),
        version: reef_policy::VERSION,
        rules: policy.rule_names(),
        warnings: policy.warnings().to_vec(),
        evaluation: None,
        conflict: None,
    };
    if let Some(input) = input {
        let text = if input.as_os_str() == "-" {
            let mut text = Vec::new();
            io::Read::read_to_end(&mut io::stdin().lock(), &mut text).map_err(|source| {
                CliError::Io {
                    op: "read",
                    path: input.to_owned(),
                    source,
                }
            })?;
            text
        } else {
            std::fs::read(input).map_err(|source| CliError::Io {
                op: "read",
                path: input.to_owned(),
                source,
            })?
        };
        match Case::from_json(&text)
            .map_err(|message| CliError::Usage(format!("--input {}: {message}", input.display())))?
        {
            Case::Change(input) => checked.evaluation = Some(policy.evaluate(&input)),
            Case::Conflict(conflict) => {
                checked.conflict =
                    Some(
                        policy
                            .conflict_tier(&conflict)
                            .map_err(|message| CliError::Refused {
                                kind: ErrorKind::InvalidArgument,
                                message,
                                advice: None,
                            })?,
                    );
            }
        }
    }
    out.object_with(&checked, |checked| checked)
}

/// Runs a command that talks to the daemon.
pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<(), CliError> {
    match args.command {
        PolicyCommand::Check(args) => check_at(ctx, args).await,
        PolicyCommand::Eval(args) => eval(ctx, args).await,
        PolicyCommand::Simulate(args) => simulate(ctx, args).await,
        PolicyCommand::Init(args) => init(ctx, &args).await,
    }
}

async fn check_at(ctx: &Ctx, args: CheckArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let revision = args.revision.clone().unwrap_or_else(|| "@".to_owned());
    let read = ctx
        .call(ctx.client.read_file_to_end(ReadFileRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            revision: revision.clone(),
            path: reef_policy::POLICY_PATH.to_owned(),
            ..ReadFileRequest::default()
        }))
        .await?;
    check(
        &ctx.out,
        &format!("{revision}:{}", reef_policy::POLICY_PATH),
        &read.content,
        args.input.as_deref(),
    )
}

fn need_of(need: &v1::PolicyEvidenceNeed) -> Need {
    Need {
        kind: need.kind.clone(),
        target: need.target.clone(),
        attestors: need.attestors.clone(),
        evidence_ids: need.evidence_ids.clone(),
        rejected: need
            .rejected
            .iter()
            .map(|r| reef_policy::Rejected {
                evidence_id: r.evidence_id.clone(),
                why: r.why.clone(),
            })
            .collect(),
        rejected_total: i64::from(need.rejected_total),
    }
}

fn kind_of(kind: i32) -> RuleKind {
    match v1::PolicyRuleKind::try_from(kind).unwrap_or_default() {
        v1::PolicyRuleKind::Require => RuleKind::Require,
        v1::PolicyRuleKind::Limits => RuleKind::Limits,
        v1::PolicyRuleKind::Forbid => RuleKind::Forbid,
        v1::PolicyRuleKind::Signoff => RuleKind::Signoff,
        v1::PolicyRuleKind::IndependentTests => RuleKind::IndependentTests,
        v1::PolicyRuleKind::Rule => RuleKind::Rule,
        v1::PolicyRuleKind::Builtin | v1::PolicyRuleKind::Unspecified => RuleKind::Builtin,
    }
}

fn decision_of(decision: i32) -> Decision {
    match v1::PolicyDecision::try_from(decision).unwrap_or_default() {
        v1::PolicyDecision::Allow => Decision::Allow,
        v1::PolicyDecision::NoPolicy => Decision::NoPolicy,
        v1::PolicyDecision::InvalidPolicy => Decision::InvalidPolicy,
        v1::PolicyDecision::Block | v1::PolicyDecision::Unspecified => Decision::Block,
    }
}

fn diagnostic_of(d: &v1::PolicyDiagnostic) -> Diagnostic {
    Diagnostic {
        rule: d.rule.clone(),
        field: d.field.clone(),
        line: d.line,
        column: d.column,
        message: d.message.clone(),
    }
}

/// A rule result message as `reef_policy`'s.
fn rule_of(rule: &v1::PolicyRuleResult) -> RuleResult {
    RuleResult {
        name: rule.name.clone(),
        kind: kind_of(rule.kind),
        status: match v1::PolicyRuleStatus::try_from(rule.status).unwrap_or_default() {
            v1::PolicyRuleStatus::Satisfied => Status::Satisfied,
            v1::PolicyRuleStatus::Unsatisfied => Status::Unsatisfied,
            v1::PolicyRuleStatus::NotApplicable => Status::NotApplicable,
            v1::PolicyRuleStatus::Error | v1::PolicyRuleStatus::Unspecified => Status::Error,
        },
        message: rule.message.clone(),
        paths: rule.paths.clone(),
        paths_total: i64::from(rule.paths_total),
        missing: rule.missing.iter().map(need_of).collect(),
        failed: rule.failed.iter().map(need_of).collect(),
        signoff: rule.signoff.as_ref().map(|s| SignoffNeed {
            groups: s.groups.clone(),
            identities: s.identities.clone(),
            count: i64::from(s.count),
            have: i64::from(s.have),
            signed_by: s.signed_by.clone(),
            presence: s.presence.clone(),
            kinds: s.kinds.clone(),
        }),
        evidence_ids: rule.evidence_ids.clone(),
        transferred: rule
            .transferred
            .iter()
            .map(|t| Transferred {
                kind: t.kind.clone(),
                target: t.target.clone(),
                evidence_id: t.evidence_id.clone(),
                tree: t.tree_id.clone(),
                rule: t.rule.clone(),
                from: t.from.clone(),
                commit: t.commit_id.clone(),
                edit: t.edit.clone(),
                relation: t.relation.clone(),
            })
            .collect(),
    }
}

/// `message`'s evaluation as `reef_policy`'s, which `check --input` prints:
/// the same fields, so the two compare.
pub(crate) fn evaluation_of(message: &v1::PolicyEvaluation) -> Evaluation {
    let source = message.source.clone().unwrap_or_default();
    let input = message.input.unwrap_or_default();
    Evaluation {
        decision: decision_of(message.decision),
        sha256: source.sha256,
        version: source.version,
        diagnostics: message.diagnostics.iter().map(diagnostic_of).collect(),
        rules: message.rules.iter().map(rule_of).collect(),
        input: InputSummary {
            paths: i64::from(input.paths),
            lines_added: i64::try_from(input.lines_added).unwrap_or(i64::MAX),
            lines_removed: i64::try_from(input.lines_removed).unwrap_or(i64::MAX),
            evidence: i64::from(input.evidence),
            evidence_ignored: i64::from(input.evidence_ignored),
            provenance: i64::from(input.provenance),
            conflicted: input.conflicted,
            resolutions: i64::from(input.resolutions),
        },
        cost: message.cost,
        verified: message
            .verified
            .iter()
            .map(|signer| VerifiedSigner {
                evidence_id: signer.evidence_id.clone(),
                identity: signer.identity.clone(),
                passkey: signer.passkey.clone(),
                origin: signer.origin.clone(),
                pinned: signer.pinned,
                unpinned: signer.unpinned.clone(),
            })
            .collect(),
        earlier: message
            .earlier
            .iter()
            .map(|version| EarlierVersion {
                commit: version.commit_id.clone(),
                tree: version.tree_id.clone(),
                edit: version.edit.clone(),
                edited: version.edited_paths.clone(),
                edited_total: i64::from(version.edited_total),
                rules: version
                    .rules
                    .iter()
                    .map(|rule| EarlierRule {
                        rule: rule.rule.clone(),
                        applies: rule.applies,
                        why: rule.why.clone(),
                        path: rule.path.clone(),
                    })
                    .collect(),
            })
            .collect(),
        cached: message
            .cached
            .iter()
            .map(|tree| CachedTree {
                commit: tree.commit_id.clone(),
                tree: tree.tree_id.clone(),
                relation: tree.relation.clone(),
                selections: tree
                    .selections
                    .iter()
                    .map(|selection| Selection {
                        rule: selection.rule.clone(),
                        kind: selection.kind.clone(),
                        mode: selection.mode.clone(),
                        applies: selection.applies,
                        why: selection.why.clone(),
                        full: selection.full.clone(),
                        path: selection.path.clone(),
                        targets_total: i64::from(selection.targets_total),
                        affected: selection
                            .affected
                            .iter()
                            .map(|affected| AffectedTarget {
                                target: affected.target.clone(),
                                why: affected.why.clone(),
                                via: affected.via.clone(),
                            })
                            .collect(),
                        affected_total: i64::from(selection.affected_total),
                        reused: i64::from(selection.reused),
                    })
                    .collect(),
            })
            .collect(),
        unbound: message
            .unbound
            .iter()
            .map(|unbound| Unbound {
                evidence_id: unbound.evidence_id.clone(),
                kind: unbound.kind.clone(),
                identity: unbound.identity.clone(),
                commit: unbound.commit_id.clone(),
                why: unbound.why.clone(),
            })
            .collect(),
        unbound_total: i64::from(message.unbound_total),
    }
}

async fn eval(ctx: &Ctx, args: EvalArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let policy = match &args.policy_file {
        Some(path) => policy_text(path)?,
        None => Vec::new(),
    };
    let response = ctx
        .call(ctx.client.evaluate_policy(EvaluatePolicyRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            revision: args.revision.clone().unwrap_or_default(),
            policy_revision: args.policy_revision.clone().unwrap_or_default(),
            policy,
            include_input: args.input_json,
            stack: args.stack,
            ..EvaluatePolicyRequest::default()
        }))
        .await?;
    let stack = args.stack.then(|| stack_of(&response));
    // Above a refused change the revision is not judged: the refused
    // change's evaluation is the one to read.
    let message = response
        .evaluation
        .or_else(|| {
            response
                .members
                .iter()
                .find(|member| !member.passes)
                .and_then(|member| member.evaluation.clone())
        })
        .unwrap_or_default();
    let source = message.source.clone().unwrap_or_default();
    let evaluated = PolicyEvaluated {
        source: PolicySource {
            revision: source.revision,
            commit_id: source.commit_id,
            path: match &args.policy_file {
                Some(path) => path.display().to_string(),
                None => source.path,
            },
            blob_id: source.blob_id,
            sha256: source.sha256,
            version: source.version,
            from_request: source.from_request,
        },
        change_id: message.change_id.clone(),
        commit_id: message.commit_id.clone(),
        tree_id: message.tree_id.clone(),
        at_operation: message.at_operation.clone(),
        evaluation: evaluation_of(&message),
        input_json: (!message.input_json.is_empty())
            .then(|| serde_json::from_str(&message.input_json).ok())
            .flatten(),
        stack,
    };
    let refused = args.require_allow && evaluated.evaluation.decision != Decision::Allow;
    // Refused, JSON gets the error document alone, as every failure's; text
    // still shows what blocked.
    if !refused || !ctx.out.is_json() {
        ctx.out.object_with(&evaluated, |evaluated| {
            BriefEvaluation::of(&evaluated.evaluation)
        })?;
    }
    if refused {
        let rule = evaluated.evaluation.first_blocking();
        let revision = args.revision.unwrap_or_else(|| "@".to_owned());
        let hint = match (evaluated.evaluation.decision, rule) {
            (Decision::NoPolicy, _) => "The policy revision has no reef-policy.toml: `reef policy init` writes a starter to commit.".to_owned(),
            (Decision::InvalidPolicy, _) => match (&args.policy_file, &args.policy_revision) {
                (Some(file), _) => format!(
                    "The policy does not load: `reef policy check {}` lists its problems.",
                    file.display()
                ),
                (None, Some(revision)) => format!(
                    "The policy does not load: `reef policy check -r {revision}` lists its problems."
                ),
                (None, None) => {
                    "The policy does not load: `reef policy check -r 'trunk()'` lists its problems."
                        .to_owned()
                }
            },
            (_, Some(rule)) => format!("{}: {}", rule.name, rule.message),
            (_, None) => "A rule blocks the change.".to_owned(),
        };
        return Err(CliError::Precheck {
            kind: ErrorKind::Conflict,
            reason: reef_api::error::POLICY_BLOCKED,
            message: format!(
                "the policy's decision is {}, not allow",
                decision_word(evaluated.evaluation.decision)
            ),
            advice: Advice::run(hint, ["reef", "policy", "eval", "-r", revision.as_str()]),
        });
    }
    Ok(())
}

async fn init(ctx: &Ctx, args: &InitArgs) -> Result<(), CliError> {
    let identities = ctx.client.list_identities_all(false).await.ok();
    let default = identities.as_ref().and_then(|identities| {
        identities
            .iter()
            .find(|identity| identity.is_default)
            .map(|identity| identity.name.clone())
    });
    let placeholder = default.is_none();
    let owner = default.unwrap_or_else(|| "you".to_owned());
    let text = reef_policy::starter(&owner);
    if args.stdout {
        return ctx.out.raw(text.as_bytes());
    }
    let path = PathBuf::from(reef_policy::POLICY_PATH);
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(CliError::Precheck {
                kind: ErrorKind::AlreadyExists,
                reason: reef_api::error::POLICY_EXISTS,
                message: format!("{} already exists", path.display()),
                advice: Advice::run(
                    "Check the file you have, or print the starter with --stdout and merge it by hand.",
                    ["reef", "policy", "check"],
                ),
            });
        }
        Err(source) => {
            return Err(CliError::Io {
                op: "create",
                path,
                source,
            });
        }
    };
    file.write_all(text.as_bytes())
        .map_err(|source| CliError::Io {
            op: "write",
            path: path.clone(),
            source,
        })?;
    ctx.out.object(&PolicyInit {
        path: path.display().to_string(),
        owner,
        placeholder,
    })
}

/// How a landing's decision under the proposed policy compares with the
/// baseline's (R3.08). Blocked means any decision but allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// The proposed policy blocks it; the baseline allows it.
    NewlyBlocked,
    /// Both block it.
    StillBlocked,
    /// The proposed policy allows it; the baseline blocks it.
    NewlyAllowed,
    /// Both allow it.
    StillAllowed,
    /// The proposed policy blocks it, with no baseline to compare with.
    Blocked,
    /// The proposed policy allows it, with no baseline to compare with.
    Allowed,
}

impl Outcome {
    fn of(outcome: i32) -> Outcome {
        use v1::PolicySimulationOutcome as O;
        match O::try_from(outcome).unwrap_or_default() {
            O::NewlyBlocked => Outcome::NewlyBlocked,
            O::StillBlocked => Outcome::StillBlocked,
            O::NewlyAllowed => Outcome::NewlyAllowed,
            O::StillAllowed => Outcome::StillAllowed,
            O::Allowed => Outcome::Allowed,
            O::Blocked | O::Unspecified => Outcome::Blocked,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Outcome::NewlyBlocked => "newly blocked",
            Outcome::StillBlocked => "still blocked",
            Outcome::NewlyAllowed => "newly allowed",
            Outcome::StillAllowed => "still allowed",
            Outcome::Blocked => "blocked",
            Outcome::Allowed => "allowed",
        }
    }
}

/// One landing, judged by the proposed policy and the baseline.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SimulatedLanding {
    /// Its change.
    pub(crate) change_id: String,
    /// Its commit.
    pub(crate) commit_id: String,
    /// Its tree; empty when conflicted.
    pub(crate) tree_id: String,
    /// The first line of its description.
    pub(crate) subject: String,
    /// Its author, as `name <email>`.
    pub(crate) author: String,
    /// When it was committed.
    pub(crate) committed_at: Option<String>,
    /// The proposed policy's decision.
    pub(crate) decision: Decision,
    /// The baseline's decision; absent with no baseline.
    pub(crate) baseline_decision: Option<Decision>,
    /// How the two compare.
    pub(crate) outcome: Outcome,
    /// The proposed policy's rules that are unsatisfied or errored.
    pub(crate) unmet: Vec<RuleResult>,
    /// The names of the baseline's rules that are unsatisfied or errored.
    pub(crate) baseline_unmet: Vec<String>,
    /// Blocked only for evidence its tree does not have.
    pub(crate) missing_evidence_only: bool,
    /// The cost of both evaluations.
    pub(crate) cost: u64,
    /// With --evaluations, the proposed policy's full evaluation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) evaluation: Option<Evaluation>,
    /// With --evaluations, the baseline's full evaluation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) baseline_evaluation: Option<Evaluation>,
    /// Too large for a page alone: its evaluations, and perhaps its unmet
    /// rules' paths, were left out (`reef policy eval -r` has them).
    pub(crate) trimmed: bool,
}

/// How many landings one rule of the proposed policy blocked.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SimulatedRule {
    /// The rule's name.
    pub(crate) name: String,
    /// Its kind.
    pub(crate) kind: RuleKind,
    /// The landings it blocked.
    pub(crate) landings: u32,
}

/// Counts over every landing judged.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub(crate) struct SimulationSummary {
    /// Landings judged.
    pub(crate) landings: u32,
    /// Landings the proposed policy blocks.
    pub(crate) blocked: u32,
    /// Of those, the ones blocked only for missing evidence.
    pub(crate) missing_evidence_only: u32,
    /// Blocked by the proposed policy, allowed by the baseline.
    pub(crate) newly_blocked: u32,
    /// Blocked by both.
    pub(crate) still_blocked: u32,
    /// Allowed by the proposed policy, blocked by the baseline.
    pub(crate) newly_allowed: u32,
    /// Allowed by both.
    pub(crate) still_allowed: u32,
    /// Every rule of the proposed policy, in its order, with the landings
    /// it blocked.
    pub(crate) rules: Vec<SimulatedRule>,
}

impl SimulationSummary {
    fn add(&mut self, page: &v1::PolicySimulationSummary) {
        self.landings += page.landings;
        self.blocked += page.blocked;
        self.missing_evidence_only += page.missing_evidence_only;
        self.newly_blocked += page.newly_blocked;
        self.still_blocked += page.still_blocked;
        self.newly_allowed += page.newly_allowed;
        self.still_allowed += page.still_allowed;
        for rule in &page.rules {
            match self.rules.iter_mut().find(|have| have.name == rule.name) {
                Some(have) => have.landings += rule.landings,
                None => self.rules.push(SimulatedRule {
                    name: rule.name.clone(),
                    kind: kind_of(rule.kind),
                    landings: rule.landings,
                }),
            }
        }
    }
}

/// The baseline's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BaselineState {
    /// The baseline policy loads.
    Loads,
    /// Its revision has no reef-policy.toml: nothing to compare with.
    NoPolicy,
    /// It does not load: it blocks every landing.
    InvalidPolicy,
}

/// What `reef policy simulate` prints.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicySimulation {
    /// The proposed policy.
    pub(crate) proposed: PolicySource,
    /// The baseline; absent with --no-baseline.
    pub(crate) baseline: Option<PolicySource>,
    /// The baseline's state; absent with --no-baseline.
    pub(crate) baseline_state: Option<BaselineState>,
    /// The operation the landings were read at.
    pub(crate) at_operation: String,
    /// The landings judged, newest first; in text, only those blocked
    /// unless --all.
    pub(crate) landings: Vec<SimulatedLanding>,
    /// Counts over them.
    pub(crate) summary: SimulationSummary,
    /// The evaluations' cost, summed.
    pub(crate) cost: u64,
    /// --limit stopped before the window's end.
    pub(crate) truncated: bool,
    /// Text only: list every landing.
    #[serde(skip)]
    pub(crate) all: bool,
}

/// The brief view of a simulation: the counts, and each blocked landing
/// with its unmet rules' names.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BriefSimulation<'a> {
    landings: u32,
    blocked: u32,
    newly_blocked: u32,
    still_blocked: u32,
    newly_allowed: u32,
    missing_evidence_only: u32,
    truncated: bool,
    blocking: Vec<BriefLanding<'a>>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BriefLanding<'a> {
    commit: &'a str,
    outcome: Outcome,
    rules: Vec<&'a str>,
}

impl<'a> BriefSimulation<'a> {
    pub(crate) fn of(simulation: &'a PolicySimulation) -> BriefSimulation<'a> {
        let summary = &simulation.summary;
        BriefSimulation {
            landings: summary.landings,
            blocked: summary.blocked,
            newly_blocked: summary.newly_blocked,
            still_blocked: summary.still_blocked,
            newly_allowed: summary.newly_allowed,
            missing_evidence_only: summary.missing_evidence_only,
            truncated: simulation.truncated,
            blocking: simulation
                .landings
                .iter()
                .filter(|landing| landing.decision != Decision::Allow)
                .map(|landing| BriefLanding {
                    commit: short(&landing.commit_id),
                    outcome: landing.outcome,
                    rules: landing
                        .unmet
                        .iter()
                        .map(|rule| rule.name.as_str())
                        .collect(),
                })
                .collect(),
        }
    }
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A policy source in one line.
fn source_line(source: &PolicySource) -> String {
    if source.from_request {
        format!("{} (sha256 {})", source.path, short(&source.sha256))
    } else if source.blob_id.is_empty() {
        format!(
            "none in {} at {} ({})",
            reef_policy::POLICY_PATH,
            source.revision,
            short(&source.commit_id)
        )
    } else {
        format!(
            "{} at {} ({}, sha256 {})",
            source.path,
            source.revision,
            short(&source.commit_id),
            short(&source.sha256)
        )
    }
}

/// A short reason for an unmet rule.
fn reason(rule: &RuleResult) -> String {
    if let Some(missing) = rule.missing.first() {
        let more = if rule.missing.len() > 1 {
            format!(" and {} more", rule.missing.len() - 1)
        } else {
            String::new()
        };
        return format!(
            "missing {} from {}{more}",
            missing.kind,
            missing.attestors.join(" or ")
        );
    }
    if !rule.message.is_empty() {
        return rule.message.clone();
    }
    status_word(rule.status).to_owned()
}

impl TextRender for PolicySimulation {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "proposed: {}", source_line(&self.proposed))?;
        match (&self.baseline, self.baseline_state) {
            (Some(source), Some(BaselineState::NoPolicy)) => writeln!(
                w,
                "baseline: {}; nothing to compare with",
                source_line(source)
            )?,
            (Some(source), Some(BaselineState::InvalidPolicy)) => writeln!(
                w,
                "baseline: {} does not load; it blocks every landing",
                source_line(source)
            )?,
            (Some(source), _) => writeln!(w, "baseline: {}", source_line(source))?,
            (None, _) => writeln!(w, "baseline: none")?,
        }
        for landing in &self.landings {
            if !self.all && landing.decision == Decision::Allow {
                continue;
            }
            writeln!(
                w,
                "{:<13}  {}  {}",
                landing.outcome.word(),
                short(&landing.commit_id),
                landing.subject
            )?;
            for rule in &landing.unmet {
                writeln!(w, "  {}: {}", rule.name, reason(rule))?;
            }
        }
        let summary = &self.summary;
        let allowed = summary.landings - summary.blocked;
        let mut detail = Vec::new();
        if self.baseline_state == Some(BaselineState::Loads)
            || self.baseline_state == Some(BaselineState::InvalidPolicy)
        {
            detail.push(format!(
                "{} newly, {} also by the baseline",
                summary.newly_blocked, summary.still_blocked
            ));
        }
        if summary.missing_evidence_only > 0 {
            detail.push(format!(
                "{} only for missing evidence",
                summary.missing_evidence_only
            ));
        }
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", detail.join("; "))
        };
        writeln!(
            w,
            "{}: {} would have been blocked{detail}; {} allowed{}",
            plural(summary.landings, "landing", "landings"),
            summary.blocked,
            allowed,
            if summary.newly_allowed > 0 {
                format!(" ({} newly)", summary.newly_allowed)
            } else {
                String::new()
            }
        )?;
        let blocking: Vec<String> = summary
            .rules
            .iter()
            .filter(|rule| rule.landings > 0)
            .map(|rule| format!("{} {}", rule.name, rule.landings))
            .collect();
        if !blocking.is_empty() {
            writeln!(w, "blocked by: {}", blocking.join(", "))?;
        }
        if self.truncated {
            writeln!(w, "more landings follow: raise --limit (at most 1000)")?;
        }
        Ok(())
    }
}

/// A landing message as the CLI's.
fn landing_of(landing: &v1::PolicySimulatedLanding) -> SimulatedLanding {
    SimulatedLanding {
        change_id: landing.change_id.clone(),
        commit_id: landing.commit_id.clone(),
        tree_id: landing.tree_id.clone(),
        subject: landing.subject.clone(),
        author: landing.author.clone(),
        committed_at: landing
            .committed_at
            .as_ref()
            .map(reef_client::json::rfc3339),
        decision: decision_of(landing.decision),
        baseline_decision: (landing.baseline_decision != 0)
            .then(|| decision_of(landing.baseline_decision)),
        outcome: Outcome::of(landing.outcome),
        unmet: landing.unmet.iter().map(rule_of).collect(),
        baseline_unmet: landing.baseline_unmet.clone(),
        missing_evidence_only: landing.missing_evidence_only,
        cost: landing.cost,
        evaluation: landing.evaluation.as_ref().map(evaluation_of),
        baseline_evaluation: landing.baseline_evaluation.as_ref().map(evaluation_of),
        trimmed: landing.trimmed,
    }
}

fn source_of(source: v1::PolicySource, path: Option<&Path>) -> PolicySource {
    PolicySource {
        revision: source.revision,
        commit_id: source.commit_id,
        path: match path {
            Some(path) => path.display().to_string(),
            None => source.path,
        },
        blob_id: source.blob_id,
        sha256: source.sha256,
        version: source.version,
        from_request: source.from_request,
    }
}

#[allow(clippy::too_many_lines)]
async fn simulate(ctx: &Ctx, args: SimulateArgs) -> Result<(), CliError> {
    let file = match (&args.policy_file, &args.policy_revision) {
        (Some(path), _) => Some(path.clone()),
        (None, Some(_)) => None,
        (None, None) => Some(PathBuf::from(reef_policy::POLICY_PATH)),
    };
    let policy = match &file {
        Some(path) if args.policy_file.is_none() && !path.exists() => {
            return Err(CliError::Precheck {
                kind: ErrorKind::InvalidArgument,
                reason: reef_api::error::POLICY_SOURCE_MISSING,
                message: format!("no {} in this directory to simulate", path.display()),
                advice: Advice::hint(
                    "Name the proposed policy with --policy-file FILE, or a revision whose reef-policy.toml to simulate with --policy-revision REV.",
                ),
            });
        }
        Some(path) => policy_text(path)?,
        None => Vec::new(),
    };
    let scope = scope::resolve(ctx, &args.scope).await?;
    let request = v1::SimulatePolicyRequest {
        repo: scope.repo_id.clone(),
        workspace: scope.workspace_id(),
        revisions: args.revisions.clone().unwrap_or_default(),
        policy,
        policy_revision: args.policy_revision.clone().unwrap_or_default(),
        baseline_revision: args.baseline_revision.clone().unwrap_or_default(),
        no_baseline: args.no_baseline,
        include_evaluations: args.evaluations,
        ..v1::SimulatePolicyRequest::default()
    };
    let limit = usize::try_from(args.limit).unwrap_or(usize::MAX);
    let mut landings = Vec::new();
    let mut summary = SimulationSummary::default();
    let mut cost = 0u64;
    let mut token = String::new();
    let mut first: Option<v1::SimulatePolicyResponse> = None;
    let truncated = loop {
        let remaining = limit - landings.len();
        let page = ctx
            .call(ctx.client.simulate_policy(v1::SimulatePolicyRequest {
                page_size: i32::try_from(remaining.min(100)).unwrap_or(100),
                page_token: token.clone(),
                ..request.clone()
            }))
            .await?;
        if page.proposed_decision() != v1::PolicyDecision::Allow {
            let path = match (&file, &args.policy_revision) {
                (Some(path), _) => path.display().to_string(),
                (None, Some(revision)) => format!("{revision}:{}", reef_policy::POLICY_PATH),
                (None, None) => reef_policy::POLICY_PATH.to_owned(),
            };
            if page.proposed_decision() == v1::PolicyDecision::NoPolicy {
                return Err(CliError::Precheck {
                    kind: ErrorKind::InvalidArgument,
                    reason: reef_api::error::INVALID_POLICY,
                    message: format!("there is no {path} to simulate"),
                    advice: Advice::hint(
                        "Name a revision that has a reef-policy.toml, or a file with --policy-file.",
                    ),
                });
            }
            let diagnostics: Vec<Diagnostic> = page.diagnostics.iter().map(diagnostic_of).collect();
            return Err(invalid(&path, &diagnostics));
        }
        cost = cost.saturating_add(page.cost);
        if let Some(page_summary) = &page.summary {
            summary.add(page_summary);
        }
        landings.extend(page.landings.iter().map(landing_of));
        let next = page.next_page_token.clone();
        if first.is_none() {
            first = Some(page);
        }
        if next.is_empty() {
            break false;
        }
        if landings.len() >= limit {
            break true;
        }
        token = next;
    };
    let first = first.unwrap_or_default();
    let simulation = PolicySimulation {
        proposed: source_of(first.proposed.clone().unwrap_or_default(), file.as_deref()),
        baseline: first.baseline.clone().map(|source| source_of(source, None)),
        baseline_state: match first.baseline_state() {
            v1::PolicyDecision::Unspecified => None,
            v1::PolicyDecision::NoPolicy => Some(BaselineState::NoPolicy),
            v1::PolicyDecision::InvalidPolicy => Some(BaselineState::InvalidPolicy),
            v1::PolicyDecision::Allow | v1::PolicyDecision::Block => Some(BaselineState::Loads),
        },
        at_operation: first.at_operation.clone(),
        landings,
        summary,
        cost,
        truncated,
        all: args.all,
    };
    ctx.out.object_with(&simulation, BriefSimulation::of)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Thirty needs of one rule, each naming its own target.
    fn thirty_needs() -> Vec<Need> {
        (0..30)
            .map(|index| Need {
                kind: "test".to_owned(),
                target: format!("crates/c{index:02}"),
                attestors: vec!["ci".to_owned()],
                ..Need::default()
            })
            .collect()
    }

    /// One unsatisfied rule holding `missing` and `failed`.
    fn unsatisfied(missing: Vec<Need>, failed: Vec<Need>) -> Evaluation {
        Evaluation {
            decision: Decision::Block,
            sha256: String::new(),
            version: 1,
            diagnostics: Vec::new(),
            rules: vec![RuleResult {
                name: "checks".to_owned(),
                kind: RuleKind::Require,
                status: Status::Unsatisfied,
                message: "needs passing test".to_owned(),
                paths: Vec::new(),
                paths_total: 0,
                missing,
                failed,
                signoff: None,
                evidence_ids: Vec::new(),
                transferred: Vec::new(),
            }],
            input: InputSummary::default(),
            cost: 0,
            verified: Vec::new(),
            earlier: Vec::new(),
            cached: Vec::new(),
            unbound: Vec::new(),
            unbound_total: 0,
        }
    }

    #[test]
    fn renders_a_reused_pair() {
        let mut evaluation = unsatisfied(Vec::new(), Vec::new());
        evaluation.rules[0].transferred = vec![Transferred {
            kind: "test".to_owned(),
            target: "crates/b".to_owned(),
            evidence_id: "tb".to_owned(),
            tree: "c1".to_owned(),
            rule: "unaffected-crates".to_owned(),
            from: "unaffected".to_owned(),
            commit: "1a2b3c4d5e6f7a8b".to_owned(),
            edit: String::new(),
            relation: "parent".to_owned(),
        }];
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("reused: test:crates/b from parent 1a2b3c4d5e6f (unaffected-crates)"),
            "{text}"
        );
        assert!(!text.contains("from earlier"), "{text}");
        assert!(!text.contains("from the submitted tree"), "{text}");
    }

    // 31: the conversion carries `from` and `relation`, and a rule's reused
    // pairs print with the tree and rule they came from.
    #[test]
    fn a_reused_pair_prints_its_relation_and_tree() {
        let parent = "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d";
        let pair = |target: &str| v1::PolicyTransferredEvidence {
            kind: "test".to_owned(),
            target: target.to_owned(),
            evidence_id: format!("e-{target}"),
            tree_id: "c1".to_owned(),
            rule: "unaffected-crates".to_owned(),
            commit_id: parent.to_owned(),
            from: "unaffected".to_owned(),
            relation: "parent".to_owned(),
            ..v1::PolicyTransferredEvidence::default()
        };
        let message = v1::PolicyEvaluation {
            rules: vec![v1::PolicyRuleResult {
                name: "checks".to_owned(),
                kind: v1::PolicyRuleKind::Require.into(),
                status: v1::PolicyRuleStatus::Unsatisfied.into(),
                transferred: vec![pair("crates/b"), pair("crates/c")],
                ..v1::PolicyRuleResult::default()
            }],
            ..v1::PolicyEvaluation::default()
        };
        let evaluation = evaluation_of(&message);
        assert_eq!(evaluation.rules[0].transferred[0].from, "unaffected");
        assert_eq!(evaluation.rules[0].transferred[0].relation, "parent");
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.lines().any(|line| line
                == "  reused: test:crates/b, test:crates/c from parent 1a2b3c4d5e6f (unaffected-crates)"),
            "{text}"
        );
    }

    #[test]
    fn a_long_reused_list_is_cut() {
        let mut evaluation = unsatisfied(Vec::new(), Vec::new());
        evaluation.rules[0].transferred = (0..12)
            .map(|index| Transferred {
                kind: "test".to_owned(),
                target: format!("crates/c{index:02}"),
                evidence_id: format!("e{index}"),
                tree: "c1".to_owned(),
                rule: "unaffected-crates".to_owned(),
                from: "unaffected".to_owned(),
                commit: "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d".to_owned(),
                edit: String::new(),
                relation: "parent".to_owned(),
            })
            .collect();
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("test:crates/c00, test:crates/c01"), "{text}");
        assert!(!text.contains("crates/c10"), "{text}");
        assert!(text.contains("  ... 2 more reused"), "{text}");
    }

    /// A selection as an evaluation's cached tree carries one.
    fn cached_selection(full: &str, path: &str) -> Selection {
        Selection {
            rule: "unaffected-crates".to_owned(),
            kind: "test".to_owned(),
            mode: "enforce".to_owned(),
            applies: true,
            why: String::new(),
            full: full.to_owned(),
            path: path.to_owned(),
            targets_total: 3,
            affected: Vec::new(),
            affected_total: 0,
            reused: 0,
        }
    }

    fn cached_at(target: &str, why: &str, via: &str) -> AffectedTarget {
        AffectedTarget {
            target: target.to_owned(),
            why: why.to_owned(),
            via: via.to_owned(),
        }
    }

    /// An evaluation offering `parent 1a2b3c4d5e6f` with `selections`.
    fn cached_tree(selections: Vec<Selection>) -> Evaluation {
        let mut evaluation = unsatisfied(Vec::new(), Vec::new());
        evaluation.cached = vec![CachedTree {
            commit: "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d".to_owned(),
            tree: "c1".to_owned(),
            relation: "parent".to_owned(),
            selections,
        }];
        evaluation
    }

    // 31: a narrowed selection names the targets that run and why, the rest
    // are counted, report mode says "would reuse", and a rule that does not
    // apply says so.
    #[test]
    fn renders_a_cached_selection() {
        let many = (0..20)
            .map(|index| {
                cached_at(
                    &format!("crates/t{index:02}"),
                    "path",
                    &format!("crates/t{index:02}/src/lib.rs"),
                )
            })
            .collect();
        let evaluation = cached_tree(vec![
            Selection {
                affected: vec![
                    cached_at("crates/a", "path", "crates/a/src/lib.rs"),
                    cached_at("crates/c", "calls", "helper_b"),
                    cached_at("crates/d", "uses", "crates/a"),
                ],
                affected_total: 3,
                ..cached_selection("", "")
            },
            Selection {
                targets_total: 30,
                affected: many,
                affected_total: 22,
                ..cached_selection("", "")
            },
            Selection {
                mode: "report".to_owned(),
                affected: vec![cached_at("crates/a", "path", "crates/a/src/lib.rs")],
                affected_total: 1,
                reused: 2,
                ..cached_selection("", "")
            },
            Selection {
                applies: false,
                why: "condition".to_owned(),
                ..cached_selection("", "")
            },
        ]);
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        for line in [
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs 3 of 3 targets: crates/a (touched crates/a/src/lib.rs), crates/c (calls helper_b), crates/d (uses crates/a)",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs 1 of 3 targets: crates/a (touched crates/a/src/lib.rs) (report: would reuse 2)",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test does not apply (condition)",
        ] {
            assert!(text.lines().any(|got| got == line), "{line:?} in\n{text}");
        }
        assert!(
            text.lines().any(
                |line| line.ends_with("crates/t19 (touched crates/t19/src/lib.rs), and 2 more")
            ),
            "{text}"
        );
    }

    // 31: every reason the whole kind is affected.
    #[test]
    fn renders_every_full_reason() {
        let evaluation = cached_tree(vec![
            cached_selection("unread", ""),
            cached_selection("unchanged", "Cargo.lock"),
            cached_selection("outside", "scripts/x.sh"),
            cached_selection("whole", "crates/a/src/lib.rs"),
            cached_selection("not_indexed", ""),
            cached_selection("disabled", ""),
            cached_selection("too_many_files", ""),
            cached_selection("capped", ""),
            cached_selection("failed", ""),
        ]);
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        for line in [
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: the trees could not be compared whole",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: Cargo.lock changed, which the rule's unchanged names",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: scripts/x.sh is in no target",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: test is checked whole and crates/a/src/lib.rs changed",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: the symbol index has not indexed this tree yet (`reef symbols index -r 1a2b3c4d5e6f`)",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: the symbol index is off",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: more than 1,000 files differ",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: a changed name has more call sites than Reef reads",
            "cached parent 1a2b3c4d5e6f: unaffected-crates test runs every target: the symbol index failed (see the daemon log)",
        ] {
            assert!(text.lines().any(|got| got == line), "{line:?} in\n{text}");
        }
    }

    // #477 test 13: a person's pass on the tree that did not count, per
    // `why`, then how many more there were.
    #[test]
    fn renders_unbound() {
        let entry = |why: &str| Unbound {
            evidence_id: "e1".to_owned(),
            kind: "signoff".to_owned(),
            identity: "alice".to_owned(),
            commit: "1a2b3c4d5e6f7a8b".to_owned(),
            why: why.to_owned(),
        };
        let mut evaluation = unsatisfied(Vec::new(), Vec::new());
        evaluation.unbound = vec![entry("diff"), entry("base_unknown"), entry("no_link")];
        evaluation.unbound_total = 5;
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "not counted: signoff by alice, given on 1a2b3c4d5e6f, whose diff differs"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "not counted: signoff by alice, given on 1a2b3c4d5e6f, from before Reef recorded its base"
            ),
            "{text}"
        );
        assert!(
            text.contains("not counted: signoff by alice, stored without this change"),
            "{text}"
        );
        assert!(text.contains("and 2 more"), "{text}");
    }

    // 21.
    #[test]
    fn a_long_missing_list_is_cut() {
        let evaluation = unsatisfied(thirty_needs(), Vec::new());
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.trim_start().starts_with("missing:"))
                .count(),
            20
        );
        assert!(text.contains("  ... 10 more missing"), "{text}");
    }

    #[test]
    fn a_long_failed_list_is_cut() {
        let evaluation = unsatisfied(Vec::new(), thirty_needs());
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.trim_start().starts_with("failed:"))
                .count(),
            20
        );
        assert!(text.contains("  ... 10 more failed"), "{text}");
    }

    #[test]
    fn an_earlier_version_prints_what_it_carried() {
        let rebased = "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d";
        let amended = "9f8e7d6c5b4a3f2e1d0c9f8e7d6c5b4a3f2e1d0c";
        let message = v1::PolicyEvaluation {
            decision: v1::PolicyDecision::Block.into(),
            rules: vec![v1::PolicyRuleResult {
                name: "checks".to_owned(),
                kind: v1::PolicyRuleKind::Require.into(),
                status: v1::PolicyRuleStatus::Unsatisfied.into(),
                message: "needs passing test from ci".to_owned(),
                evidence_ids: vec!["l1".to_owned()],
                transferred: vec![v1::PolicyTransferredEvidence {
                    kind: "lint".to_owned(),
                    evidence_id: "l1".to_owned(),
                    tree_id: "c1".to_owned(),
                    rule: "reviewed".to_owned(),
                    commit_id: rebased.to_owned(),
                    edit: "rebased".to_owned(),
                    ..v1::PolicyTransferredEvidence::default()
                }],
                ..v1::PolicyRuleResult::default()
            }],
            earlier: vec![
                v1::PolicyEarlierVersion {
                    commit_id: rebased.to_owned(),
                    tree_id: "c1".to_owned(),
                    edit: "rebased".to_owned(),
                    rules: vec![v1::PolicyEarlierRule {
                        rule: "reviewed".to_owned(),
                        applies: true,
                        ..v1::PolicyEarlierRule::default()
                    }],
                    ..v1::PolicyEarlierVersion::default()
                },
                v1::PolicyEarlierVersion {
                    commit_id: amended.to_owned(),
                    tree_id: "c0".to_owned(),
                    edit: "amended".to_owned(),
                    edited_paths: vec!["src/auth.rs".to_owned()],
                    edited_total: 3,
                    rules: vec![v1::PolicyEarlierRule {
                        rule: "reviewed".to_owned(),
                        applies: false,
                        why: "edited".to_owned(),
                        path: "src/auth.rs".to_owned(),
                    }],
                },
            ],
            ..v1::PolicyEvaluation::default()
        };
        let evaluation = evaluation_of(&message);
        assert_eq!(
            evaluation.rules[0].transferred,
            [Transferred {
                kind: "lint".to_owned(),
                target: String::new(),
                evidence_id: "l1".to_owned(),
                tree: "c1".to_owned(),
                rule: "reviewed".to_owned(),
                from: String::new(),
                commit: rebased.to_owned(),
                edit: "rebased".to_owned(),
                relation: String::new(),
            }]
        );
        assert_eq!(evaluation.earlier.len(), 2);
        assert_eq!(evaluation.earlier[1].edited, ["src/auth.rs"]);
        assert_eq!(evaluation.earlier[1].edited_total, 3);
        assert_eq!(evaluation.earlier[1].rules[0].why, "edited");
        assert!(evaluation.earlier[0].rules[0].applies);
        let mut out = Vec::new();
        render_rules(&mut out, &evaluation).unwrap();
        let text = String::from_utf8(out).unwrap();
        for line in [
            "  transferred: lint from earlier 1a2b3c4d5e6f, rebased (reviewed)",
            "earlier 1a2b3c4d5e6f (rebased): reviewed carried lint",
            "earlier 9f8e7d6c5b4a (amended at src/auth.rs and 2 more): reviewed does not apply (edited src/auth.rs)",
        ] {
            assert!(text.lines().any(|got| got == line), "{line:?} in\n{text}");
        }
    }
}
