//! Evaluating a policy over one input: attestor sets, the declared tables,
//! the built-in rules and the free rules, into an [`Evaluation`].
//!
//! Attestor matching and the tables are plain Rust over the input, run
//! before any CEL, so their results carry data (what is missing, who must
//! sign) and their cost is linear. Every rule is evaluated and reported;
//! one that is unsatisfied or errors blocks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cel::Context;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::authorship::{Conflict, Shared};
use crate::check::shapes;
use crate::cost::{self, MAX_EVALUATION_COST, MAX_EXPRESSION_COST, Sizes};
use crate::env;
use crate::format::{
    Attestor, Cap, Diagnostic, Entry, Expression, IndependentTests, Members, Policy, Presence,
    Require, Signoff, TransferFrom,
};
use crate::glob::{PathFilter, Patterns};
use crate::input::{Earlier, Evidence, Input, Key};
use crate::record;

/// What a policy decides about a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "policy.Decision")]
pub enum Decision {
    /// Every rule is satisfied or does not apply.
    Allow,
    /// Some rule is unsatisfied or errored.
    Block,
    /// There is no policy file: nothing lands automatically.
    NoPolicy,
    /// The policy file does not load: nothing lands automatically.
    InvalidPolicy,
}

/// Which kind of rule a result is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "policy.RuleKind")]
pub enum RuleKind {
    /// `builtin:input`, `builtin:conflicts`, `builtin:policy-file` or
    /// `builtin:owners`.
    Builtin,
    /// A `[[require]]` entry.
    Require,
    /// `[limits]`.
    Limits,
    /// A `[[forbid]]` entry.
    Forbid,
    /// A `[[signoff]]` entry.
    Signoff,
    /// An `[[independent_tests]]` entry (R3.24).
    IndependentTests,
    /// A `[[rule]]` entry.
    Rule,
}

/// A rule's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "policy.Status")]
pub enum Status {
    /// The rule holds.
    Satisfied,
    /// The rule does not hold: it blocks.
    Unsatisfied,
    /// The rule does not apply to this change.
    NotApplicable,
    /// The rule could not be evaluated: it blocks.
    Error,
}

/// Evidence a requirement needs, by kind and target, from some of its
/// attestor sets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Need")]
pub struct Need {
    /// The evidence kind.
    pub kind: String,
    /// The target; empty for the whole check.
    pub target: String,
    /// The attestor sets whose evidence counts.
    pub attestors: Vec<String>,
    /// For a failed need, the failing object.
    pub evidence_ids: Vec<String>,
    /// For a missing need, the objects of its kind and target that were on
    /// the tree and did not count, each with why (R3.13), at most
    /// [`crate::MAX_REJECTED`]; the daemon adds those whose signature does
    /// not verify, which never reach the evaluator.
    pub rejected: Vec<Rejected>,
    /// How many objects were rejected; more than `rejected`'s length when
    /// it was cut.
    pub rejected_total: i64,
}

/// A person's pass on the judged tree that did not count, because it was
/// not given on the judged commit's diff (#477). It is left out of the
/// input, so no rule, expression or priority rule sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Unbound")]
pub struct Unbound {
    /// The evidence id.
    pub evidence_id: String,
    /// The evidence kind.
    pub kind: String,
    /// The signer's identity name (its id when it has none).
    pub identity: String,
    /// The commit of this change the add that first stored it linked it
    /// to; empty when that add linked it to no change or another change.
    pub commit: String,
    /// Why it did not count: `diff` (given on another diff of this
    /// change), `base_unknown` (an old link, from before Reef recorded the
    /// base) or `no_link` (stored without this change's revision).
    pub why: String,
}

/// An evidence object that did not count for a need, and why (R3.13).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Rejected")]
pub struct Rejected {
    /// The evidence id.
    pub evidence_id: String,
    /// Why it did not count: `error` (no verdict), `key_unbound`,
    /// `key_expired`, `key_revoked` or `key_invalid` (its key's status at
    /// witness time), `self` (from the change's own session or agent),
    /// `presence` (its key's presence, `user_verified` only with a pinned
    /// passkey, is below the set's), `condition` (a
    /// set's `when` was false), or `untrusted` (no attestor set of the rule
    /// accepts its signer). The daemon adds `signature_invalid`.
    pub why: String,
}

/// Evidence a rule took from another tree than the judged one under a
/// `[[transfer]]` rule: a `[[require]]` pair a landing's tested evaluation
/// took from the change's submitted tree (R3.15), a pair or a sign-off
/// carried from an earlier version of the change (R3.48), or a pair reused
/// from a related tree for a target the change cannot affect (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Transferred")]
pub struct Transferred {
    /// The evidence kind.
    pub kind: String,
    /// The target; empty for the whole check and for a sign-off.
    pub target: String,
    /// The evidence object that satisfied it, on `tree`.
    pub evidence_id: String,
    /// The tree the object is about: the submitted tree, the earlier
    /// version's, or the related tree it was reused from.
    pub tree: String,
    /// The `[[transfer]]` rule that took it.
    pub rule: String,
    /// Where it came from: `submitted` (R3.15), `earlier` (R3.48) or
    /// `unaffected` (R3.18); empty in an evaluation stored before revision
    /// 65, where an empty `commit` means submitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub from: String,
    /// The earlier version's commit, or the cached tree's, for a pair or
    /// sign-off carried across an edit or reused from a related tree; empty
    /// for a landing's submitted tree.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit: String,
    /// How the change got from that version to the judged one: `rebased`,
    /// `carried` or `amended`; empty for a submitted tree.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub edit: String,
    /// For `unaffected`, how the cached tree relates to the judged one:
    /// `parent`, `trial`, `member`, `version` or `destination`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub relation: String,
}

/// An earlier version of the change an evaluation was offered, and what
/// each `[[transfer]]` rule with `from = "earlier"` made of it (R3.48).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.EarlierVersion")]
pub struct EarlierVersion {
    /// The commit Reef recorded for the change in this proposal round.
    pub commit: String,
    /// Its tree; empty when it was not read.
    pub tree: String,
    /// `rebased`, `carried` (an R3.11 carry), `amended`, or `unread` (not
    /// compared whole).
    pub edit: String,
    /// Paths the change touches at either version whose entry before or
    /// after differs, at most [`crate::MAX_REPORTED_PATHS`].
    pub edited: Vec<String>,
    /// How many there are.
    pub edited_total: i64,
    /// Each `from = "earlier"` rule, in file order.
    pub rules: Vec<EarlierRule>,
}

/// One `from = "earlier"` rule's verdict on an earlier version (R3.48).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.EarlierRule")]
pub struct EarlierRule {
    /// The `[[transfer]]` rule.
    pub rule: String,
    /// Whether it applies: its kinds' objects on the version count.
    pub applies: bool,
    /// Why not: `unread` (not compared whole), `edited` (the change's diff
    /// differs at `path`), `moved` (`path`, which the rule's `unchanged`
    /// matches, differs), `condition` (its `when` was false), `error` (its
    /// `when` failed) or `input` (the evaluation's input had a problem);
    /// empty when it applies.
    pub why: String,
    /// For `edited` and `moved`, the first such path.
    pub path: String,
}

/// A cached tree an evaluation was offered, and what each
/// `from = "unaffected"` rule made of it (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.CachedTree")]
pub struct CachedTree {
    /// A commit with the tree.
    pub commit: String,
    /// The tree.
    pub tree: String,
    /// `parent`, `trial`, `member`, `version` or `destination`.
    pub relation: String,
    /// One per rule and kind, in file order.
    pub selections: Vec<Selection>,
}

/// One rule's selection for one kind against one cached tree (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Selection")]
pub struct Selection {
    /// The `[[transfer]]` rule.
    pub rule: String,
    /// The evidence kind.
    pub kind: String,
    /// `enforce` or `report`.
    pub mode: String,
    /// Whether the rule applies.
    pub applies: bool,
    /// Why not: `condition`, `error` or `input`; empty when it applies.
    pub why: String,
    /// Why every target is affected: `unread`, `unchanged`, `outside`,
    /// `whole`, or the symbol state (`not_indexed`, `disabled`,
    /// `too_many_files`, `capped`, `failed`); empty when the selection
    /// narrowed.
    pub full: String,
    /// For `unchanged`, `outside` and `whole`, the first such path.
    pub path: String,
    /// The kind's targets on the judged tree.
    pub targets_total: i64,
    /// The affected targets, at most [`crate::MAX_REPORTED_PATHS`].
    pub affected: Vec<AffectedTarget>,
    /// How many are affected.
    pub affected_total: i64,
    /// Pairs this tree's evidence satisfied under the rule, or would have
    /// in report mode.
    pub reused: i64,
}

/// An affected target and why (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.AffectedTarget")]
pub struct AffectedTarget {
    /// The target.
    pub target: String,
    /// `path`, `calls` or `uses`.
    pub why: String,
    /// The path, the name called, or the target it uses.
    pub via: String,
}

/// An evidence object signed by a key whose certificate says
/// `user_verified`, and whether this policy pins its passkey at the origin
/// the touch ran at (R3.43, #346).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.VerifiedSigner")]
pub struct VerifiedSigner {
    /// The evidence id.
    pub evidence_id: String,
    /// The signer's identity, by name (or id when the name is not known).
    pub identity: String,
    /// The passkey's fingerprint.
    pub passkey: String,
    /// The web origin its touch ran at (#346).
    pub origin: String,
    /// `[passkeys]` pins the passkey at the origin for the identity, so the
    /// key counts as `user_verified`; otherwise it counts as `none`.
    pub pinned: bool,
    /// Why it is not pinned: `passkey` or `origin` ([`Unpinned`]); empty
    /// when it is.
    pub unpinned: String,
}

/// Why a policy pins no touch of a key's passkey (#346).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unpinned {
    /// `[passkeys]` does not pin the passkey for the key's identity.
    Passkey,
    /// It pins the passkey, at other origins than the one the touch ran at.
    Origin,
}

impl Unpinned {
    /// As evaluations and the API name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passkey => "passkey",
            Self::Origin => "origin",
        }
    }
}

/// A sign-off a rule needs, and what it has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.SignoffNeed")]
pub struct SignoffNeed {
    /// The groups whose members may sign.
    pub groups: Vec<String>,
    /// The identities that may sign.
    pub identities: Vec<String>,
    /// How many distinct identities must.
    pub count: i64,
    /// How many have.
    pub have: i64,
    /// Who has, by identity name (or id when the name is not known).
    pub signed_by: Vec<String>,
    /// The least presence a sign-off's key needs.
    pub presence: String,
    /// The evidence kinds that count as a sign-off.
    pub kinds: Vec<String>,
}

/// One rule's result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.RuleResult")]
pub struct RuleResult {
    /// The rule's name.
    pub name: String,
    /// Its kind.
    pub kind: RuleKind,
    /// Its outcome.
    pub status: Status,
    /// Why, for a rule that is not satisfied; the rule's own message when it
    /// has one.
    #[serde(default)]
    pub message: String,
    /// The touched paths the rule is about, at most
    /// [`crate::MAX_REPORTED_PATHS`].
    #[serde(default)]
    pub paths: Vec<String>,
    /// How many there are.
    #[serde(default)]
    pub paths_total: i64,
    /// Evidence missing.
    #[serde(default)]
    pub missing: Vec<Need>,
    /// Evidence whose newest trusted verdict is a failure.
    #[serde(default)]
    pub failed: Vec<Need>,
    /// For a sign-off rule, what it needs and has.
    #[serde(default)]
    pub signoff: Option<SignoffNeed>,
    /// The evidence that satisfied it.
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    /// The `[[require]]` pairs a landing's tested evaluation took from the
    /// change's submitted tree (R3.15), and the pairs and sign-offs carried
    /// from an earlier version of the change (R3.48); their objects are in
    /// `evidence_ids` too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transferred: Vec<Transferred>,
}

impl RuleResult {
    fn new(name: &str, kind: RuleKind, status: Status) -> RuleResult {
        RuleResult {
            name: name.to_owned(),
            kind,
            status,
            message: String::new(),
            paths: Vec::new(),
            paths_total: 0,
            missing: Vec::new(),
            failed: Vec::new(),
            signoff: None,
            evidence_ids: Vec::new(),
            transferred: Vec::new(),
        }
    }

    fn with_message(mut self, message: impl Into<String>) -> RuleResult {
        self.message = message.into();
        self
    }

    fn with_paths<P: AsRef<str>>(mut self, paths: &[P]) -> RuleResult {
        self.paths_total = i64::try_from(paths.len()).unwrap_or(i64::MAX);
        self.paths = paths
            .iter()
            .take(crate::MAX_REPORTED_PATHS)
            .map(|path| path.as_ref().to_owned())
            .collect();
        self
    }
}

/// What the evaluation saw, in counts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.InputSummary")]
pub struct InputSummary {
    /// Touched paths.
    pub paths: i64,
    /// Lines added.
    pub lines_added: i64,
    /// Lines removed.
    pub lines_removed: i64,
    /// Evidence objects the policy saw on the judged tree. Offered objects
    /// a `[[transfer]]` rule took are in `evidence_ids` and `transferred`,
    /// not here (R3.15).
    pub evidence: i64,
    /// Evidence objects left out: not verified, or untrusted over the cap.
    pub evidence_ignored: i64,
    /// Provenance records.
    pub provenance: i64,
    /// Whether the change is conflicted.
    pub conflicted: bool,
    /// Conflicts the change resolved (R3.28).
    pub resolutions: i64,
}

impl InputSummary {
    /// The counts of `input`, as it is.
    pub fn of(input: &Input) -> InputSummary {
        InputSummary {
            paths: len(input.change.paths.len()),
            lines_added: input.change.lines_added,
            lines_removed: input.change.lines_removed,
            evidence: len(input
                .evidence
                .iter()
                .filter(|e| e.transferred_from.is_empty())
                .count()),
            evidence_ignored: input.evidence_ignored,
            provenance: len(input.provenance.len()),
            conflicted: input.change.conflicted,
            resolutions: len(input.change.resolutions.len()),
        }
    }
}

fn len(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// A policy's decision about one change, with a result per rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.Evaluation")]
pub struct Evaluation {
    /// The decision.
    pub decision: Decision,
    /// The SHA-256 of the policy bytes evaluated; empty for no policy.
    #[serde(default)]
    pub sha256: String,
    /// The policy format version.
    #[serde(default)]
    pub version: u32,
    /// For `invalid_policy`, every load error; otherwise warnings, such as an
    /// attestor set's `when` that errored on an object.
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
    /// Every rule: the built-in ones first, then in file order.
    #[serde(default)]
    pub rules: Vec<RuleResult>,
    /// What the evaluation saw.
    #[serde(default)]
    pub input: InputSummary,
    /// The evaluation's cost bound, summed over the expressions it ran.
    #[serde(default)]
    pub cost: u64,
    /// Every evidence object whose key's certificate says `user_verified`,
    /// and whether this policy pins its passkey.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified: Vec<VerifiedSigner>,
    /// Each earlier version of the change this evaluation was offered,
    /// newest first, and what each `from = "earlier"` rule made of it
    /// (R3.48).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<EarlierVersion>,
    /// The related trees whose checks this evaluation could reuse for
    /// targets the change cannot affect, and what each
    /// `from = "unaffected"` rule made of them (R3.18).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached: Vec<CachedTree>,
    /// A person's passes on the judged tree that did not count, because
    /// they were not given on the judged commit's diff (#477): newest
    /// first, at most [`crate::MAX_UNBOUND`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbound: Vec<Unbound>,
    /// How many person's passes on the judged tree did not count.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unbound_total: i64,
}

/// Whether `n` is zero, for a field skipped when it is.
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Evaluation {
    /// The decision when there is no policy file.
    pub fn no_policy(input: &Input) -> Evaluation {
        Evaluation {
            decision: Decision::NoPolicy,
            sha256: String::new(),
            version: 0,
            diagnostics: Vec::new(),
            rules: Vec::new(),
            input: InputSummary::of(input),
            cost: 0,
            verified: Vec::new(),
            earlier: Vec::new(),
            cached: Vec::new(),
            unbound: Vec::new(),
            unbound_total: 0,
        }
    }

    /// The decision when the policy file at `bytes` does not load.
    pub fn invalid(bytes: &[u8], diagnostics: Vec<Diagnostic>, input: &Input) -> Evaluation {
        Evaluation {
            decision: Decision::InvalidPolicy,
            sha256: crate::sha256_hex(bytes),
            version: crate::VERSION,
            diagnostics,
            rules: Vec::new(),
            input: InputSummary::of(input),
            cost: 0,
            verified: Vec::new(),
            earlier: Vec::new(),
            cached: Vec::new(),
            unbound: Vec::new(),
            unbound_total: 0,
        }
    }

    /// Loads `bytes` (none for no policy file) and evaluates it over
    /// `input`.
    pub fn of(bytes: Option<&[u8]>, input: &Input) -> Evaluation {
        match bytes {
            None => Evaluation::no_policy(input),
            Some(bytes) => match Policy::load(bytes) {
                Ok(policy) => policy.evaluate(input),
                Err(diagnostics) => Evaluation::invalid(bytes, diagnostics, input),
            },
        }
    }

    /// The first rule that blocks, if any.
    pub fn first_blocking(&self) -> Option<&RuleResult> {
        self.rules
            .iter()
            .find(|rule| matches!(rule.status, Status::Unsatisfied | Status::Error))
    }
}

/// `n` as `3.2e9`, for cost messages.
pub(crate) fn scientific(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    #[allow(clippy::cast_precision_loss)]
    let value = n as f64;
    let exponent = value.log10().floor();
    let mantissa = value / 10f64.powf(exponent);
    let mantissa = (mantissa * 10.0).round() / 10.0;
    if (mantissa - mantissa.trunc()).abs() < f64::EPSILON {
        format!("{mantissa:.0}e{exponent}")
    } else {
        format!("{mantissa:.1}e{exponent}")
    }
}

pub(crate) struct Evaluator {
    pub(crate) input: Input,
    /// Each earlier object taken into `input.evidence`, by id: the index in
    /// `input.earlier` of the version that offered it (R3.48).
    earlier_of: BTreeMap<String, usize>,
    /// The cached trees' evidence (R3.18), kept apart from `input.evidence`
    /// so CEL never reads it and it never counts toward the judged tree's
    /// cap nor R3.48's budget.
    cached: Vec<Evidence>,
    /// Each cached object's tree, by id: the index in `input.cached` it came
    /// from (R3.18).
    cached_of: BTreeMap<String, usize>,
    sizes: Sizes,
    context: Context<'static, 'static>,
    total: u64,
    diagnostics: Vec<Diagnostic>,
    input_problem: Option<String>,
}

impl Evaluator {
    /// Runs `expr`, charging its cost bound first.
    fn run(
        &mut self,
        expr: &Expression,
        context: Option<&Context<'_, '_>>,
        sizes: Option<&Sizes>,
    ) -> Result<bool, String> {
        let cost = cost::cost(&expr.parsed.ast, expr.scope, sizes.unwrap_or(&self.sizes));
        self.charge(cost)?;
        env::boolean(context.unwrap_or(&self.context), &expr.parsed)
    }

    fn charge(&mut self, cost: u64) -> Result<(), String> {
        if cost > MAX_EXPRESSION_COST {
            return Err(format!(
                "cost {} over {}: not run (see docs/policy.md, \"The cost bound\")",
                scientific(cost),
                scientific(MAX_EXPRESSION_COST)
            ));
        }
        if self.total.saturating_add(cost) > MAX_EVALUATION_COST {
            return Err(format!(
                "the evaluation's cost would pass {}: not run",
                scientific(MAX_EVALUATION_COST)
            ));
        }
        self.total += cost;
        Ok(())
    }

    /// An optional condition: true when absent.
    pub(crate) fn condition(&mut self, when: Option<&Expression>) -> Result<bool, String> {
        match when {
            None => Ok(true),
            Some(expr) => self.run(expr, None, None),
        }
    }
}

/// Whether `e`'s signer is in `set` by its declared keys (everything but
/// `when`).
fn declared_match(policy: &Policy, set: &Attestor, e: &Evidence) -> bool {
    e.key.status == "bound"
        && set.members.contains(&e.key.identity_id, &e.key.identity)
        && (set.identity_kinds.is_empty() || set.identity_kinds.contains(&e.key.identity_kind))
        && set.actors.contains(&e.key.actor)
        && (set.authorities.is_empty() || set.authorities.contains(&e.key.authority))
        && (set.issuer_kinds.is_empty() || set.issuer_kinds.contains(&e.key.issuer_kind))
        && policy
            .presence(&e.key)
            .is_some_and(|presence| presence >= set.presence)
        && (set.allow_self || !e.from_self)
}

/// Whether `e` is of a kind `spec` counts, from a person among its
/// members, whatever its result or presence: that person's verdict on the
/// tree it is about.
fn is_signer(spec: &Signoff, e: &Evidence) -> bool {
    spec.kinds.contains(&e.kind)
        && e.key.status == "bound"
        && e.key.actor == "human"
        && e.key.identity_kind == "person"
        && spec.members.contains(&e.key.identity_id, &e.key.identity)
}

/// Whether `e`, a signer's verdict, is a sign-off `spec` counts: a pass,
/// with the presence it asks for. Presence gates only a pass: a fail can
/// only take approval away.
fn is_signoff(policy: &Policy, spec: &Signoff, e: &Evidence) -> bool {
    e.result == "pass"
        && policy
            .presence(&e.key)
            .is_some_and(|presence| presence >= spec.presence)
}

/// Fills each object's `self`, from the change's provenance sessions and
/// agents.
fn mark_self(input: &mut Input) {
    let sessions: BTreeSet<&str> = input
        .provenance
        .iter()
        .flat_map(|record| [record.session.as_str(), record.key.session.as_str()])
        .filter(|session| !session.is_empty())
        .collect();
    let agents: Vec<(&str, &str)> = input
        .provenance
        .iter()
        .filter(|record| !record.agent.is_empty())
        .map(|record| (record.agent.as_str(), record.key.identity_id.as_str()))
        .collect();
    let marks: Vec<bool> = input
        .evidence
        .iter()
        .map(|e| {
            (!e.key.session.is_empty() && sessions.contains(e.key.session.as_str()))
                || (!e.key.agent.is_empty()
                    && agents.iter().any(|(agent, identity)| {
                        *agent == e.key.agent && *identity == e.key.identity_id
                    }))
                || (!e.added_by_agent.is_empty()
                    && agents.iter().any(|(agent, _)| *agent == e.added_by_agent))
        })
        .collect();
    for (e, mark) in input.evidence.iter_mut().zip(marks) {
        e.from_self = mark;
    }
}

/// Normalizes `input.stack` (R3.24): the judged change's entry built from
/// `change` and `provenance`, positions from 1, each change's paths sorted,
/// deduped and cut to [`crate::MAX_STACK_PATHS`], and `size` and `position`.
/// An empty `changes` is the change alone. Returns an input problem, if any.
fn normalize_stack(input: &mut Input) -> Option<String> {
    let judged = crate::input::StackChange::of(&input.change, &input.provenance);
    let id = judged.id.clone();
    let mut problem = None;
    let mut changes = std::mem::take(&mut input.stack.changes);
    if changes.is_empty() {
        changes.push(judged.clone());
    } else if let Some(at) = changes.iter().position(|change| change.id == id) {
        changes[at] = judged.clone();
    } else {
        problem = Some("the stack does not contain the change judged".to_owned());
        changes.push(judged.clone());
    }
    if changes.len() > crate::MAX_STACK {
        problem.get_or_insert_with(|| {
            format!(
                "the stack has {} changes; a policy judges at most {}",
                changes.len(),
                crate::MAX_STACK
            )
        });
        changes.truncate(crate::MAX_STACK);
    }
    for (index, change) in changes.iter_mut().enumerate() {
        change.position = i64::try_from(index + 1).unwrap_or(i64::MAX);
        change.paths.sort();
        change.paths.dedup();
        let total = i64::try_from(change.paths.len()).unwrap_or(i64::MAX);
        change.paths_total = change.paths_total.max(total);
        change.paths.truncate(crate::MAX_STACK_PATHS);
        // The author lists are sorted and deduplicated so that a pair's
        // smallest shared value is found by a linear merge (S-304).
        for values in [
            &mut change.sessions,
            &mut change.client_sessions,
            &mut change.agents,
            &mut change.models,
            &mut change.actors,
        ] {
            values.sort();
            values.dedup();
        }
    }
    input.stack.position = changes
        .iter()
        .find(|change| change.id == id)
        .map_or(0, |change| change.position);
    input.stack.size = i64::try_from(changes.len()).unwrap_or(i64::MAX);
    input.stack.changes = changes;
    problem
}

/// Which tree an evidence object is about: the one being judged, the
/// submitted tree a `[[transfer]]` rule offers in a tested evaluation
/// (R3.15), or one of the earlier versions of the change a
/// `from = "earlier"` rule allows (R3.48).
#[derive(Clone, Copy)]
enum Source<'a> {
    /// On the judged tree.
    Judged,
    /// On this submitted tree, offered for transfer.
    Transfer(&'a str),
    /// On an earlier version, an object a `from = "earlier"` rule carries.
    Earlier(&'a BTreeMap<String, Carry>),
}

impl Source<'_> {
    /// Whether `e` is an object of this source (no source reads the pair's
    /// target; a cached object is matched by [`newest_cached`] instead).
    fn holds(self, e: &Evidence) -> bool {
        match self {
            Source::Judged => e.transferred_from.is_empty(),
            Source::Transfer(tree) => !tree.is_empty() && e.transferred_from == tree,
            Source::Earlier(allowed) => allowed.contains_key(&e.id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    Rebased,
    Carried,
    Amended,
    Unread,
}

impl Edit {
    fn as_str(self) -> &'static str {
        match self {
            Edit::Rebased => "rebased",
            Edit::Carried => "carried",
            Edit::Amended => "amended",
            Edit::Unread => "unread",
        }
    }
}

/// What the `from = "earlier"` rules made of the versions (R3.48).
#[derive(Default)]
struct Versions {
    /// Each earlier object a rule carries, by evidence id.
    allowed: BTreeMap<String, Carry>,
    report: Vec<EarlierVersion>,
}

/// The rule that carries an earlier object, and the version that offered
/// it: the one it was given on.
struct Carry {
    rule: String,
    commit: String,
    edit: Edit,
}

/// Where a transferred pair came from (R3.15, R3.48, R3.18), owned so it
/// outlives the borrow of the evaluation it was found in.
struct TransferredOrigin {
    from: &'static str,
    rule: String,
    tree: String,
    commit: String,
    edit: String,
    relation: String,
}

impl TransferredOrigin {
    fn record(&self, kind: &str, evidence: &Evidence) -> Transferred {
        Transferred {
            kind: kind.to_owned(),
            target: evidence.target.clone(),
            evidence_id: evidence.id.clone(),
            tree: self.tree.clone(),
            rule: self.rule.clone(),
            from: self.from.to_owned(),
            commit: self.commit.clone(),
            edit: self.edit.clone(),
            relation: self.relation.clone(),
        }
    }
}

impl Versions {
    fn record(&self, kind: &str, evidence: &Evidence, rule: &str) -> Transferred {
        let (commit, edit) = self
            .allowed
            .get(&evidence.id)
            .map_or((String::new(), ""), |carry| {
                (carry.commit.clone(), carry.edit.as_str())
            });
        Transferred {
            kind: kind.to_owned(),
            target: evidence.target.clone(),
            evidence_id: evidence.id.clone(),
            tree: evidence.transferred_from.clone(),
            rule: rule.to_owned(),
            from: "earlier".to_owned(),
            commit,
            edit: edit.to_owned(),
            relation: String::new(),
        }
    }
}

/// What each `from = "unaffected"` rule made of each cached tree (R3.18).
#[derive(Default)]
struct Selections {
    /// The report, in input order, at most [`crate::MAX_CACHED`].
    trees: Vec<CachedTree>,
    /// `input.cached`'s index to `trees`'s index, for the trees read.
    index: Vec<Option<usize>>,
    /// Each applying selection, in tree order then file order: what it
    /// allows for reuse.
    allowed: Vec<Allowed>,
}

/// One applying selection's allowed targets (R3.18).
struct Allowed {
    /// The index in [`Selections::trees`].
    tree: usize,
    /// The index of the selection in that tree's `selections`.
    selection: usize,
    /// Every path was ignored: any pair of the kind may reuse.
    empty: bool,
    /// The unaffected targets, when `empty` is false.
    targets: BTreeSet<String>,
}

impl Selections {
    /// The input trees whose selections allow `target` of `kind`; with
    /// `enforce`, only rules that reuse (R3.18).
    fn allowers(&self, kind: &str, target: &str, enforce: bool) -> Vec<(usize, usize)> {
        self.allowed
            .iter()
            .filter(|allowed| {
                let selection = &self.trees[allowed.tree].selections[allowed.selection];
                selection.kind == kind
                    && (!enforce || selection.mode == "enforce")
                    && (allowed.empty || allowed.targets.contains(target))
            })
            .map(|allowed| (allowed.tree, allowed.selection))
            .collect()
    }

    /// Records a reuse under `(tree, selection)` and returns where the pair
    /// came from.
    fn reuse(&mut self, tree: usize, selection: usize) -> TransferredOrigin {
        self.trees[tree].selections[selection].reused += 1;
        let entry = &self.trees[tree];
        TransferredOrigin {
            from: "unaffected",
            rule: entry.selections[selection].rule.clone(),
            tree: entry.tree.clone(),
            commit: entry.commit.clone(),
            edit: String::new(),
            relation: entry.relation.clone(),
        }
    }

    /// "Would reuse" in report mode: the first allowed selection on the
    /// tree that holds the newest pass (R3.18).
    fn count_report(&mut self, tree: usize, selection: usize) {
        self.trees[tree].selections[selection].reused += 1;
    }

    /// A pair an enforcing rule's cached tree decides with a trusted pass
    /// (R3.18), and the record of where it came from. A newer fail in the
    /// pool stops it.
    fn reuse_pair<'a>(
        &mut self,
        evaluator: &'a Evaluator,
        require: &Require,
        kind: &str,
        target: &str,
    ) -> Option<(&'a Evidence, TransferredOrigin)> {
        let allowers = self.allowers(kind, target, true);
        if allowers.is_empty() {
            return None;
        }
        let trees: BTreeSet<usize> = allowers.iter().map(|(tree, _)| *tree).collect();
        let (tree, evidence) = newest_cached(evaluator, require, kind, target, self, &trees)?;
        if evidence.result != "pass" {
            return None;
        }
        let (tree, selection) = *allowers.iter().find(|(at, _)| *at == tree)?;
        Some((evidence, self.reuse(tree, selection)))
    }

    /// Counts a report rule's "would reuse" for a pair nothing decided
    /// (R3.18); it never satisfies the pair.
    fn would_reuse(
        &mut self,
        evaluator: &Evaluator,
        require: &Require,
        kind: &str,
        target: &str,
    ) -> bool {
        let allowers = self.allowers(kind, target, false);
        if allowers.is_empty() {
            return false;
        }
        let trees: BTreeSet<usize> = allowers.iter().map(|(tree, _)| *tree).collect();
        let Some((tree, evidence)) = newest_cached(evaluator, require, kind, target, self, &trees)
        else {
            return false;
        };
        if evidence.result != "pass" {
            return false;
        }
        let Some(&(tree, selection)) = allowers.iter().find(|(at, _)| *at == tree) else {
            return false;
        };
        self.count_report(tree, selection);
        true
    }

    /// The missed diagnostic (R3.18): the judged tree failed a pair whose
    /// pool's newest verdict is a pass, so a dependency is missing from the
    /// table, or that pass was flaky.
    fn missed(
        &self,
        evaluator: &Evaluator,
        require: &Require,
        kind: &str,
        target: &str,
    ) -> Option<Diagnostic> {
        let allowers = self.allowers(kind, target, false);
        if allowers.is_empty() {
            return None;
        }
        let trees: BTreeSet<usize> = allowers.iter().map(|(tree, _)| *tree).collect();
        let (tree, evidence) = newest_cached(evaluator, require, kind, target, self, &trees)?;
        if evidence.result != "pass" {
            return None;
        }
        let &(tree, selection) = allowers.iter().find(|(at, _)| *at == tree)?;
        let entry = &self.trees[tree];
        let selection = &entry.selections[selection];
        let what = if target.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind} ({target})")
        };
        Some(Diagnostic {
            rule: selection.rule.clone(),
            field: "uses".to_owned(),
            message: format!(
                "{what} fails on this tree, but [[transfer]] {} found it unaffected since {} {}, where it passed: a dependency is missing from [transfer.uses], or the pass there was flaky",
                selection.rule, entry.relation, entry.commit
            ),
            ..Diagnostic::default()
        })
    }
}

/// What an earlier version's input says about it (R3.48), normalized: how
/// the change got from it to the judged one, and its paths, sorted, with
/// whether each list was cut.
struct Facts {
    edit: Edit,
    edited: Vec<String>,
    edited_total: i64,
    edited_cut: bool,
    moved: Vec<String>,
    moved_cut: bool,
}

impl Facts {
    fn of(version: &Earlier) -> Facts {
        let sorted = |paths: &[String]| {
            let mut paths = paths.to_vec();
            paths.sort();
            paths.dedup();
            paths
        };
        let edited = sorted(&version.edited);
        let moved = sorted(&version.moved);
        let edited_total = version.edited_total.max(len(edited.len()));
        let edit = if !version.complete || version.tree.is_empty() {
            Edit::Unread
        } else if edited_total > 0 {
            Edit::Amended
        } else if version.carried {
            Edit::Carried
        } else {
            Edit::Rebased
        };
        Facts {
            edit,
            edited_cut: edited_total > len(edited.len()) || edited.len() > crate::MAX_OVERLAP_PATHS,
            moved_cut: version.moved_total > len(moved.len())
                || moved.len() > crate::MAX_OVERLAP_PATHS,
            edited,
            edited_total,
            moved,
        }
    }

    /// Why `rule` does not apply to the version, before its `when` runs.
    fn stops(&self, rule: &crate::format::TransferRule) -> Option<(&'static str, String)> {
        let first = |paths: &[String]| paths.first().cloned().unwrap_or_default();
        if self.edit == Edit::Unread {
            return Some(("unread", String::new()));
        }
        if self.edited_cut {
            return Some(("edited", first(&self.edited)));
        }
        if let Some(path) = self.edited.iter().find(|path| !rule.ignore.matches(path)) {
            return Some(("edited", path.clone()));
        }
        if !rule.unchanged.is_empty() {
            if self.moved_cut {
                return Some(("moved", first(&self.moved)));
            }
            if let Some(path) = self.moved.iter().find(|path| rule.unchanged.matches(path)) {
                return Some(("moved", path.clone()));
            }
        }
        None
    }
}

/// The versions an evaluation reads, by index: the first
/// [`crate::MAX_EARLIER`], one per commit, none at the judged commit or
/// tree. Two versions may share a tree with different diffs, so each keeps
/// its own objects and verdicts.
fn earlier_versions(input: &Input) -> Vec<usize> {
    let mut commits = BTreeSet::new();
    input
        .earlier
        .iter()
        .enumerate()
        .take(crate::MAX_EARLIER)
        .filter(|(_, version)| {
            version.commit != input.change.commit
                && (version.tree.is_empty() || version.tree != input.change.tree)
                && commits.insert(version.commit.as_str())
        })
        .map(|(at, _)| at)
        .collect()
}

/// Whether the lowercase `path` lies in the lowercase `target` (R3.18):
/// `target`'s directory is a component prefix of the path; `.` contains
/// every path.
fn in_lower_target(target: &str, path: &str) -> bool {
    target == "."
        || path == target
        || (path.len() > target.len()
            && path.starts_with(target)
            && path.as_bytes().get(target.len()) == Some(&b'/'))
}

/// Whether `path` lies in `target` (R3.18), ASCII case ignored.
fn in_target(target: &str, path: &str) -> bool {
    in_lower_target(&target.to_ascii_lowercase(), &path.to_ascii_lowercase())
}

/// The targets of `targets` that contain `path`, in their order (R3.18).
fn targets_of<'a>(targets: &'a [String], path: &str) -> impl Iterator<Item = &'a str> {
    targets
        .iter()
        .filter(move |target| in_target(target, path))
        .map(String::as_str)
}

/// The most specific target containing `path`: the longest match, so a
/// definition in a nested target names that target (R3.18).
fn deepest_target<'a>(targets: &'a [String], path: &str) -> Option<&'a str> {
    targets
        .iter()
        .filter(|target| in_target(target, path))
        .max_by_key(|target| target.len())
        .map(String::as_str)
}

/// Each target's declared dependencies under a rule's `[transfer.uses]`
/// (R3.18): the values of every key it matches, or every target when no key
/// matches it.
fn dependencies<'a>(
    rule: &crate::format::TransferRule,
    targets: &'a [String],
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    targets
        .iter()
        .map(|target| {
            let keys: Vec<&Patterns> = rule
                .uses
                .iter()
                .filter(|(key, _)| key.matches(target))
                .map(|(_, values)| values)
                .collect();
            let deps: BTreeSet<&str> = if keys.is_empty() {
                targets.iter().map(String::as_str).collect()
            } else {
                targets
                    .iter()
                    .filter(|other| keys.iter().any(|values| values.matches(other)))
                    .map(String::as_str)
                    .collect()
            };
            (target.as_str(), deps)
        })
        .collect()
}

/// The unaffected targets a selection allows (R3.18): `None` for a full
/// selection, else whether every path was ignored and the targets left.
type AllowedTargets = Option<(bool, BTreeSet<String>)>;

/// One rule's selection for one kind against one cached tree (R3.18), with
/// what it allows for reuse and the diagnostics the cross-check adds.
#[expect(
    clippy::too_many_lines,
    reason = "one pass over the facts, then the reasons and the cross-check"
)]
fn select(
    rule: &crate::format::TransferRule,
    kind: &str,
    cached: &crate::input::Cached,
    targets: &[String],
    lower_targets: &[String],
    deps: &BTreeMap<&str, BTreeSet<&str>>,
) -> (Selection, AllowedTargets, Vec<Diagnostic>) {
    let mode = if rule.report { "report" } else { "enforce" };
    let mut selection = Selection {
        rule: rule.name.clone(),
        kind: kind.to_owned(),
        mode: mode.to_owned(),
        applies: true,
        targets_total: len(targets.len()),
        ..Selection::default()
    };
    let mut diagnostics = Vec::new();
    let changed = &cached.changed;
    if !cached.complete
        || cached.changed_total != len(changed.len())
        || changed.len() > crate::MAX_CACHED_PATHS
    {
        "unread".clone_into(&mut selection.full);
        return (selection, None, diagnostics);
    }
    // R3.48's order: `ignore` drops a path from what affects a target, but
    // never hides a path `unchanged` names (a lockfile is a lockfile).
    if let Some(path) = changed.iter().find(|path| rule.unchanged.matches(path)) {
        "unchanged".clone_into(&mut selection.full);
        selection.path.clone_from(path);
        return (selection, None, diagnostics);
    }
    let kept: Vec<(&String, String)> = changed
        .iter()
        .filter(|path| !rule.ignore.matches(path))
        .map(|path| (path, path.to_ascii_lowercase()))
        .collect();
    if kept.is_empty() {
        return (selection, Some((true, BTreeSet::new())), diagnostics);
    }
    if targets.is_empty() {
        "whole".clone_into(&mut selection.full);
        selection.path.clone_from(kept[0].0);
        return (selection, None, diagnostics);
    }
    if let Some((path, _)) = kept.iter().find(|(_, lower)| {
        !lower_targets
            .iter()
            .any(|target| in_lower_target(target, lower))
    }) {
        "outside".clone_into(&mut selection.full);
        selection.path.clone_from(*path);
        return (selection, None, diagnostics);
    }
    let state = if cached.symbols.state.is_empty() {
        "not_indexed"
    } else {
        cached.symbols.state.as_str()
    };
    if state != "followed" {
        state.clone_into(&mut selection.full);
        return (selection, None, diagnostics);
    }
    if cached.symbols.callers.len() > crate::MAX_CALLERS {
        "capped".clone_into(&mut selection.full);
        return (selection, None, diagnostics);
    }
    // Affected by path, then by a recorded call; a target hit by both keeps
    // the path, which is the more precise reason.
    let mut affected: BTreeMap<String, (&'static str, String)> = BTreeMap::new();
    for (index, target) in lower_targets.iter().enumerate() {
        if let Some((path, _)) = kept
            .iter()
            .find(|(_, lower)| in_lower_target(target, lower))
        {
            affected.insert(targets[index].clone(), ("path", (*path).clone()));
        }
    }
    for caller in &cached.symbols.callers {
        let lower = caller.path.to_ascii_lowercase();
        for (index, target) in lower_targets.iter().enumerate() {
            if in_lower_target(target, &lower) {
                affected
                    .entry(targets[index].clone())
                    .or_insert_with(|| ("calls", caller.name.clone()));
            }
        }
    }
    // The declared dependencies, closed from the affected targets along the
    // reverse edges.
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (target, uses) in deps {
        for used in uses {
            dependents.entry(used).or_default().push(target);
        }
    }
    let mut queue: VecDeque<String> = affected.keys().cloned().collect();
    while let Some(used) = queue.pop_front() {
        for target in dependents.get(used.as_str()).into_iter().flatten() {
            if !affected.contains_key(*target) {
                affected.insert((*target).to_owned(), ("uses", used.clone()));
                queue.push_back((*target).to_owned());
            }
        }
    }
    // A recorded call from a target whose `uses` entry does not name the
    // changed definition's target names a missing edge (decision 1, step 9).
    for (target, (why, _)) in &affected {
        if *why != "calls" {
            continue;
        }
        let keys: Vec<&Patterns> = rule
            .uses
            .iter()
            .filter(|(key, _)| key.matches(target))
            .map(|(_, values)| values)
            .collect();
        if keys.is_empty() {
            continue;
        }
        let Some(deps) = deps.get(target.as_str()) else {
            continue;
        };
        let caller = cached.symbols.callers.iter().find(|caller| {
            targets_of(targets, &caller.path).any(|hit| hit == target.as_str())
                && deepest_target(targets, &caller.defined_in)
                    .is_some_and(|defined| !deps.contains(defined))
        });
        if let Some(caller) = caller {
            let defined = deepest_target(targets, &caller.defined_in).unwrap_or(".");
            diagnostics.push(Diagnostic {
                rule: rule.name.clone(),
                field: "uses".to_owned(),
                message: format!(
                    "{target} calls {}, which this change changes in {defined}, but [[transfer]] {} does not say {target} uses {defined}: add it to [transfer.uses]",
                    caller.name, rule.name
                ),
                ..Diagnostic::default()
            });
            if diagnostics.len() >= crate::MAX_MESSAGE_NEEDS {
                break;
            }
        }
    }
    let affected_total = len(affected.len());
    selection.affected_total = affected_total;
    selection.affected = affected
        .iter()
        .take(crate::MAX_REPORTED_PATHS)
        .map(|(target, (why, via))| AffectedTarget {
            target: target.clone(),
            why: (*why).to_owned(),
            via: via.clone(),
        })
        .collect();
    let allowed = targets
        .iter()
        .filter(|target| !affected.contains_key(*target))
        .cloned()
        .collect();
    (selection, Some((false, allowed)), diagnostics)
}

/// Whether `e` speaks for the pair's `target` (R3.19): an object of that
/// target, or a whole-check object, which stands for every target.
fn covers(e: &Evidence, target: &str) -> bool {
    e.target == target || e.target.is_empty()
}

/// Whether `e` may count in this evaluation (R3.22): a behavioral diff only
/// against the evaluation's base; any other object always.
fn on_base(e: &Evidence, input: &Input) -> bool {
    e.kind != crate::BEHAVIORAL_DIFF
        || (!input.behavior_base.is_empty() && e.behavior.base_tree == input.behavior_base)
}

/// The names of at most [`crate::MAX_MESSAGE_NEEDS`] needs, then how many
/// more there are (R3.19).
fn describe(needs: &[Need]) -> String {
    let names: Vec<String> = needs
        .iter()
        .take(crate::MAX_MESSAGE_NEEDS)
        .map(|need| {
            if need.target.is_empty() {
                need.kind.clone()
            } else {
                format!("{} ({})", need.kind, need.target)
            }
        })
        .collect();
    let text = names.join(", ");
    if needs.len() <= crate::MAX_MESSAGE_NEEDS {
        return text;
    }
    let more = needs.len() - crate::MAX_MESSAGE_NEEDS;
    format!("{text}, and {more} more")
}

/// What decides one (kind, target) pair of a `[[require]]` (R3.19): the
/// newest object that covers it, and where a `[[transfer]]` rule took it
/// from.
struct Verdict<'a> {
    kind: &'a str,
    evidence: &'a Evidence,
    origin: Option<TransferredOrigin>,
}

/// The newest trusted `pass` or `fail` of `kind` and `target` on the cached
/// trees in `trees`, with the tree's index (R3.18): witness time, a failure
/// winning a tie, as on the judged tree.
fn newest_cached<'a>(
    evaluator: &'a Evaluator,
    require: &Require,
    kind: &str,
    target: &str,
    selections: &Selections,
    trees: &BTreeSet<usize>,
) -> Option<(usize, &'a Evidence)> {
    evaluator
        .cached
        .iter()
        .filter_map(|e| {
            let input = *evaluator.cached_of.get(&e.id)?;
            let tree = selections.index.get(input).copied().flatten()?;
            (trees.contains(&tree)
                && e.kind == kind
                && covers(e, target)
                && on_base(e, &evaluator.input)
                && (e.result == "pass" || e.result == "fail")
                && e.attestors
                    .iter()
                    .any(|set| require.attestors.contains(set)))
            .then_some((tree, e))
        })
        .max_by_key(|(_, e)| (e.added_at, e.result == "fail"))
}

impl Policy {
    /// The presence `key` counts as under this policy (R3.43, ADR 0085):
    /// `user_verified` only when its certificate says so and one pin of its
    /// identity, by id or by name, names both its passkey and the origin
    /// the touch ran at ([`Policy::unpinned`]); otherwise `none`. `None` for
    /// a presence this Reef does not know, which meets no requirement.
    /// Evaluation sets every key's `presence` to this before any rule reads
    /// it, and it is the same for a key so set.
    pub fn presence(&self, key: &Key) -> Option<Presence> {
        match Presence::of_key(&key.presence)? {
            Presence::UserVerified if self.unpinned(key).is_none() => Some(Presence::UserVerified),
            _ => Some(Presence::None),
        }
    }

    /// Why `[passkeys]` does not pin `key`'s passkey at its origin for its
    /// identity; `None` when it does. It reads no presence: a key that
    /// claims none is for [`Policy::presence`].
    pub fn unpinned(&self, key: &Key) -> Option<Unpinned> {
        let mut unpinned = Unpinned::Passkey;
        for pin in self.pins_of(key) {
            if pin.origin.covers(&key.passkey_origin) {
                return None;
            }
            unpinned = Unpinned::Origin;
        }
        Some(unpinned)
    }

    /// The pins of `key`'s passkey for its identity, by id or by name: the
    /// origins its touches count at.
    pub fn pins_of<'p>(&'p self, key: &Key) -> impl Iterator<Item = &'p crate::Pin> {
        [&key.identity_id, &key.identity]
            .into_iter()
            .filter(|identity| !identity.is_empty())
            .filter_map(|identity| self.passkeys.get(identity))
            .flatten()
            .filter(|pin| pin.fingerprint == key.passkey)
    }

    /// The SHA-256 of the bytes this policy was loaded from.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// The names of the policy's rules, the built-in ones first, then
    /// `builtin:budget` when the policy has `[budgets]`, then in file order:
    /// the order an evaluation reports.
    pub fn rule_names(&self) -> Vec<String> {
        let mut names: Vec<String> = crate::BUILTIN_RULES.iter().map(|&n| n.to_owned()).collect();
        if self.budgets.is_some() {
            names.push(crate::BUDGET_RULE.to_owned());
        }
        names.extend(self.entries.iter().map(|entry| entry.name().to_owned()));
        names
    }

    /// Evaluates the policy over `input`, on a thread of its own
    /// ([`crate::env::STACK_BYTES`]).
    pub fn evaluate(&self, input: &Input) -> Evaluation {
        match record::views(input) {
            None => self.evaluate_view(input),
            Some(views) => {
                let checked = self.evaluate_view(&views.checked);
                let recorded = self.evaluate_view(&views.recorded);
                record::stricter(checked, recorded, &views)
            }
        }
    }

    fn evaluate_view(&self, input: &Input) -> Evaluation {
        env::on_policy_stack(|| self.evaluate_here(input)).unwrap_or_else(|| Evaluation {
            decision: Decision::Block,
            sha256: self.sha256.clone(),
            version: crate::VERSION,
            diagnostics: Vec::new(),
            rules: vec![
                RuleResult::new("builtin:input", RuleKind::Builtin, Status::Error)
                    .with_message("could not start a thread to evaluate the policy"),
            ],
            input: InputSummary::of(input),
            cost: 0,
            verified: Vec::new(),
            earlier: Vec::new(),
            cached: Vec::new(),
            unbound: Vec::new(),
            unbound_total: 0,
        })
    }

    /// `builtin:description` (R3.16): on a branch whose `[history]`
    /// summarizes landed changes, a change needs a description, since the
    /// summary is its description; and on a branch that is pushed to a git
    /// remote (`[landing] push`, R3.17), whose landed commits reach the host
    /// as they are.
    fn description(&self, input: &Input) -> RuleResult {
        const NAME: &str = "builtin:description";
        if !self.history.summarized() && self.landing.push.is_none() {
            return RuleResult::new(NAME, RuleKind::Builtin, Status::NotApplicable);
        }
        // What the summary keeps (reef_lib::jj::projection::normalize):
        // anything but whitespace, control characters and invisible
        // formatting characters.
        let visible = |c: char| {
            !c.is_whitespace()
                && !c.is_control()
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        };
        if input.change.description.chars().any(visible) {
            return RuleResult::new(NAME, RuleKind::Builtin, Status::Satisfied);
        }
        let branch = match input.landing.destination.as_str() {
            "" => "this branch".to_owned(),
            destination => destination.to_owned(),
        };
        let id = match input.change.id.as_str() {
            "" => "<change>",
            id => id,
        };
        RuleResult::new(NAME, RuleKind::Builtin, Status::Unsatisfied).with_message(format!(
            "a change landing on {branch} needs a description, which is its summary in the landed history: `reef describe {id} -m \"<summary>\"`, then propose it again"
        ))
    }

    #[allow(clippy::too_many_lines)]
    fn evaluate_here(&self, input: &Input) -> Evaluation {
        let mut evaluator = self.prepare(input);
        let transfers = self.transferable(&mut evaluator);
        let versions = self.versions(&mut evaluator);
        let targets = self.target_pairs(&mut evaluator);
        let mut selections = self.selections(&mut evaluator, &targets);
        let mut rules = Vec::new();
        rules.push(match &evaluator.input_problem {
            None => RuleResult::new("builtin:input", RuleKind::Builtin, Status::Satisfied),
            Some(problem) => RuleResult::new("builtin:input", RuleKind::Builtin, Status::Error)
                .with_message(problem.clone()),
        });
        rules.push(if evaluator.input.change.conflicted {
            RuleResult::new("builtin:conflicts", RuleKind::Builtin, Status::Unsatisfied)
                .with_message("the change's tree has a conflict; resolve it first")
        } else {
            RuleResult::new("builtin:conflicts", RuleKind::Builtin, Status::Satisfied)
        });
        rules.push(self.description(&evaluator.input));
        rules.push(policy_file(&evaluator.input));
        rules.push(self.signoff(
            &mut evaluator,
            &self.owners,
            RuleKind::Builtin,
            &Versions::default(),
        ));
        rules.push(resolution(self, &mut evaluator));
        rules.extend(budget(self, &evaluator));
        for entry in &self.entries {
            let result = match entry {
                Entry::Require(require) => self.require(
                    &mut evaluator,
                    require,
                    &transfers,
                    &versions,
                    &targets,
                    &mut selections,
                ),
                Entry::Limits(limits) => limits_result(&evaluator.input, limits),
                Entry::Forbid(forbid) => {
                    let covered: Vec<String> = forbid
                        .filter
                        .covered(&evaluator.input.change.paths)
                        .into_iter()
                        .cloned()
                        .collect();
                    match evaluator.condition(forbid.when.as_ref()) {
                        Err(error) => {
                            RuleResult::new(&forbid.name, RuleKind::Forbid, Status::Error)
                                .with_message(format!("when: {error}"))
                        }
                        Ok(false) => {
                            RuleResult::new(&forbid.name, RuleKind::Forbid, Status::NotApplicable)
                        }
                        Ok(true) if covered.is_empty() => {
                            RuleResult::new(&forbid.name, RuleKind::Forbid, Status::Satisfied)
                        }
                        Ok(true) => {
                            let message = if forbid.message.is_empty() {
                                format!(
                                    "touches {} forbidden path{}",
                                    covered.len(),
                                    if covered.len() == 1 { "" } else { "s" }
                                )
                            } else {
                                forbid.message.clone()
                            };
                            RuleResult::new(&forbid.name, RuleKind::Forbid, Status::Unsatisfied)
                                .with_message(message)
                                .with_paths(&covered)
                        }
                    }
                }
                Entry::Signoff(signoff) => {
                    self.signoff(&mut evaluator, signoff, RuleKind::Signoff, &versions)
                }
                Entry::IndependentTests(independent) => {
                    self.independent_tests(&mut evaluator, independent, &versions)
                }
                Entry::Rule(rule) => match evaluator.condition(rule.when.as_ref()) {
                    Err(error) => RuleResult::new(&rule.name, RuleKind::Rule, Status::Error)
                        .with_message(format!("when: {error}")),
                    Ok(false) => RuleResult::new(&rule.name, RuleKind::Rule, Status::NotApplicable),
                    Ok(true) => match evaluator.run(&rule.expr, None, None) {
                        Ok(true) => RuleResult::new(&rule.name, RuleKind::Rule, Status::Satisfied),
                        Ok(false) => {
                            let message = if rule.message.is_empty() {
                                format!("`{}` is false", rule.expr.source)
                            } else {
                                rule.message.clone()
                            };
                            RuleResult::new(&rule.name, RuleKind::Rule, Status::Unsatisfied)
                                .with_message(message)
                        }
                        Err(error) => RuleResult::new(&rule.name, RuleKind::Rule, Status::Error)
                            .with_message(error),
                    },
                },
            };
            rules.push(result);
        }
        let decision = if rules
            .iter()
            .any(|rule| matches!(rule.status, Status::Unsatisfied | Status::Error))
        {
            Decision::Block
        } else {
            Decision::Allow
        };
        Evaluation {
            decision,
            sha256: self.sha256.clone(),
            version: crate::VERSION,
            diagnostics: self
                .warnings
                .iter()
                .cloned()
                .chain(evaluator.diagnostics)
                .collect(),
            rules,
            input: InputSummary::of(&evaluator.input),
            cost: evaluator.total,
            verified: self.verified(input),
            earlier: versions.report,
            cached: std::mem::take(&mut selections.trees),
            unbound: Vec::new(),
            unbound_total: 0,
        }
    }

    /// The evidence objects of `input` signed by `user_verified` keys, before
    /// evaluation reads their presence as the policy counts it.
    fn verified(&self, input: &Input) -> Vec<VerifiedSigner> {
        input
            .evidence
            .iter()
            .filter(|e| Presence::of_key(&e.key.presence) == Some(Presence::UserVerified))
            .map(|e| {
                let unpinned = self.unpinned(&e.key);
                VerifiedSigner {
                    evidence_id: e.id.clone(),
                    identity: if e.key.identity.is_empty() {
                        e.key.identity_id.clone()
                    } else {
                        e.key.identity.clone()
                    },
                    passkey: e.key.passkey.clone(),
                    origin: e.key.passkey_origin.clone(),
                    pinned: unpinned.is_none(),
                    unpinned: unpinned.map_or("", Unpinned::as_str).to_owned(),
                }
            })
            .collect()
    }

    /// Sorts the input, marks `self` and attestor sets, keeps what the policy
    /// can use, and binds the CEL variables.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn prepare(&self, input: &Input) -> Evaluator {
        let mut input = input.clone();
        // R3.15: only the evaluator marks an object transferred, and only an
        // offered object of a kind a `[[transfer]]` rule names joins.
        for e in &mut input.evidence {
            e.transferred_from.clear();
        }
        let offered = std::mem::take(&mut input.transfer.evidence);
        let mut earlier_of = BTreeMap::new();
        if !input.transfer.tree.is_empty() {
            let kinds = self.transfer_kinds();
            let known: BTreeSet<String> = input.evidence.iter().map(|e| e.id.clone()).collect();
            for mut e in offered {
                if kinds.contains(e.kind.as_str()) && !known.contains(&e.id) {
                    e.transferred_from.clone_from(&input.transfer.tree);
                    input.evidence.push(e);
                }
            }
        } else if self.has_earlier() {
            let mut known: BTreeSet<String> = input.evidence.iter().map(|e| e.id.clone()).collect();
            for at in earlier_versions(&input) {
                let kinds = self.earlier_kinds_for(&input.earlier[at]);
                let version = &mut input.earlier[at];
                let tree = version.tree.clone();
                for mut e in std::mem::take(&mut version.evidence) {
                    if kinds.binary_search(&e.kind).is_ok() && known.insert(e.id.clone()) {
                        e.transferred_from.clone_from(&tree);
                        earlier_of.insert(e.id.clone(), at);
                        input.evidence.push(e);
                    }
                }
            }
        }
        for version in &mut input.earlier {
            version.evidence.clear();
        }
        // R3.18: a cached tree's objects join `evidence` for presence, self
        // and attestor marking, then are kept apart; CEL never reads them,
        // and they never count toward the judged tree's cap.
        let mut cached_of = BTreeMap::new();
        let unaffected = self.unaffected_kinds();
        // The judged tree is the tested tree in a batch's tested evaluation,
        // and the change's own tree otherwise. `batch.tree` is set by the
        // judgment that tests a batch, never by the change's own.
        let judged_tree = if input.batch.tree.is_empty() {
            input.change.tree.clone()
        } else {
            input.batch.tree.clone()
        };
        let mut known: BTreeSet<String> = input.evidence.iter().map(|e| e.id.clone()).collect();
        for (index, cached) in input.cached.iter_mut().enumerate() {
            let tree = cached.tree.clone();
            for mut e in std::mem::take(&mut cached.evidence) {
                if index < crate::MAX_CACHED
                    && unaffected.contains(e.kind.as_str())
                    && !tree.is_empty()
                    && tree != judged_tree
                    && known.insert(e.id.clone())
                {
                    e.transferred_from.clone_from(&tree);
                    cached_of.insert(e.id.clone(), index);
                    input.evidence.push(e);
                }
            }
        }
        let mut problems = Vec::new();
        input.change.paths.sort();
        input.change.paths.dedup();
        input
            .change
            .files
            .sort_by(|a, b| (&a.path, &a.old_path).cmp(&(&b.path, &b.old_path)));
        input.change.parents.sort();
        input.landing.overlap.sort();
        input.landing.overlap.dedup();
        let overlap = i64::try_from(input.landing.overlap.len()).unwrap_or(i64::MAX);
        input.landing.overlap_total = input.landing.overlap_total.max(overlap);
        input.landing.overlap.truncate(crate::MAX_OVERLAP_PATHS);
        input
            .evidence
            .sort_by(|a, b| (a.added_at, &a.id).cmp(&(b.added_at, &b.id)));
        input.provenance.sort_by(|a, b| {
            (a.recorded_at, a.sequence, &a.id).cmp(&(b.recorded_at, b.sequence, &b.id))
        });
        // Every rule, CEL's included, reads a key's effective presence: an
        // unpinned passkey's `user_verified` reads `none`.
        for key in input
            .evidence
            .iter_mut()
            .map(|e| &mut e.key)
            .chain(input.provenance.iter_mut().map(|record| &mut record.key))
        {
            if let Some(presence) = self.presence(key) {
                presence.as_str().clone_into(&mut key.presence);
            }
        }
        for e in &mut input.evidence {
            e.attestors.clear();
            e.artifacts
                .sort_by(|a, b| (&a.name, &a.sha256).cmp(&(&b.name, &b.sha256)));
        }
        if input.change.paths.len() > crate::MAX_PATHS
            || input.change.files.len() > crate::MAX_PATHS
        {
            problems.push(format!(
                "the change touches {} paths; a policy judges at most {}",
                input.change.paths.len().max(input.change.files.len()),
                crate::MAX_PATHS
            ));
            input.change.paths.truncate(crate::MAX_PATHS);
            input.change.files.truncate(crate::MAX_PATHS);
        }
        if input.provenance_ignored > 0 {
            problems.push(format!(
                "{} provenance records of the change were not read",
                input.provenance_ignored
            ));
        }
        mark_self(&mut input);
        if let Some(problem) = normalize_stack(&mut input) {
            problems.push(problem);
        }

        let groups_value = env::to_value(&self.groups);
        let groups_json = serde_json::to_value(&self.groups).unwrap_or_default();
        let mut evaluator = Evaluator {
            sizes: Sizes::default(),
            context: env::context(Vec::new()),
            total: 0,
            diagnostics: Vec::new(),
            input_problem: None,
            input,
            earlier_of,
            cached: Vec::new(),
            cached_of,
        };

        // Attestor sets: the declared keys first, then each set's `when`,
        // per object, over the evidence before it is capped.
        let declared: Vec<Vec<&String>> = evaluator
            .input
            .evidence
            .iter()
            .map(|e| {
                self.attestors
                    .iter()
                    .filter(|(_, set)| declared_match(self, set, e))
                    .map(|(name, _)| name)
                    .collect()
            })
            .collect();
        let mut when_context = env::context(vec![("groups", groups_value.clone())]);
        let mut reported: BTreeSet<&String> = BTreeSet::new();
        let mut matched: Vec<Vec<String>> = Vec::with_capacity(declared.len());
        for (index, names) in declared.iter().enumerate() {
            let mut sets = Vec::new();
            for name in names {
                let set = &self.attestors[*name];
                let Some(when) = &set.when else {
                    sets.push((*name).clone());
                    continue;
                };
                // The cost bound over this one object, exactly: junk elsewhere
                // on the tree cannot inflate it (review finding 2).
                let object = &evaluator.input.evidence[index];
                let when_sizes = {
                    let json = serde_json::to_value(object).unwrap_or_default();
                    Sizes::of(&[
                        ("evidence.*", &json, &shapes().e),
                        ("groups", &groups_json, &shapes().groups),
                    ])
                };
                when_context.add_variable_from_value("e", env::to_value(object));
                match evaluator.run(when, Some(&when_context), Some(&when_sizes)) {
                    Ok(true) => sets.push((*name).clone()),
                    Ok(false) => {}
                    Err(error) => {
                        // An object whose keys the set accepts, and whose
                        // condition could not be decided, may be the newest
                        // verdict: leaving it out could let an older one
                        // decide. So the evaluation blocks (review finding 2).
                        if reported.insert(*name) {
                            let id = &evaluator.input.evidence[index].id;
                            problems.push(format!(
                                "attestors.{name}.when failed on evidence {id}: {error}"
                            ));
                            evaluator.diagnostics.push(Diagnostic {
                                rule: format!("attestors.{name}"),
                                field: "when".to_owned(),
                                message: format!("evidence {id}: {error}"),
                                ..Diagnostic::default()
                            });
                        }
                    }
                }
            }
            matched.push(sets);
        }
        for (e, sets) in evaluator.input.evidence.iter_mut().zip(matched) {
            e.attestors = sets;
        }

        // Keep what can count: every object some set or sign-off rule
        // accepts, and the newest of the rest, so junk cannot push trusted
        // evidence out of view (S-94).
        let approvers = approvers();
        let raisers = self.budgets.map(|caps| raisers(caps.presence));
        let signoffs: Vec<&Signoff> = [&self.owners, &approvers]
            .into_iter()
            .chain(raisers.as_ref())
            .chain(self.entries.iter().filter_map(|entry| match entry {
                Entry::Signoff(signoff) => Some(signoff),
                Entry::IndependentTests(independent) => independent.signoff.as_ref(),
                _ => None,
            }))
            .collect();
        let counts = |e: &Evidence| {
            !e.attestors.is_empty()
                || signoffs.iter().any(|spec| {
                    is_signer(spec, e) && (e.result != "pass" || is_signoff(self, spec, e))
                })
        };
        // R3.18: the cached trees' objects have a budget of their own, across
        // every tree, so they never push the judged tree's out of view; past
        // it none is read, since keeping some could hide a newer failure.
        let cached_trusted = evaluator
            .input
            .evidence
            .iter()
            .filter(|e| evaluator.cached_of.contains_key(&e.id) && counts(e))
            .count();
        let keep_cached = cached_trusted <= crate::EVIDENCE_TRUSTED_MAX;
        if !keep_cached {
            evaluator.diagnostics.push(Diagnostic {
                rule: "transfer".to_owned(),
                field: "from".to_owned(),
                message: format!(
                    "cached trees offer {cached_trusted} evidence objects that count under this policy; over {}, none is read",
                    crate::EVIDENCE_TRUSTED_MAX
                ),
                ..Diagnostic::default()
            });
        }
        let marked = std::mem::take(&mut evaluator.input.evidence);
        let mut judged = Vec::with_capacity(marked.len());
        let mut cached = Vec::new();
        for e in marked {
            if evaluator.cached_of.contains_key(&e.id) {
                if keep_cached && counts(&e) {
                    cached.push(e);
                }
            } else {
                judged.push(e);
            }
        }
        evaluator.input.evidence = judged;
        evaluator.cached = cached;
        // R3.48: an earlier version's objects have a budget of their own, so
        // they never push the judged tree's out of view; past it, none is
        // read, since keeping some could hide a newer failure.
        let tested = !evaluator.input.transfer.tree.is_empty();
        let earlier = |e: &Evidence| !tested && !e.transferred_from.is_empty();
        let earlier_trusted = evaluator
            .input
            .evidence
            .iter()
            .filter(|e| earlier(e) && counts(e))
            .count();
        let keep_earlier = earlier_trusted <= crate::EVIDENCE_TRUSTED_MAX;
        if !keep_earlier {
            evaluator.diagnostics.push(Diagnostic {
                rule: "transfer".to_owned(),
                field: "from".to_owned(),
                message: format!(
                    "earlier versions offer {earlier_trusted} evidence objects that count under this policy; over {}, none is read",
                    crate::EVIDENCE_TRUSTED_MAX
                ),
                ..Diagnostic::default()
            });
        }
        evaluator
            .input
            .evidence
            .retain(|e| !earlier(e) || (keep_earlier && counts(e)));
        let judged = evaluator
            .input
            .evidence
            .iter()
            .filter(|e| !earlier(e))
            .count();
        let trusted = evaluator
            .input
            .evidence
            .iter()
            .filter(|e| !earlier(e) && counts(e))
            .count();
        if trusted > crate::EVIDENCE_TRUSTED_MAX {
            problems.push(format!(
                "{trusted} evidence objects on the tree count under this policy; it reads at most {}",
                crate::EVIDENCE_TRUSTED_MAX
            ));
        }
        let untrusted = judged - trusted;
        let mut drop = untrusted.saturating_sub(crate::EVIDENCE_UNTRUSTED_MAX);
        let mut trusted_left = crate::EVIDENCE_TRUSTED_MAX;
        let dropped = i64::try_from(drop).unwrap_or(i64::MAX)
            + i64::try_from(trusted.saturating_sub(crate::EVIDENCE_TRUSTED_MAX)).unwrap_or(0);
        // Oldest first: drop the oldest untrusted, and trusted past the cap.
        evaluator.input.evidence.retain(|e| {
            if earlier(e) {
                true
            } else if counts(e) {
                if trusted_left == 0 {
                    return false;
                }
                trusted_left -= 1;
                true
            } else if drop > 0 {
                drop -= 1;
                false
            } else {
                true
            }
        });
        evaluator.input.evidence_ignored = evaluator.input.evidence_ignored.saturating_add(dropped);

        // The CEL variables and their sizes. CEL sees a behavioral diff only
        // against the evaluation's base, so no expression reads a diff its
        // requester aimed at another base (R3.22, S-338).
        let visible: Vec<&Evidence> = evaluator
            .input
            .evidence
            .iter()
            .filter(|e| on_base(e, &evaluator.input))
            .collect();
        let change = serde_json::to_value(&evaluator.input.change).unwrap_or_default();
        let evidence = serde_json::to_value(&visible).unwrap_or_default();
        let provenance = serde_json::to_value(&evaluator.input.provenance).unwrap_or_default();
        let landing = serde_json::to_value(&evaluator.input.landing).unwrap_or_default();
        let batch = serde_json::to_value(&evaluator.input.batch).unwrap_or_default();
        let stack = serde_json::to_value(&evaluator.input.stack).unwrap_or_default();
        let budget = serde_json::to_value(&evaluator.input.budget).unwrap_or_default();
        let shapes = shapes();
        evaluator.sizes = Sizes::of(&[
            ("change", &change, &shapes.change),
            ("evidence", &evidence, &shapes.evidence),
            ("provenance", &provenance, &shapes.provenance),
            ("landing", &landing, &shapes.landing),
            ("batch", &batch, &shapes.batch),
            ("stack", &stack, &shapes.stack),
            ("budget", &budget, &shapes.budget),
            ("groups", &groups_json, &shapes.groups),
        ]);
        evaluator.context = env::context(vec![
            ("change", env::to_value(&evaluator.input.change)),
            ("evidence", env::to_value(&visible)),
            ("provenance", env::to_value(&evaluator.input.provenance)),
            ("landing", env::to_value(&evaluator.input.landing)),
            ("batch", env::to_value(&evaluator.input.batch)),
            ("stack", env::to_value(&evaluator.input.stack)),
            ("budget", env::to_value(&evaluator.input.budget)),
            ("groups", groups_value),
        ]);
        if !problems.is_empty() {
            evaluator.input_problem = Some(problems.join("; "));
        }
        evaluator
    }

    /// Why `e`, of a missing need's kind and target, did not count for
    /// `require`: the first reason that applies, over the rule's attestor
    /// sets (R3.13).
    fn rejection(&self, input: &Input, require: &Require, e: &Evidence) -> &'static str {
        if e.result != "pass" && e.result != "fail" {
            return "error";
        }
        if !on_base(e, input) {
            return "other_base";
        }
        match e.key.status.as_str() {
            "bound" => {}
            "unbound" => return "key_unbound",
            "expired" => return "key_expired",
            "revoked" => return "key_revoked",
            _ => return "key_invalid",
        }
        let sets = || {
            require
                .attestors
                .iter()
                .filter_map(|name| self.attestors.get(name))
        };
        if sets().any(|set| declared_match(self, set, e)) {
            return "condition";
        }
        let trusted_but = |set: &Attestor, presence: bool, self_ok: bool| {
            set.members.contains(&e.key.identity_id, &e.key.identity)
                && (set.identity_kinds.is_empty()
                    || set.identity_kinds.contains(&e.key.identity_kind))
                && set.actors.contains(&e.key.actor)
                && (set.authorities.is_empty() || set.authorities.contains(&e.key.authority))
                && (presence
                    || self
                        .presence(&e.key)
                        .is_some_and(|presence| presence >= set.presence))
                && (self_ok || set.allow_self || !e.from_self)
        };
        if sets().any(|set| trusted_but(set, false, true)) {
            return "self";
        }
        if sets().any(|set| trusted_but(set, true, false)) {
            return "presence";
        }
        "untrusted"
    }

    /// The kinds a `[[transfer]]` rule allows in this evaluation, each
    /// mapped to the first rule that took it (R3.15): empty unless this is
    /// a tested evaluation whose trees the input names, whose changed paths
    /// miss every path the change touches, and whose rules' `unchanged`
    /// paths and `when`s allow.
    fn transferable(&self, evaluator: &mut Evaluator) -> BTreeMap<String, String> {
        let mut allowed = BTreeMap::new();
        if !self.has_transfers() || evaluator.input_problem.is_some() {
            return allowed;
        }
        let transfer = &evaluator.input.transfer;
        if transfer.tree.is_empty()
            || transfer.tree != evaluator.input.change.tree
            || evaluator.input.batch.tree.is_empty()
            || evaluator.input.batch.tree == evaluator.input.change.tree
            || transfer.tested_tree != evaluator.input.batch.tree
            || transfer.changed.len() > crate::MAX_OVERLAP_PATHS
            || transfer.changed_total > i64::try_from(transfer.changed.len()).unwrap_or(i64::MAX)
        {
            return allowed;
        }
        let changed: Vec<String> = transfer
            .changed
            .iter()
            .map(|path| path.to_ascii_lowercase())
            .collect();
        let touched: BTreeSet<String> = evaluator
            .input
            .change
            .paths
            .iter()
            .map(|path| path.to_ascii_lowercase())
            .collect();
        if changed.iter().any(|path| touched.contains(path)) {
            return allowed;
        }
        for rule in self.rules_from(TransferFrom::Submitted) {
            if changed.iter().any(|path| rule.unchanged.matches(path)) {
                continue;
            }
            match evaluator.condition(rule.when.as_ref()) {
                Err(message) => evaluator.diagnostics.push(Diagnostic {
                    rule: rule.name.clone(),
                    field: "when".to_owned(),
                    message,
                    ..Diagnostic::default()
                }),
                Ok(false) => {}
                Ok(true) => {
                    for kind in &rule.kinds {
                        allowed
                            .entry(kind.clone())
                            .or_insert_with(|| rule.name.clone());
                    }
                }
            }
        }
        allowed
    }

    /// The kinds an earlier version's objects may count for (R3.48),
    /// sorted: those of the `from = "earlier"` rules its paths do not stop,
    /// before any rule's `when`. Empty for a version not compared whole.
    /// The daemon reads only these kinds from the version, and the
    /// evaluator takes only these.
    pub fn earlier_kinds_for(&self, version: &Earlier) -> Vec<String> {
        let facts = Facts::of(version);
        let kinds: BTreeSet<&str> = self
            .rules_from(TransferFrom::Earlier)
            .filter(|rule| facts.stops(rule).is_none())
            .flat_map(|rule| rule.kinds.iter().map(String::as_str))
            .collect();
        kinds.into_iter().map(str::to_owned).collect()
    }

    fn versions(&self, evaluator: &mut Evaluator) -> Versions {
        let mut versions = Versions::default();
        if !self.has_earlier() || !evaluator.input.transfer.tree.is_empty() {
            return versions;
        }
        let rules: Vec<&crate::format::TransferRule> =
            self.rules_from(TransferFrom::Earlier).collect();
        let mut whens: Vec<Option<Result<bool, String>>> = vec![None; rules.len()];
        let problem = evaluator.input_problem.is_some();
        // Per version read: each kind's first rule that applies to it.
        let mut carries: BTreeMap<usize, BTreeMap<&str, &str>> = BTreeMap::new();
        let mut read: BTreeMap<usize, (String, Edit)> = BTreeMap::new();
        for at in earlier_versions(&evaluator.input) {
            let version = &evaluator.input.earlier[at];
            let commit = version.commit.clone();
            let tree = version.tree.clone();
            let facts = Facts::of(version);
            let edit = facts.edit;
            let mut verdicts = Vec::with_capacity(rules.len());
            for (index, rule) in rules.iter().enumerate() {
                let why = if problem {
                    Some(("input", String::new()))
                } else {
                    facts.stops(rule)
                };
                let why = why.or_else(|| {
                    let when = whens[index].get_or_insert_with(|| {
                        let when = evaluator.condition(rule.when.as_ref());
                        if let Err(message) = &when {
                            evaluator.diagnostics.push(Diagnostic {
                                rule: rule.name.clone(),
                                field: "when".to_owned(),
                                message: message.clone(),
                                ..Diagnostic::default()
                            });
                        }
                        when
                    });
                    match when {
                        Err(_) => Some(("error", String::new())),
                        Ok(false) => Some(("condition", String::new())),
                        Ok(true) => None,
                    }
                });
                if why.is_none() {
                    let kinds = carries.entry(at).or_default();
                    for kind in &rule.kinds {
                        kinds.entry(kind.as_str()).or_insert(rule.name.as_str());
                    }
                }
                let (why, path) = why.unwrap_or_default();
                verdicts.push(EarlierRule {
                    rule: rule.name.clone(),
                    applies: why.is_empty(),
                    why: why.to_owned(),
                    path,
                });
            }
            read.insert(at, (commit.clone(), edit));
            versions.report.push(EarlierVersion {
                commit,
                tree,
                edit: edit.as_str().to_owned(),
                edited: facts
                    .edited
                    .into_iter()
                    .take(crate::MAX_REPORTED_PATHS)
                    .collect(),
                edited_total: facts.edited_total,
                rules: verdicts,
            });
        }
        for e in &evaluator.input.evidence {
            let Some(at) = evaluator.earlier_of.get(&e.id) else {
                continue;
            };
            let Some(rule) = carries.get(at).and_then(|kinds| kinds.get(e.kind.as_str())) else {
                continue;
            };
            let (commit, edit) = &read[at];
            versions.allowed.insert(
                e.id.clone(),
                Carry {
                    rule: (*rule).to_owned(),
                    commit: commit.clone(),
                    edit: *edit,
                },
            );
        }
        versions
    }

    /// Which targets each `[targets]` kind needs on the tree the input is
    /// about (R3.19): the usable input set's targets, or an empty list for
    /// the whole check, with a diagnostic saying why (the `targets` rule,
    /// the kind as its field). A set counts only when its kind and patterns
    /// equal the policy's.
    fn target_pairs(&self, evaluator: &mut Evaluator) -> BTreeMap<String, Vec<String>> {
        let mut pairs = BTreeMap::new();
        for (kind, rule) in &self.targets {
            let set = evaluator
                .input
                .targets
                .iter()
                .find(|set| set.kind == *kind && set.patterns == rule.patterns);
            let mut message = None;
            let targets = match set {
                None => {
                    message = Some(format!(
                        "kind {kind:?} is checked per target, but the input has no target set for its patterns: the whole check is required"
                    ));
                    Vec::new()
                }
                Some(set)
                    if set.cut
                        || set.targets.len() > crate::MAX_TARGETS
                        || set.targets.iter().any(String::is_empty) =>
                {
                    message = Some(format!(
                        "kind {kind:?} has more targets on this tree than Reef reads (at most {MAX_TARGETS}), or they could not be read: the whole check is required",
                        MAX_TARGETS = crate::MAX_TARGETS
                    ));
                    Vec::new()
                }
                Some(set) if set.targets.is_empty() => {
                    message = Some(format!(
                        "no file on this tree matches [targets] {kind}: the whole check is required"
                    ));
                    Vec::new()
                }
                Some(set) => {
                    let mut targets = set.targets.clone();
                    targets.sort();
                    targets.dedup();
                    targets
                }
            };
            if let Some(message) = message {
                evaluator.diagnostics.push(Diagnostic {
                    rule: "targets".to_owned(),
                    field: kind.clone(),
                    message,
                    ..Diagnostic::default()
                });
            }
            pairs.insert(kind.clone(), targets);
        }
        pairs
    }

    /// What each `from = "unaffected"` rule makes of each cached tree
    /// (R3.18): its `when` once, then the selection per kind in "The
    /// evaluator". The facts are the input's; the decisions are here.
    #[expect(
        clippy::too_many_lines,
        reason = "one pass over the trees, then the rules and kinds side by side"
    )]
    fn selections(
        &self,
        evaluator: &mut Evaluator,
        targets: &BTreeMap<String, Vec<String>>,
    ) -> Selections {
        let rules: Vec<&crate::format::TransferRule> =
            self.rules_from(TransferFrom::Unaffected).collect();
        let mut selections = Selections {
            index: vec![None; evaluator.input.cached.len()],
            ..Selections::default()
        };
        if rules.is_empty() || evaluator.input.cached.is_empty() {
            return selections;
        }
        // The judged tree is the tested tree in a batch's tested evaluation,
        // and the change's own tree otherwise; a cached tree is never it.
        let judged = if evaluator.input.batch.tree.is_empty() {
            evaluator.input.change.tree.clone()
        } else {
            evaluator.input.batch.tree.clone()
        };
        let problem = evaluator.input_problem.is_some();
        let mut states: Vec<(&'static str, bool)> = Vec::with_capacity(rules.len());
        for rule in &rules {
            let state = if problem {
                ("input", false)
            } else {
                match evaluator.condition(rule.when.as_ref()) {
                    Ok(true) => ("", true),
                    Ok(false) => ("condition", false),
                    Err(message) => {
                        evaluator.diagnostics.push(Diagnostic {
                            rule: rule.name.clone(),
                            field: "when".to_owned(),
                            message,
                            ..Diagnostic::default()
                        });
                        ("error", false)
                    }
                }
            };
            states.push(state);
        }
        for (index, cached) in evaluator
            .input
            .cached
            .iter()
            .enumerate()
            .take(crate::MAX_CACHED)
        {
            if cached.tree.is_empty() || cached.tree == judged {
                continue;
            }
            selections.index[index] = Some(selections.trees.len());
            selections.trees.push(CachedTree {
                commit: cached.commit.clone(),
                tree: cached.tree.clone(),
                relation: cached.relation.clone(),
                selections: Vec::new(),
            });
        }
        let mut diagnostics = Vec::new();
        for (rule_index, rule) in rules.iter().enumerate() {
            let (why, applies) = states[rule_index];
            for kind in &rule.kinds {
                let kind_targets = targets.get(kind.as_str()).cloned().unwrap_or_default();
                let lower_targets: Vec<String> = kind_targets
                    .iter()
                    .map(|target| target.to_ascii_lowercase())
                    .collect();
                let deps = dependencies(rule, &kind_targets);
                for (index, cached) in evaluator
                    .input
                    .cached
                    .iter()
                    .enumerate()
                    .take(crate::MAX_CACHED)
                {
                    let Some(tree) = selections.index[index] else {
                        continue;
                    };
                    let at = selections.trees[tree].selections.len();
                    if !applies {
                        selections.trees[tree].selections.push(Selection {
                            rule: rule.name.clone(),
                            kind: kind.clone(),
                            mode: if rule.report { "report" } else { "enforce" }.to_owned(),
                            applies: false,
                            why: why.to_owned(),
                            targets_total: len(kind_targets.len()),
                            ..Selection::default()
                        });
                        continue;
                    }
                    let (selection, allowed, found) =
                        select(rule, kind, cached, &kind_targets, &lower_targets, &deps);
                    selections.trees[tree].selections.push(selection);
                    if let Some((empty, allowed)) = allowed {
                        selections.allowed.push(Allowed {
                            tree,
                            selection: at,
                            empty,
                            targets: allowed,
                        });
                    }
                    diagnostics.extend(found);
                }
            }
        }
        evaluator.diagnostics.extend(diagnostics);
        selections
    }

    /// The newest object of `kind` and `target` that counts for `require`
    /// on `source`: a `pass` or `fail` from the rule's attestor sets, by
    /// witness time, a failure winning a tie (review finding 12).
    fn newest<'a>(
        evaluator: &'a Evaluator,
        require: &Require,
        kind: &str,
        target: &str,
        source: Source<'_>,
    ) -> Option<&'a Evidence> {
        evaluator
            .input
            .evidence
            .iter()
            .filter(|e| {
                source.holds(e)
                    && e.kind == kind
                    && covers(e, target)
                    && on_base(e, &evaluator.input)
                    && (e.result == "pass" || e.result == "fail")
                    && e.attestors
                        .iter()
                        .any(|set| require.attestors.contains(set))
            })
            .max_by_key(|e| (e.added_at, e.result == "fail"))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one pass over the pairs, then the fold and the message"
    )]
    fn require(
        &self,
        evaluator: &mut Evaluator,
        require: &Require,
        transfers: &BTreeMap<String, String>,
        versions: &Versions,
        targets: &BTreeMap<String, Vec<String>>,
        selections: &mut Selections,
    ) -> RuleResult {
        let covered: Vec<String> = require
            .filter
            .covered(&evaluator.input.change.paths)
            .into_iter()
            .cloned()
            .collect();
        if !require.filter.applies(&evaluator.input.change.paths) {
            return RuleResult::new(&require.name, RuleKind::Require, Status::NotApplicable);
        }
        match evaluator.condition(require.when.as_ref()) {
            Err(error) => {
                return RuleResult::new(&require.name, RuleKind::Require, Status::Error)
                    .with_message(format!("when: {error}"));
            }
            Ok(false) => {
                return RuleResult::new(&require.name, RuleKind::Require, Status::NotApplicable);
            }
            Ok(true) => {}
        }
        let mut result = RuleResult::new(&require.name, RuleKind::Require, Status::Satisfied)
            .with_paths(&covered);
        if evaluator.input.behavior_base.is_empty()
            && require
                .kinds
                .iter()
                .any(|kind| kind == crate::BEHAVIORAL_DIFF)
        {
            evaluator.diagnostics.push(Diagnostic {
                rule: require.name.clone(),
                field: crate::BEHAVIORAL_DIFF.to_owned(),
                message: "behavioral-diff compares against a single parent; this change has \
                          none with a resolved tree (a merge, a change on the root, or a \
                          conflicted parent), so no behavioral-diff evidence counts for it: \
                          rebase it onto the destination or resolve its parent's conflict; a \
                          policy that lets merges land without a diff must ask a person's \
                          sign-off instead (docs/policy.md)"
                    .to_owned(),
                ..Diagnostic::default()
            });
        }
        let mut verdicts = Vec::new();
        let mut missed = Vec::new();
        for kind in &require.kinds {
            let needed: Vec<&str> = if require.targets.is_empty() {
                match targets.get(kind.as_str()) {
                    Some(list) if !list.is_empty() => list.iter().map(String::as_str).collect(),
                    _ => vec![""],
                }
            } else {
                require.targets.iter().map(String::as_str).collect()
            };
            for target in &needed {
                match Self::newest(evaluator, require, kind, target, Source::Judged) {
                    None => {
                        if let Some(rule) = transfers.get(kind.as_str()) {
                            let source = Source::Transfer(&evaluator.input.transfer.tree);
                            let offered = Self::newest(evaluator, require, kind, target, source);
                            if let Some(evidence) = offered.filter(|e| e.result == "pass") {
                                verdicts.push(Verdict {
                                    kind,
                                    evidence,
                                    origin: Some(TransferredOrigin {
                                        from: "submitted",
                                        rule: rule.clone(),
                                        tree: evaluator.input.transfer.tree.clone(),
                                        commit: String::new(),
                                        edit: String::new(),
                                        relation: String::new(),
                                    }),
                                });
                                continue;
                            }
                        }
                        let source = Source::Earlier(&versions.allowed);
                        let offered = Self::newest(evaluator, require, kind, target, source);
                        if let Some(evidence) = offered.filter(|e| e.result == "pass") {
                            let carry = &versions.allowed[&evidence.id];
                            verdicts.push(Verdict {
                                kind,
                                evidence,
                                origin: Some(TransferredOrigin {
                                    from: "earlier",
                                    rule: carry.rule.clone(),
                                    tree: evidence.transferred_from.clone(),
                                    commit: carry.commit.clone(),
                                    edit: carry.edit.as_str().to_owned(),
                                    relation: String::new(),
                                }),
                            });
                            continue;
                        }
                        if let Some((evidence, origin)) =
                            selections.reuse_pair(evaluator, require, kind, target)
                        {
                            verdicts.push(Verdict {
                                kind,
                                evidence,
                                origin: Some(origin),
                            });
                            continue;
                        }
                        selections.would_reuse(evaluator, require, kind, target);
                        let missing = self.missing(evaluator, require, kind, target);
                        result.missing.push(missing);
                    }
                    Some(evidence) => {
                        if evidence.result == "fail"
                            && let Some(diagnostic) =
                                selections.missed(evaluator, require, kind, target)
                        {
                            missed.push(diagnostic);
                        }
                        verdicts.push(Verdict {
                            kind,
                            evidence,
                            origin: None,
                        });
                    }
                }
            }
        }
        // One record per object: a whole-check object decides many pairs and
        // is named once (R3.19).
        let mut decided: BTreeSet<&str> = BTreeSet::new();
        for verdict in verdicts {
            let evidence = verdict.evidence;
            if !decided.insert(evidence.id.as_str()) {
                continue;
            }
            if let Some(origin) = verdict.origin {
                result.evidence_ids.push(evidence.id.clone());
                result
                    .transferred
                    .push(origin.record(verdict.kind, evidence));
            } else if evidence.result == "fail" {
                result.failed.push(Need {
                    kind: verdict.kind.to_owned(),
                    target: evidence.target.clone(),
                    evidence_ids: vec![evidence.id.clone()],
                    attestors: require.attestors.clone(),
                    ..Need::default()
                });
            } else {
                result.evidence_ids.push(evidence.id.clone());
            }
        }
        evaluator.diagnostics.extend(missed);
        if !result.missing.is_empty() || !result.failed.is_empty() {
            result.status = Status::Unsatisfied;
            result.message = if require.message.is_empty() {
                let mut parts = Vec::new();
                if !result.missing.is_empty() {
                    parts.push(format!(
                        "needs passing {} from {}",
                        describe(&result.missing),
                        require.attestors.join(" or ")
                    ));
                }
                if !result.failed.is_empty() {
                    parts.push(format!("{} failed", describe(&result.failed)));
                }
                parts.join("; ")
            } else {
                require.message.clone()
            };
        }
        result
    }

    /// The need for a pair nothing decides on the judged tree, with the
    /// objects that were there and did not count (R3.13).
    fn missing(&self, evaluator: &Evaluator, require: &Require, kind: &str, target: &str) -> Need {
        let rejected: Vec<Rejected> = evaluator
            .input
            .evidence
            .iter()
            .rev()
            .filter(|e| Source::Judged.holds(e) && e.kind == kind && covers(e, target))
            .map(|e| Rejected {
                evidence_id: e.id.clone(),
                why: self.rejection(&evaluator.input, require, e).to_owned(),
            })
            .collect();
        Need {
            kind: kind.to_owned(),
            target: target.to_owned(),
            attestors: require.attestors.clone(),
            rejected_total: i64::try_from(rejected.len()).unwrap_or(i64::MAX),
            rejected: rejected.into_iter().take(crate::MAX_REJECTED).collect(),
            ..Need::default()
        }
    }

    fn signoff(
        &self,
        evaluator: &mut Evaluator,
        spec: &Signoff,
        kind: RuleKind,
        versions: &Versions,
    ) -> RuleResult {
        let covered: Vec<String> = spec
            .filter
            .covered(&evaluator.input.change.paths)
            .into_iter()
            .cloned()
            .collect();
        let applies = if kind == RuleKind::Builtin {
            !covered.is_empty()
        } else {
            spec.filter.applies(&evaluator.input.change.paths)
        };
        if !applies {
            return RuleResult::new(&spec.name, kind, Status::NotApplicable);
        }
        match evaluator.condition(spec.when.as_ref()) {
            Err(error) => {
                return RuleResult::new(&spec.name, kind, Status::Error)
                    .with_message(format!("when: {error}"));
            }
            Ok(false) => return RuleResult::new(&spec.name, kind, Status::NotApplicable),
            Ok(true) => {}
        }
        signed(self, evaluator, spec, kind, &covered, versions)
    }

    /// An `[[independent_tests]]` entry (R3.24): for its `code` and `tests`
    /// paths, code and tests in the change's stack must come from changes
    /// with no author in common, unless a person signs off.
    fn independent_tests(
        &self,
        evaluator: &mut Evaluator,
        rule: &IndependentTests,
        versions: &Versions,
    ) -> RuleResult {
        let kind = RuleKind::IndependentTests;
        let touches = crate::authorship::classify(rule, &evaluator.input.change.paths);
        if touches.code.is_empty() && touches.tests.is_empty() {
            return RuleResult::new(&rule.name, kind, Status::NotApplicable);
        }
        match evaluator.condition(rule.when.as_ref()) {
            Err(error) => {
                return RuleResult::new(&rule.name, kind, Status::Error)
                    .with_message(format!("when: {error}"));
            }
            Ok(false) => return RuleResult::new(&rule.name, kind, Status::NotApplicable),
            Ok(true) => {}
        }
        // The paths this entry classifies: the judged change's, which the
        // input never cuts below 100,000, and every other member's, which
        // the stack input cuts at 10,000. The members' author lists are
        // charged too, so a stack padded with them cannot stall the
        // evaluation unmeasured (S-304).
        let classified = evaluator.input.change.paths.len()
            + evaluator
                .input
                .stack
                .changes
                .iter()
                .filter(|change| change.position != evaluator.input.stack.position)
                .map(|change| change.paths.len())
                .sum::<usize>()
            + evaluator
                .input
                .stack
                .changes
                .iter()
                .map(|change| {
                    change.sessions.len()
                        + change.client_sessions.len()
                        + change.agents.len()
                        + change.models.len()
                        + change.actors.len()
                })
                .sum::<usize>();
        if let Err(error) = evaluator.charge(u64::try_from(classified).unwrap_or(u64::MAX)) {
            return RuleResult::new(&rule.name, kind, Status::Error).with_message(error);
        }
        let mut paths = touches.code.clone();
        paths.extend(touches.tests.iter().cloned());
        let conflicts = crate::authorship::conflicts(
            rule,
            &evaluator.input.change.paths,
            &evaluator.input.stack,
        );
        if conflicts.is_empty() {
            return RuleResult::new(&rule.name, kind, Status::Satisfied).with_paths(&paths);
        }
        let mut result = match &rule.signoff {
            None => RuleResult::new(&rule.name, kind, Status::Unsatisfied).with_paths(&paths),
            Some(spec) => signed(self, evaluator, spec, kind, &paths, versions),
        };
        if result.status == Status::Unsatisfied {
            result.message = if rule.message.is_empty() {
                independent_message(
                    &conflicts,
                    result.signoff.as_ref(),
                    evaluator.input.stack.position,
                )
            } else {
                rule.message.clone()
            };
        }
        result
    }
}

/// Why an `[[independent_tests]]` entry is unsatisfied (R3.24): the
/// conflicts, at most three, and the sign-off it could take.
fn independent_message(
    conflicts: &[Conflict],
    signoff: Option<&SignoffNeed>,
    position: i64,
) -> String {
    let mut items: Vec<String> = conflicts
        .iter()
        .map(|conflict| match conflict {
            Conflict::Itself => "this change touches both".to_owned(),
            Conflict::With {
                position: at,
                change,
                shared,
            } => {
                let short: String = change.chars().take(12).collect();
                let direction = if *at < position { "below" } else { "above" };
                match shared {
                    Shared::Unrecorded(no) if *no == position => {
                        "this change has no provenance record".to_owned()
                    }
                    Shared::Unrecorded(_) => format!(
                        "change {short} {direction} it, which Reef has no provenance record of"
                    ),
                    Shared::Workspace(session) => format!(
                        "change {short} {direction} it, which shares workspace session {session}"
                    ),
                    Shared::ClientSession(session) => format!(
                        "change {short} {direction} it, which shares client session {session}"
                    ),
                    Shared::Agent(agent) => {
                        format!("change {short} {direction} it, which shares agent {agent}")
                    }
                }
            }
        })
        .collect();
    let more = items.len().saturating_sub(3);
    items.truncate(3);
    let mut list = items.join(", ");
    if more > 0 {
        use std::fmt::Write as _;
        let _ = write!(list, ", and {more} more");
    }
    let tail = match signoff {
        None => String::new(),
        Some(need) => {
            let mut who = need.groups.clone();
            who.extend(need.identities.iter().cloned());
            let who = if who.is_empty() {
                "a person".to_owned()
            } else {
                who.join(", ")
            };
            format!(
                ", or get {} sign-off{} from {who} ({} so far)",
                need.count,
                if need.count == 1 { "" } else { "s" },
                need.have
            )
        }
    };
    format!(
        "code and tests by one author: {list}; move the tests to a change by another author{tail}"
    )
}

/// `spec`'s sign-offs on the tree, counted, as the result of a rule that
/// applies to `covered`; then, for an identity with none there, one on an
/// earlier version `versions` allows for its kind (R3.48), recorded in
/// `transferred`.
fn signed(
    policy: &Policy,
    evaluator: &Evaluator,
    spec: &Signoff,
    kind: RuleKind,
    covered: &[String],
    versions: &Versions,
) -> RuleResult {
    let identity = |e: &Evidence| {
        let key = if e.key.identity_id.is_empty() {
            e.key.identity.clone()
        } else {
            e.key.identity_id.clone()
        };
        let shown = if e.key.identity.is_empty() {
            e.key.identity_id.clone()
        } else {
            e.key.identity.clone()
        };
        (key, shown)
    };
    let mut signers: BTreeMap<String, (String, String)> = BTreeMap::new();
    // R3.48: a person with a verdict of their own on the judged tree (a fail,
    // or a pass the rule counts) is judged there; an earlier version counts
    // only for the rest, and only when their newest such verdict across the
    // allowed versions is a counted pass.
    let mut decided: BTreeSet<String> = BTreeSet::new();
    for e in &evaluator.input.evidence {
        if Source::Judged.holds(e) && is_signer(spec, e) {
            let (key, shown) = identity(e);
            let counted = is_signoff(policy, spec, e);
            if counted || e.result != "pass" {
                decided.insert(key.clone());
            }
            if counted {
                signers.entry(key).or_insert((shown, e.id.clone()));
            }
        }
    }
    let mut carried: Vec<(&Evidence, &str)> = Vec::new();
    for e in evaluator.input.evidence.iter().rev() {
        let Some(rule) = versions.allowed.get(&e.id).map(|carry| carry.rule.as_str()) else {
            continue;
        };
        if !is_signer(spec, e) {
            continue;
        }
        let (key, shown) = identity(e);
        let counted = is_signoff(policy, spec, e);
        if !counted && e.result == "pass" {
            continue;
        }
        if decided.insert(key.clone()) && counted {
            signers.insert(key, (shown, e.id.clone()));
            carried.push((e, rule));
        }
    }
    let have = i64::try_from(signers.len()).unwrap_or(i64::MAX);
    let mut signed_by: Vec<String> = signers.values().map(|(name, _)| name.clone()).collect();
    signed_by.sort();
    let mut result = RuleResult::new(
        &spec.name,
        kind,
        if have >= spec.count {
            Status::Satisfied
        } else {
            Status::Unsatisfied
        },
    )
    .with_paths(covered);
    result.evidence_ids = signers.into_values().map(|(_, id)| id).collect();
    result.evidence_ids.sort();
    result.transferred = carried
        .into_iter()
        .rev()
        .map(|(e, rule)| versions.record(&e.kind, e, rule))
        .collect();
    result.signoff = Some(SignoffNeed {
        groups: spec.members.groups.clone(),
        identities: spec.members.identities.clone(),
        count: spec.count,
        have,
        signed_by,
        presence: spec.presence.as_str().to_owned(),
        kinds: spec.kinds.clone(),
    });
    if result.status == Status::Unsatisfied {
        result.message = if spec.message.is_empty() {
            let mut who: Vec<String> = spec.members.groups.clone();
            who.extend(spec.members.identities.iter().cloned());
            let what = if kind == RuleKind::Builtin {
                "a change to reef-policy.toml or reef-checks.toml needs"
            } else {
                "needs"
            };
            format!(
                "{what} {} sign-off{} from {} ({} so far)",
                spec.count,
                if spec.count == 1 { "" } else { "s" },
                who.join(", "),
                have
            )
        } else {
            spec.message.clone()
        };
    }
    result
}

/// Who approves a resolution (R3.28, `builtin:resolution`): any person,
/// with a sign-off of the kind `[owners]` counts.
fn approvers() -> Signoff {
    Signoff {
        name: "builtin:resolution".to_owned(),
        filter: PathFilter {
            paths: Patterns::empty(),
            except: Patterns::empty(),
        },
        members: Members {
            anyone: true,
            ..Members::default()
        },
        count: 1,
        presence: Presence::None,
        kinds: vec!["signoff".to_owned()],
        when: None,
        message: String::new(),
    }
}

/// Who raises a spent compute budget (R3.20, `builtin:budget`): any person,
/// with `budget` evidence of the `[budgets] presence`.
fn raisers(presence: Presence) -> Signoff {
    Signoff {
        name: crate::BUDGET_RULE.to_owned(),
        filter: PathFilter {
            paths: Patterns::empty(),
            except: Patterns::empty(),
        },
        members: Members {
            anyone: true,
            ..Members::default()
        },
        count: 1,
        presence,
        kinds: vec![crate::BUDGET_KIND.to_owned()],
        when: None,
        message: String::new(),
    }
}

/// `d` in milliseconds, as the input counts time.
fn ms(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// `d` in the figures `builtin:budget` reports (R3.20): `45s`, `12m`, `2h`
/// or `2h 4m`.
fn span(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    let (hours, minutes) = (secs / 3600, (secs % 3600) / 60);
    match (hours, minutes) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

/// `cap`'s figure: `proposal 2h 4m of 2h`, and `agent beta 2h 4m of 2h`
/// when the agent has a label to name.
fn figure(cap: Cap, agent: &str, used: i64, limit: std::time::Duration) -> String {
    let what = match (cap, agent.is_empty()) {
        (Cap::Agent, false) => format!("agent {agent}"),
        (cap, _) => cap.as_str().to_owned(),
    };
    format!("{what} {} of {}", span(used), span(ms(limit)))
}

/// What `cap` sets on its scope of `budget`, and the time that scope has
/// spent: `None` for a cap the policy leaves unset, or the agent cap when
/// the proposal has no agent to charge.
fn capped(
    cap: Cap,
    caps: &crate::format::Budgets,
    budget: &crate::input::Budget,
) -> Option<(i64, std::time::Duration)> {
    let (used, limit) = match cap {
        Cap::Proposal => (budget.proposal_ms, caps.proposal),
        Cap::Agent if budget.agent.is_empty() => return None,
        Cap::Agent => (budget.agent_ms, caps.agent),
        Cap::Repository => (budget.repository_ms, caps.repository),
    };
    Some((used, limit?))
}

/// The figures of the caps `budget` has reached, in [`Cap::ALL`]'s order:
/// `proposal 2h 4m of 2h`.
fn spent_figures(caps: &crate::format::Budgets, budget: &crate::input::Budget) -> Vec<String> {
    caps.spent(budget)
        .into_iter()
        .filter_map(|cap| {
            let (used, limit) = capped(cap, caps, budget)?;
            Some(figure(cap, "", used, limit))
        })
        .collect()
}

/// `builtin:budget` (R3.20): a change whose destination's `[budgets]` cap
/// its executor time has spent lands only with a person's raise on its
/// tree.
fn budget(policy: &Policy, evaluator: &Evaluator) -> Option<RuleResult> {
    let caps = policy.budgets?;
    let budget = &evaluator.input.budget;
    if !budget.measured {
        return Some(RuleResult::new(
            crate::BUDGET_RULE,
            RuleKind::Builtin,
            Status::NotApplicable,
        ));
    }
    let spent = caps.spent(budget);
    if spent.is_empty() {
        let figures: Vec<String> = Cap::ALL
            .into_iter()
            .filter_map(|cap| {
                let (used, limit) = capped(cap, &caps, budget)?;
                Some(figure(cap, &budget.agent, used, limit))
            })
            .collect();
        return Some(
            RuleResult::new(crate::BUDGET_RULE, RuleKind::Builtin, Status::Satisfied)
                .with_message(figures.join(", ")),
        );
    }
    let figures = spent_figures(&caps, budget);
    let mut result = signed(
        policy,
        evaluator,
        &raisers(caps.presence),
        RuleKind::Builtin,
        &[],
        &Versions::default(),
    );
    if result.status == Status::Satisfied {
        let who = result
            .signoff
            .as_ref()
            .map(|need| need.signed_by.join(", "))
            .unwrap_or_default();
        result.message = format!(
            "spent ({}); raised for this tree by {who}",
            figures.join(", ")
        );
        return Some(result);
    }
    result.missing = spent
        .iter()
        .map(|cap| Need {
            kind: crate::BUDGET_KIND.to_owned(),
            target: cap.as_str().to_owned(),
            ..Need::default()
        })
        .collect();
    let change = match evaluator.input.change.id.as_str() {
        "" => "<change>",
        id => id,
    };
    let verified = if caps.presence == Presence::UserVerified {
        " --verified"
    } else {
        ""
    };
    result.message = format!(
        "its compute budget is spent: {}; a person raises it for this tree: reef evidence add --kind budget --result pass --actor human -r {change}{verified}",
        figures.join(", ")
    );
    Some(result)
}

/// `builtin:resolution` (R3.28): a change that resolved a conflict whose
/// resolution needs approval (an `approve` or `ask` tier, or resolved past
/// a block) lands only with a person's sign-off on its tree.
fn resolution(policy: &Policy, evaluator: &mut Evaluator) -> RuleResult {
    const NAME: &str = "builtin:resolution";
    let needing: Vec<&crate::input::Resolution> = evaluator
        .input
        .change
        .resolutions
        .iter()
        .filter(|resolution| resolution.approval)
        .collect();
    let Some(first) = needing.first() else {
        return RuleResult::new(NAME, RuleKind::Builtin, Status::NotApplicable);
    };
    let what = match needing.as_slice() {
        // R3.29: an escalation is why, whatever the tier.
        [_] => format!(
            "conflict {} (tier {}{})",
            first.assignment,
            first.tier,
            if first.escalated {
                "; its resolver asked a person what to build"
            } else {
                ""
            }
        ),
        many => format!("{} conflicts ({} and others)", many.len(), first.assignment),
    };
    let mut result = signed(
        policy,
        evaluator,
        &approvers(),
        RuleKind::Builtin,
        &[],
        &Versions::default(),
    );
    if result.status == Status::Unsatisfied {
        let have = result.signoff.as_ref().map_or(0, |need| need.have);
        result.message =
            format!("resolves {what}: needs a sign-off from a person on this tree ({have} so far)");
    }
    result
}

/// `builtin:policy-file`: a change's own new policy must load.
fn policy_file(input: &Input) -> RuleResult {
    let touched = input
        .change
        .paths
        .iter()
        .any(|path| path.eq_ignore_ascii_case(crate::POLICY_PATH));
    let name = "builtin:policy-file";
    if !touched {
        return RuleResult::new(name, RuleKind::Builtin, Status::NotApplicable);
    }
    if !input.proposed_policy.present {
        return RuleResult::new(name, RuleKind::Builtin, Status::NotApplicable)
            .with_message("the change's tree has no reef-policy.toml (deleted, or only another case of the name); builtin:owners applies");
    }
    match input.proposed_policy.diagnostics.first() {
        None => RuleResult::new(name, RuleKind::Builtin, Status::Satisfied),
        Some(first) => {
            RuleResult::new(name, RuleKind::Builtin, Status::Unsatisfied).with_message(format!(
                "the change's reef-policy.toml does not load ({} problem{}): {}:{first}",
                input.proposed_policy.diagnostics.len(),
                if input.proposed_policy.diagnostics.len() == 1 {
                    ""
                } else {
                    "s"
                },
                crate::POLICY_PATH
            ))
        }
    }
}

fn limits_result(input: &Input, limits: &crate::format::Limits) -> RuleResult {
    let counted: Vec<&String> = input
        .change
        .paths
        .iter()
        .filter(|path| !limits.except.matches(path))
        .collect();
    let files: Vec<&crate::input::File> = input
        .change
        .files
        .iter()
        .filter(|file| !limits.except.matches(&file.path))
        .collect();
    let lines: i64 = files
        .iter()
        .map(|file| file.lines_added.saturating_add(file.lines_removed))
        .fold(0, i64::saturating_add);
    let mut problems = Vec::new();
    let mut large: Vec<&String> = Vec::new();
    if let Some(max) = limits.max_files
        && len(counted.len()) > max
    {
        problems.push(format!("{} files, over max_files {max}", counted.len()));
    }
    if let Some(max) = limits.max_lines
        && lines > max
    {
        problems.push(format!(
            "{lines} lines added and removed, over max_lines {max}"
        ));
    }
    if let Some(max) = limits.max_file_size {
        large = files
            .iter()
            .filter(|file| file.status != "deleted" && file.size > max)
            .map(|file| &file.path)
            .collect();
        if !large.is_empty() {
            problems.push(format!(
                "{} file{} over max_file_size {max} bytes",
                large.len(),
                if large.len() == 1 { "" } else { "s" }
            ));
        }
    }
    if problems.is_empty() {
        RuleResult::new("limits", RuleKind::Limits, Status::Satisfied)
    } else {
        RuleResult::new("limits", RuleKind::Limits, Status::Unsatisfied)
            .with_message(problems.join("; "))
            .with_paths(&large)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_print_in_scientific_form() {
        assert_eq!(scientific(10_000_000), "1e7");
        assert_eq!(scientific(3_200_000_000), "3.2e9");
        assert_eq!(scientific(500), "500");
    }
}
