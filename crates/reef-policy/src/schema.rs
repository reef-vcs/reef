//! The policy file, the input and the evaluation as JSON Schema, which
//! `reef schema policy` prints.
//!
//! The file's schema describes `reef-policy.toml` read as JSON: the same
//! keys and types, with every table closed to unknown keys. It is
//! documentation and editor support; [`crate::Policy::load`] is what
//! checks a file.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::{ConflictDecision, Evaluation, Input};

/// `reef-policy.toml`, format version 1.
#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "reef-policy.toml", rename = "policy.PolicyFile")]
struct File {
    /// The format version: 1.
    version: u32,
    /// Who signs off a change to `reef-policy.toml` and `reef-checks.toml`.
    owners: Owners,
    /// Named sets of identities, by name or by id (`idn_…`).
    #[serde(default)]
    groups: BTreeMap<String, Vec<String>>,
    /// Pinned passkeys (R3.43, #346): each identity, by name or by id
    /// (`idn_…`), and the passkeys whose verification meets `presence =
    /// "user_verified"` for it, each at the origin it must run at.
    #[serde(default)]
    passkeys: BTreeMap<String, Vec<Pin>>,
    /// Named sets of signers whose evidence counts.
    #[serde(default)]
    attestors: BTreeMap<String, Attestor>,
    /// Evidence a change needs.
    #[serde(default)]
    require: Vec<Require>,
    /// Size limits.
    limits: Option<Limits>,
    /// Paths no change may touch.
    #[serde(default)]
    forbid: Vec<Forbid>,
    /// Areas that need a person's sign-off.
    #[serde(default)]
    signoff: Vec<SignoffArea>,
    /// Code and its tests must come from changes with no author in common
    /// (R3.24).
    #[serde(default)]
    independent_tests: Vec<IndependentTests>,
    /// Conflict resolution tiers and attempt caps (R3.28 applies them).
    conflicts: Option<Conflicts>,
    /// How the landing service batches and checks landings (R3.14).
    landing: Option<LandingTable>,
    /// How landed changes are written on this branch (R3.16).
    history: Option<HistoryTable>,
    /// Free rules in CEL.
    #[serde(default)]
    rule: Vec<Rule>,
    /// What the landing queue's priority adds (R3.21).
    priority: Option<PriorityTable>,
    /// Evidence a rule takes from another tree: a batch's submitted tree
    /// (R3.15), a change's earlier version (R3.48), or a related tree for
    /// each unaffected target (R3.18).
    #[serde(default)]
    transfer: Vec<Transfer>,
    /// Evidence kinds checked per target (R3.19): kind to marker-file
    /// patterns; each match's directory is a target.
    #[serde(default)]
    targets: BTreeMap<String, Vec<String>>,
    /// Executor time the landing service may ask for (R3.20).
    budgets: Option<Budgets>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Budgets")]
struct Budgets {
    /// One proposal, over its round; `"<n>m"` or `"<n>h"`, from `"1m"` to
    /// `"1000h"`. Absent sets no cap.
    proposal: Option<String>,
    /// One agent's proposals, over the last 24 hours. Absent sets no cap.
    agent: Option<String>,
    /// The repository's proposals, over the last 24 hours. Absent sets no
    /// cap.
    repository: Option<String>,
    /// `none` or `user_verified`: what a person's raise (kind `budget`)
    /// needs; default `none`.
    presence: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Priority")]
struct PriorityTable {
    /// Added when a person waits on a change; 0 to 1000; default 100.
    human: Option<i64>,
    #[serde(default)]
    rule: Vec<PriorityRuleTable>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.PriorityRule")]
struct PriorityRuleTable {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    except: Vec<String>,
    /// A CEL condition over `change`, `evidence`, `provenance`, `landing`,
    /// `batch` and `groups`.
    when: Option<String>,
    /// -1000 to 1000.
    add: i64,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Transfer")]
struct Transfer {
    /// The rule's name; unique in the file.
    name: String,
    /// `submitted` (default, R3.15): a change's submitted tree, for its
    /// batch's tested tree; `earlier` (R3.48): a change's earlier versions,
    /// wherever its own tree is judged; or `unaffected` (R3.18): a related
    /// tree, for each target the diff between the trees cannot affect.
    from: Option<String>,
    /// The evidence kinds whose verdict on the submitted tree counts on
    /// the batch's tree, never a sign-off kind; with `from = "earlier"`,
    /// whose verdict or sign-off on an earlier version counts; with
    /// `from = "unaffected"`, whose verdict on a related tree counts for an
    /// unaffected target.
    kinds: Vec<String>,
    /// Path patterns that must also be the same on both trees: the check's
    /// configuration.
    #[serde(default)]
    unchanged: Vec<String>,
    /// With `from = "earlier"` or `"unaffected"` and no sign-off kind:
    /// paths whose edits do not stop the rule.
    #[serde(default)]
    ignore: Vec<String>,
    /// With `from = "unaffected"`: each target pattern's dependencies, the
    /// target patterns it uses. A target no key matches depends on every
    /// target.
    #[serde(default)]
    uses: BTreeMap<String, Vec<String>>,
    /// With `from = "unaffected"`: `enforce` (default) reuses pairs, and
    /// `report` computes and reports the selection without reusing any.
    mode: Option<String>,
    /// A CEL condition over `change`, `evidence`, `provenance`, `landing`,
    /// `batch`, `stack` and `groups`.
    when: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Pin")]
struct Pin {
    /// The passkey's fingerprint: the SHA-256 of its public key, 64
    /// lowercase hex.
    fingerprint: String,
    /// The web origin its touch must run at: `http://reef.localhost:17333`, or
    /// `https://<dns name>`.
    origin: String,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Owners")]
struct Owners {
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    identities: Vec<String>,
    /// Distinct identities needed; default 1.
    count: Option<u32>,
    /// `none` or `user_verified`; default `none`.
    presence: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Attestor")]
struct Attestor {
    #[serde(default)]
    identities: Vec<String>,
    #[serde(default)]
    groups: Vec<String>,
    /// `person` or `ci`; default either.
    #[serde(default)]
    identity_kinds: Vec<String>,
    /// `human`, `agent` or `executor`; default `["executor"]`.
    actors: Option<Vec<String>>,
    /// Authority key ids (64 hex); empty for any this daemon verifies.
    #[serde(default)]
    authorities: Vec<String>,
    /// The least presence accepted; default `none`.
    presence: Option<String>,
    /// `exclude` (default) or `allow`: evidence from the change's own
    /// session or agent.
    #[serde(rename = "self")]
    self_: Option<String>,
    /// A CEL condition over `e`, one evidence object, and `groups`.
    when: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Require")]
struct Require {
    name: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    except: Vec<String>,
    kinds: Vec<String>,
    #[serde(default)]
    targets: Vec<String>,
    attestors: Vec<String>,
    when: Option<String>,
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Limits")]
struct Limits {
    max_files: Option<u64>,
    max_lines: Option<u64>,
    /// `"5MiB"`, `"512KiB"`, or a number of bytes.
    max_file_size: Option<serde_json::Value>,
    #[serde(default)]
    except: Vec<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Forbid")]
struct Forbid {
    name: String,
    paths: Vec<String>,
    #[serde(default)]
    except: Vec<String>,
    when: Option<String>,
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.SignoffArea")]
struct SignoffArea {
    name: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    except: Vec<String>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    identities: Vec<String>,
    count: Option<u32>,
    presence: Option<String>,
    /// Evidence kinds that count as a sign-off; default `["signoff"]`.
    kinds: Option<Vec<String>>,
    when: Option<String>,
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.IndependentTests")]
struct IndependentTests {
    name: String,
    /// The code paths; required.
    code: Option<Vec<String>>,
    /// The test paths, which win over `code`; required.
    tests: Option<Vec<String>>,
    #[serde(default)]
    except: Vec<String>,
    /// `workspace`, `session` (default) or `agent`.
    by: Option<String>,
    /// Whether a person's sign-off satisfies it; default true.
    signoff: Option<bool>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    identities: Vec<String>,
    count: Option<u32>,
    presence: Option<String>,
    kinds: Option<Vec<String>>,
    when: Option<String>,
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Landing")]
struct LandingTable {
    /// `batch` (default): `[[require]]` evidence must also pass on the
    /// batch's tested tree; `proposal`: only on the submitted tree.
    checks: Option<String>,
    /// The most changes in a batch, 1 to 32; default 8.
    batch_max: Option<u32>,
    /// How long a batch waits to fill, `0s` to `10m`; default `0s`.
    batch_wait: Option<String>,
    /// Path patterns whose changes land in a batch of their own.
    #[serde(default)]
    alone: Vec<String>,
    /// The git remote (a remote's name, never a URL) each landing is
    /// pushed to, fast-forward onto the branch of the destination's name.
    push: Option<String>,
    /// Queue a proposal the gate allows with no request (R3.45); default
    /// false.
    automatic: Option<bool>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.History")]
struct HistoryTable {
    /// `summary` (the default in the table): each landed change's own
    /// description, normalized, with `Reef-*` trailers replaced by the
    /// projection's; `keep`: as written.
    message: Option<String>,
    /// The trailer sets a summary appends: `change`, `landing`, `agents`,
    /// `signoffs`; default `change` and `landing`.
    trailers: Option<Vec<String>>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Conflicts")]
struct Conflicts {
    /// `land`, `approve` (default) or `ask`.
    tier: Option<String>,
    /// 1 to 20; default 3.
    attempts: Option<u32>,
    /// 0 to 32; default 1: how many unresolved conflicts a change may rest
    /// on through Reef (R3.30).
    ancestors: Option<u32>,
    #[serde(default)]
    rule: Vec<ConflictRule>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.ConflictRule")]
struct ConflictRule {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    except: Vec<String>,
    tier: Option<String>,
    attempts: Option<u32>,
    /// A CEL condition over `conflict` and `groups`.
    when: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "policy.file.Rule")]
struct Rule {
    name: String,
    when: Option<String>,
    /// A CEL expression over `change`, `evidence`, `provenance` and
    /// `groups` that must be true.
    expr: String,
    message: Option<String>,
}

/// The four members of `reef schema policy`, built in `generator`, whose
/// definitions the caller takes: `file`, `input`, `evaluation` and
/// `conflict_decision`.
pub fn members(generator: &mut schemars::SchemaGenerator) -> [(&'static str, schemars::Schema); 4] {
    [
        ("file", generator.subschema_for::<File>()),
        ("input", generator.subschema_for::<Input>()),
        ("evaluation", generator.subschema_for::<Evaluation>()),
        (
            "conflict_decision",
            generator.subschema_for::<ConflictDecision>(),
        ),
    ]
}

/// The policy file's schema.
pub fn file() -> serde_json::Value {
    schemars::schema_for!(File).to_value()
}

/// The input's schema.
pub fn input() -> serde_json::Value {
    schemars::schema_for!(Input).to_value()
}

/// The evaluation's schema.
pub fn evaluation() -> serde_json::Value {
    schemars::schema_for!(Evaluation).to_value()
}

/// A conflict decision's schema.
pub fn conflict_decision() -> serde_json::Value {
    schemars::schema_for!(ConflictDecision).to_value()
}
