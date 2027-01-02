//! What a policy sees about one change: the input the daemon builds, and
//! `reef policy check --input` reads back as JSON.
//!
//! CEL sees [`Input::change`], [`Input::evidence`],
//! [`Input::provenance`], [`Input::landing`] and [`Input::budget`] as the variables `change`,
//! `evidence`, `provenance`, `landing` and `budget`, and the policy's own groups as `groups`. Strings for
//! enumerations, integers (`int`, never `uint`) for counts and times in
//! milliseconds since the Unix epoch, and no `null`: an absent value is an
//! empty string, zero or an empty list.
//!
//! The shapes here are the one source the static check
//! ([`crate::check`]) and the JSON Schema ([`crate::schema`]) are derived
//! from, so neither can drift from what an expression is given.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One change, its evidence and its provenance, as the policy judges them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Input")]
pub struct Input {
    /// The change judged.
    pub change: Change,
    /// The evidence on `change.tree` whose signature verifies. The evaluator
    /// sorts it by witness time then id, fills each object's `self` and
    /// `attestors`, and keeps what the policy can use (see
    /// [`crate::EVIDENCE_TRUSTED_MAX`]).
    pub evidence: Vec<Evidence>,
    /// Every provenance record of the change (R3.04), by recorded time.
    pub provenance: Vec<Provenance>,
    /// Evidence on the tree left out before the evaluator saw it: objects
    /// whose signature does not verify. The evaluator adds the untrusted
    /// objects it drops over its cap.
    pub evidence_ignored: i64,
    /// Provenance records of the change the daemon did not read, past its
    /// cap: `builtin:input` blocks when there are any, since a rule over
    /// every record would not see them.
    pub provenance_ignored: i64,
    /// The change's own `reef-policy.toml`, when the change touches it:
    /// whether it is still present and what loading it reported.
    /// `builtin:policy-file` reads it; CEL does not.
    pub proposed_policy: ProposedPolicy,
    /// Where the change would land (R3.13): the destination and what
    /// rebasing onto it does. Empty outside a landing or its preview.
    pub landing: Landing,
    /// The batch the change lands in (R3.14): empty at the gate, in
    /// `EvaluatePolicy` and in simulation; set in a landing's evaluations.
    pub batch: Batch,
    /// The stack the change lands in (R3.24). `EvaluatePolicy` without
    /// `stack` reports a one-change stack in the input it returns;
    /// simulation leaves it empty, and the evaluator reads an empty stack
    /// as a stack of one.
    pub stack: Stack,
    /// What a landing's tested evaluation offers for `[[transfer]]` (R3.15):
    /// empty at the gate, in `EvaluatePolicy` and in simulation. CEL does
    /// not read it; the evaluator moves the evidence it offers into
    /// `evidence`.
    pub transfer: Transfer,
    /// The change's earlier versions (R3.48): filled where the change's own
    /// tree is judged (the gate, a batch's submitted evaluation, the
    /// automatic service, `EvaluatePolicy`), when the destination's policy
    /// has a `[[transfer]]` rule with `from = "earlier"`; empty elsewhere.
    /// CEL does not read it; the evaluator moves the evidence it offers into
    /// `evidence`.
    pub earlier: Vec<Earlier>,
    /// Trees related to the judged one whose checks may stand for the
    /// targets the diff between them cannot affect (R3.18): filled where the
    /// destination's policy has a `[[transfer]]` rule with
    /// `from = "unaffected"`; empty in simulation and at an older operation.
    /// CEL does not read it.
    pub cached: Vec<Cached>,
    /// The targets of each `[targets]` kind on the tree the evidence is
    /// about (R3.19), found by the daemon. CEL does not read it; the
    /// evaluator uses a set only when its kind and patterns are the
    /// policy's.
    pub targets: Vec<TargetSet>,
    /// What the landing service has spent on executor time for this change
    /// (R3.20): filled at the gate and by `EvaluatePolicy`; empty elsewhere,
    /// where builtin:budget does not apply.
    pub budget: Budget,
    /// The tree a `behavioral-diff` object must be against in this
    /// evaluation (R3.22): the change's single parent's, or in a batch's
    /// tested evaluation the destination head's; empty when there is none.
    /// CEL does not read it; the evaluator counts a behavioral diff only
    /// against it.
    pub behavior_base: String,
}

/// The stack the change lands in (R3.10, R3.24): its changes, bottom first,
/// the judged one among them. The daemon fills `changes`; the evaluator sets
/// `size`, `position` and each change's `position`, and replaces the judged
/// change's entry with one built from `change` and `provenance`. Empty
/// `changes` reads as a stack of one, the change.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Stack")]
pub struct Stack {
    /// How many changes: 1 for a change on the destination.
    pub size: i64,
    /// The judged change's place, from 1 at the bottom.
    pub position: i64,
    /// Each change, bottom first.
    pub changes: Vec<StackChange>,
}

/// One change of the stack, and who wrote it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.StackChange")]
pub struct StackChange {
    /// The change id, as hex.
    pub id: String,
    /// The commit judged.
    pub commit: String,
    /// Its tree.
    pub tree: String,
    /// Its place, from 1 at the bottom.
    pub position: i64,
    /// Whether its tree has a conflict.
    pub conflicted: bool,
    /// Its touched paths, sorted, at most [`crate::MAX_STACK_PATHS`].
    pub paths: Vec<String>,
    /// How many there are; more than `paths` holds when it was cut.
    pub paths_total: i64,
    /// Its provenance records read; 0: Reef did not record who wrote it.
    pub records: i64,
    /// The distinct workspace sessions of those records, sorted.
    pub sessions: Vec<String>,
    /// The distinct declared client sessions of those records, sorted.
    pub client_sessions: Vec<String>,
    /// The distinct agent labels of those records, sorted.
    pub agents: Vec<String>,
    /// The distinct declared models of those records, sorted.
    pub models: Vec<String>,
    /// The distinct key actors of those records, sorted.
    pub actors: Vec<String>,
}

impl StackChange {
    /// The entry for `change`, with the authors its `provenance` records
    /// name. `position` is left 0.
    pub fn of(change: &Change, provenance: &[Provenance]) -> StackChange {
        let mut paths = change.paths.clone();
        paths.sort();
        paths.dedup();
        let paths_total = i64::try_from(paths.len()).unwrap_or(i64::MAX);
        paths.truncate(crate::MAX_STACK_PATHS);
        let mut sessions = Vec::new();
        let mut client_sessions = Vec::new();
        let mut agents = Vec::new();
        let mut models = Vec::new();
        let mut actors = Vec::new();
        for record in provenance {
            push(&mut sessions, &record.session);
            push(&mut client_sessions, &record.client_session);
            push(&mut agents, &record.agent);
            push(&mut models, &record.model);
            push(&mut actors, &record.key.actor);
        }
        for values in [
            &mut sessions,
            &mut client_sessions,
            &mut agents,
            &mut models,
            &mut actors,
        ] {
            values.sort();
            values.dedup();
        }
        StackChange {
            id: change.id.clone(),
            commit: change.commit.clone(),
            tree: change.tree.clone(),
            position: 0,
            conflicted: change.conflicted,
            paths,
            paths_total,
            records: i64::try_from(provenance.len()).unwrap_or(i64::MAX),
            sessions,
            client_sessions,
            agents,
            models,
            actors,
        }
    }
}

/// Adds `value` to `values` unless it is empty.
fn push(values: &mut Vec<String>, value: &str) {
    if !value.is_empty() {
        values.push(value.to_owned());
    }
}

/// The batch a change lands in (R3.14, ADR 0067): its id, how many changes
/// it has, this change's position from 1, and the tested tree and the trial
/// commit carrying it (empty when the batch needed no executor run). Judged
/// at landing only; to land a change by itself, use `[landing] alone`
/// rather than a rule over `batch.size`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Batch")]
pub struct Batch {
    /// The batch id (`bat_…`); empty outside a landing.
    pub id: String,
    /// How many changes the batch has.
    pub size: i64,
    /// This change's position in it, from 1.
    pub position: i64,
    /// The tree whose evidence the change's `[[require]]` rules were judged
    /// on under `[landing] checks = "batch"`.
    pub tree: String,
    /// The trial commit carrying `tree`; empty when none was written.
    pub commit: String,
}

/// What a landing's tested evaluation offers for `[[transfer]]` (R3.15):
/// the change's submitted tree, the tested tree, the paths that differ
/// between them, and the evidence on the submitted tree. The daemon fills
/// it; the evaluator moves the offered evidence of a kind a rule names into
/// `evidence`, and decides which pairs it satisfies.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Transfer")]
pub struct Transfer {
    /// The submitted tree whose evidence is offered; must equal
    /// `change.tree`.
    pub tree: String,
    /// The tree it was compared with; must equal `batch.tree`.
    pub tested_tree: String,
    /// Paths whose entry differs between the two trees, among the change's
    /// own and those an `unchanged` pattern matches; sorted, at most
    /// [`crate::MAX_OVERLAP_PATHS`].
    pub changed: Vec<String>,
    /// How many such paths there are; more than `changed` holds when it was
    /// cut.
    pub changed_total: i64,
    /// The verified evidence on `tree`.
    pub evidence: Vec<Evidence>,
}

/// An earlier version of the change (R3.48): a commit Reef recorded for it
/// in its current proposal round, how it compares with the judged commit,
/// and its evidence of the kinds `from = "earlier"` rules name. The daemon
/// fills it; the evaluator decides which rules it satisfies, and moves the
/// evidence of an allowed version into `evidence`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Earlier")]
pub struct Earlier {
    /// An earlier commit Reef recorded for the change in this round.
    pub commit: String,
    /// Its tree; empty when it has no single tree or was not read.
    pub tree: String,
    /// Every recorded move from it to `change.commit` was an R3.11 carry.
    pub carried: bool,
    /// Both versions and their parents' trees were compared whole.
    pub complete: bool,
    /// Paths the change touches at either version whose entry before (in
    /// the version's parents' tree) or after (in its tree) differs; sorted,
    /// at most [`crate::MAX_OVERLAP_PATHS`].
    pub edited: Vec<String>,
    /// How many there are; more than `edited` holds when it was cut.
    pub edited_total: i64,
    /// Paths a `from = "earlier"` rule's `unchanged` matches whose entry
    /// differs between the two trees; sorted, at most
    /// [`crate::MAX_OVERLAP_PATHS`].
    pub moved: Vec<String>,
    /// How many there are; more than `moved` holds when it was cut.
    pub moved_total: i64,
    /// The verified evidence on `tree` of the kinds `from = "earlier"`
    /// rules name: every verdict that is not a pass, a sign-off kind's
    /// pass only when the add that first stored it linked it to this
    /// commit, and stored at or after the proposal that opened the round or the
    /// undo that reopened it after its last decline; any other pass only when
    /// the daemon stored it while this version was the change's proposed
    /// commit.
    pub evidence: Vec<Evidence>,
}

/// A tree related to the judged one (R3.18): how they differ, what the
/// symbol index found calling what changed, and its evidence of the kinds
/// `from = "unaffected"` rules name. The daemon fills it; the evaluator
/// decides which targets it may stand for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Cached")]
pub struct Cached {
    /// A commit with the tree.
    pub commit: String,
    /// The tree.
    pub tree: String,
    /// `parent`, `trial`, `member`, `version` or `destination`.
    pub relation: String,
    /// The two trees were compared whole.
    pub complete: bool,
    /// Paths whose entry differs between the two trees; sorted, at most
    /// [`crate::MAX_CACHED_PATHS`].
    pub changed: Vec<String>,
    /// How many there are.
    pub changed_total: i64,
    /// What the symbol index found.
    pub symbols: CachedSymbols,
    /// The verified evidence on `tree` of the kinds the rules name.
    pub evidence: Vec<Evidence>,
    /// Only a migration's record names this commit (ADR 0128 decision 16): its evidence is
    /// all `record_only`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
}

/// The symbol index's cross-check for one cached tree (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.CachedSymbols")]
pub struct CachedSymbols {
    /// `followed`, or why not: `not_indexed`, `disabled`, `too_many_files`,
    /// `capped`, `failed`. Empty reads as `not_indexed`.
    pub state: String,
    /// Files of the judged tree with a recorded call site of a definition
    /// the diff adds, removes, changes or moves; sorted by path then name,
    /// at most [`crate::MAX_CALLERS`].
    pub callers: Vec<Caller>,
}

/// One file calling a changed definition, by name (R3.18).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Caller")]
pub struct Caller {
    /// The calling file, on the judged tree.
    pub path: String,
    /// The name called.
    pub name: String,
    /// The file the changed definition is in.
    pub defined_in: String,
}

/// The targets of one `[targets]` kind on a tree (R3.19), as the daemon
/// read them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.TargetSet")]
pub struct TargetSet {
    /// The evidence kind.
    pub kind: String,
    /// The kind's patterns as the policy writes them, in file order.
    pub patterns: Vec<String>,
    /// The directories, sorted, unique, at most
    /// [`crate::MAX_TARGETS`].
    pub targets: Vec<String>,
    /// True when the tree has more, a directory no evidence target can
    /// name, more than 10,000 matching files, or the tree could not be
    /// read.
    pub cut: bool,
}

/// What the landing service has spent on executor time (R3.20, ADR 0103):
/// the change's own round, its agent and the repository, as the daemon
/// measures them at the gate.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Budget")]
pub struct Budget {
    /// Whether the daemon measured it: `reef policy eval`, and the gate and
    /// the automatic service when the policy has `[budgets]` or reads
    /// `budget`; false in a batch's evaluations, in simulation and by
    /// default.
    pub measured: bool,
    /// Executor time charged to this change's current round, in
    /// milliseconds.
    pub proposal_ms: i64,
    /// The agent it counts against: a label, `session:<id>`, or empty for
    /// a person's proposal.
    pub agent: String,
    /// Time charged to that agent in the last 24 hours, in milliseconds; 0
    /// when `agent` is empty.
    pub agent_ms: i64,
    /// Time charged in the repository in the last 24 hours, in
    /// milliseconds.
    pub repository_ms: i64,
}

/// What landing the change does (R3.13, ADR 0064): the destination it
/// lands onto, whether the change is rebased onto its head, and the paths
/// both the change and the destination touched since the change's parents.
/// A policy that trusts only fast-forward landings says `!landing.rebased`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Landing")]
pub struct Landing {
    /// The destination bookmark; empty when nothing was previewed.
    pub destination: String,
    /// Its head: the commit the change lands on.
    pub destination_commit: String,
    /// Whether the change is rebased onto `destination_commit`; false for
    /// a fast-forward, whose landed tree is the judged one.
    pub rebased: bool,
    /// Paths both the change and the destination changed since the
    /// change's parents, sorted, at most [`crate::MAX_OVERLAP_PATHS`].
    pub overlap: Vec<String>,
    /// How many there are; more than `overlap`'s length when it was cut.
    pub overlap_total: i64,
}

/// The change judged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Change")]
pub struct Change {
    /// The change id, as hex.
    pub id: String,
    /// The commit judged.
    pub commit: String,
    /// Its tree: the one evidence must be about.
    pub tree: String,
    /// Its parents' commit ids.
    pub parents: Vec<String>,
    /// Its full description.
    pub description: String,
    /// Its author.
    pub author: Author,
    /// Whether the change has no diff against its parents.
    pub empty: bool,
    /// Whether its tree has a conflict.
    pub conflicted: bool,
    /// Every touched path, sorted: a rename contributes its old and new
    /// path.
    pub paths: Vec<String>,
    /// Each touched file.
    pub files: Vec<File>,
    /// Lines added over `files`.
    pub lines_added: i64,
    /// Lines removed over `files`.
    pub lines_removed: i64,
    /// Its lifecycle state (R3.09): `draft`, `proposed`, `queued`,
    /// `landed`, `declined`, `withdrawn` or `superseded`; `queued` inside a
    /// landing (R3.13).
    pub state: String,
    /// The conflicts this change resolved (R3.28): its resolver
    /// assignments closed as resolved.
    pub resolutions: Vec<Resolution>,
}

/// One conflict a change resolved (R3.28): a resolver assignment of the
/// change closed because the change no longer carries the conflict.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Resolution")]
pub struct Resolution {
    /// The assignment, `asg_` and 16 hex digits.
    pub assignment: String,
    /// The conflict's tier when it was resolved: `land`, `approve` or `ask`.
    pub tier: String,
    /// Resolution attempts started.
    pub attempts: i64,
    /// The attempts allowed: the policy's cap plus what people granted.
    pub limit: i64,
    /// Whether landing it needs a person's sign-off (`builtin:resolution`):
    /// an `approve` or `ask` tier, or resolved past a block, by anyone but
    /// a person.
    pub approval: bool,
    /// The resolving session's actor: `human`, `agent`, or empty when Reef
    /// did not record the resolving commit.
    pub resolver_actor: String,
    /// The last conflicted commit, whose sides a reviewer reads.
    pub conflicted_commit: String,
    /// Its resolver escalated it (R3.29): landing needs a person's sign-off
    /// whatever the tier.
    pub escalated: bool,
}

/// A commit's author.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Author")]
pub struct Author {
    /// The name.
    pub name: String,
    /// The email address.
    pub email: String,
}

/// One touched file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.File")]
pub struct File {
    /// Its path after the change.
    pub path: String,
    /// Its path before, for a rename or a copy; empty otherwise.
    pub old_path: String,
    /// `added`, `modified`, `deleted`, `renamed` or `copied`.
    pub status: String,
    /// Whether either side is binary; a binary file counts no lines.
    pub binary: bool,
    /// Whether the diff was too large to count; such a file counts no
    /// lines.
    pub too_large: bool,
    /// Lines added.
    pub lines_added: i64,
    /// Lines removed.
    pub lines_removed: i64,
    /// The new side's size in bytes; 0 for a deletion.
    pub size: i64,
}

/// One evidence object on the change's tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Evidence")]
pub struct Evidence {
    /// The evidence id.
    pub id: String,
    /// The subject's digest key: `gitTree` for a git tree id, `reefTree`
    /// for a Reef BLAKE3 tree id (ADR 0128 decision 16).
    pub digest: String,
    /// What was checked: `test`, `build`, `lint`, `signoff`, ...
    pub kind: String,
    /// `pass`, `fail` or `error` (no verdict).
    pub result: String,
    /// The target covered; empty for the whole check.
    pub target: String,
    /// When the check started, as the attestor claims.
    pub started_at: i64,
    /// When it finished, as the attestor claims.
    pub finished_at: i64,
    /// When this daemon witnessed it: the one time a signer cannot claim.
    pub added_at: i64,
    /// The `reef-agent` of the caller that added it, unverified.
    pub added_by_agent: String,
    /// The artifacts it names.
    pub artifacts: Vec<Artifact>,
    /// The attestor's own data, unverified: whatever its producer wrote.
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub annotations: BTreeMap<String, serde_json::Value>,
    /// The signer's key and the identity bound to it at witness time.
    pub key: Key,
    /// Whether an executor job accepted it fresh (R3.05).
    pub fresh: bool,
    /// The job that accepted it, if any.
    pub job: String,
    /// Whether it came from the change itself: from a session or an agent
    /// that recorded one of the change's provenance records. Computed by the
    /// evaluator; a value in the input is replaced.
    #[serde(rename = "self")]
    pub from_self: bool,
    /// The names of the policy's attestor sets it satisfies. Computed by the
    /// evaluator; a value in the input is replaced.
    pub attestors: Vec<String>,
    /// The tree this object is about when the evaluator took it from
    /// another tree than the judged one: a landing's submitted tree (R3.15)
    /// or an earlier version's (R3.48); empty for an object on the judged
    /// tree. Computed by the evaluator; a value in the input is replaced.
    pub transferred_from: String,
    /// A `behavioral-diff` object's outcome changes (R3.22); zero for any
    /// other kind.
    pub behavior: Behavior,
    /// Only a migration's record says that this result is about the tree it is read for, not
    /// a checked pair (ADR 0128 decision 16). It may block and never satisfies, and a `pass`
    /// is never read this way. The evaluator judges such an input twice; CEL never sees the
    /// field.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
}

/// One artifact an evidence object names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Artifact")]
pub struct Artifact {
    /// Its name.
    pub name: String,
    /// Its SHA-256, as hex.
    pub sha256: String,
    /// Its media type.
    pub media_type: String,
    /// `stored`, `collected` or `absent` (R3.02).
    pub state: String,
    /// Its size in bytes, when stored.
    pub size: i64,
}

/// A behavioral diff's outcome changes (R3.22): the counts its signed
/// `behavior` holds, without the listed tests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Behavior")]
pub struct Behavior {
    /// The tree the outcomes are compared against.
    pub base_tree: String,
    /// The tests in the tree's report.
    pub tests: i64,
    /// The tests in the base tree's report.
    pub base_tests: i64,
    /// Tests that fail on the tree and did not on the base.
    pub newly_failing: i64,
    /// Tests that pass on the tree and did not on the base.
    pub newly_passing: i64,
    /// Tests skipped on the tree and not on the base.
    pub newly_skipped: i64,
    /// Tests absent from the base's report.
    pub added: i64,
    /// Tests absent from the tree's report.
    pub removed: i64,
    /// Tests in the same state on both.
    pub unchanged: i64,
}

/// A signer's key and its identity (R3.03's `KeyIdentity`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Key")]
pub struct Key {
    /// The key id.
    pub id: String,
    /// `unbound`, `bound`, `expired`, `revoked` or `invalid`, at witness
    /// time.
    pub status: String,
    /// The identity's name, from the certificate.
    pub identity: String,
    /// The identity's id (`idn_` and 16 hex).
    pub identity_id: String,
    /// `person` or `ci`.
    pub identity_kind: String,
    /// `human`, `agent` or `executor`.
    pub actor: String,
    /// The agent label the key was certified with.
    pub agent: String,
    /// The session the key was certified for.
    pub session: String,
    /// `none` or `user_verified`, as the certificate says. A
    /// `user_verified` key meets a `presence` requirement only when
    /// `passkey` is pinned at `passkey_origin` for its identity in the
    /// policy's `[passkeys]` ([`crate::Policy::presence`]).
    pub presence: String,
    /// The fingerprint of the passkey that verified the person (R3.43):
    /// the SHA-256 of its DER public key, as hex, from the certificate's
    /// presence evidence; empty without one.
    pub passkey: String,
    /// The web origin that touch ran at (#346), from the same evidence:
    /// `http://0123456789abcdef.reef.localhost:17333`. Empty without one.
    pub passkey_origin: String,
    /// `client` or `daemon`.
    pub custody: String,
    /// The certifying authority's key id: the daemon's, or for a keyless
    /// key the Fulcio CA's.
    pub authority: String,
    /// Who certified it: `reef-daemon`, or `sigstore` for a keyless key
    /// (R3.42).
    pub issuer_kind: String,
    /// A keyless key's OIDC issuer; empty otherwise.
    pub oidc_issuer: String,
    /// A keyless key's OIDC subject (an email or a URI); empty otherwise.
    pub oidc_subject: String,
}

/// One provenance record of the change (R3.04).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Provenance")]
pub struct Provenance {
    /// The record id.
    pub id: String,
    /// The commit it is about.
    pub commit: String,
    /// That commit's tree.
    pub tree: String,
    /// The workspace that recorded it.
    pub workspace: String,
    /// The workspace's provenance session.
    pub session: String,
    /// Its place in the session.
    pub sequence: i64,
    /// What recorded it: `snapshot` or `edit`.
    pub kind: String,
    /// The workspace's agent label.
    pub agent: String,
    /// When it was recorded.
    pub recorded_at: i64,
    /// The declared model.
    pub model: String,
    /// The declared harness.
    pub harness: String,
    /// The declared task reference.
    pub task: String,
    /// The declared instruction's SHA-256.
    pub instruction_sha256: String,
    /// The client's own session id.
    pub client_session: String,
    /// `valid` or `invalid`.
    pub signature: String,
    /// The key that signed it.
    pub key: Key,
    /// The commit that `commit`, a git id from before a migration, names by the migration's
    /// record alone; empty otherwise. As for `Evidence.record_only`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub recorded_commit: String,
    /// `recorded_commit` for `tree`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub recorded_tree: String,
}

/// The change's own `reef-policy.toml`, for `builtin:policy-file`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.ProposedPolicy")]
pub struct ProposedPolicy {
    /// Whether the change's tree has the file; false when the change does
    /// not touch it, or deletes it.
    pub present: bool,
    /// Its SHA-256, when present.
    pub sha256: String,
    /// What loading it reported; empty when it loads.
    pub diagnostics: Vec<crate::Diagnostic>,
}

/// What `[[conflicts.rule]]` sees about one conflict (R3.25 to R3.28 fill
/// it from conflict objects and may add fields).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.ConflictInput")]
pub struct ConflictInput {
    /// The conflicted change.
    pub change_id: String,
    /// The conflicted paths.
    pub paths: Vec<String>,
    /// Each side.
    pub sides: Vec<ConflictSide>,
}

/// One side of a conflict.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.ConflictSide")]
pub struct ConflictSide {
    /// The side's change.
    pub change_id: String,
    /// The identity that recorded it.
    pub identity: String,
    /// The agent that recorded it.
    pub agent: String,
    /// The recording session's actor (R3.28): `human` or `agent`; empty
    /// when the side's source is not verified.
    pub actor: String,
}

/// What `reef policy check --input` reads: an input to evaluate, or a
/// conflict to look a tier up for (an object whose only key is
/// `conflict`).
#[derive(Clone, Debug, PartialEq)]
pub enum Case {
    /// A change's input.
    Change(Box<Input>),
    /// A conflict.
    Conflict(ConflictInput),
}

impl Case {
    /// Reads a case from JSON.
    pub fn from_json(bytes: &[u8]) -> Result<Case, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Conflict {
            conflict: ConflictInput,
        }
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|error| format!("not JSON: {error}"))?;
        if value.get("conflict").is_some() {
            serde_json::from_value::<Conflict>(value)
                .map(|case| Case::Conflict(case.conflict))
                .map_err(|error| format!("not a conflict input: {error}"))
        } else {
            serde_json::from_value::<Input>(value)
                .map(|input| Case::Change(Box::new(input)))
                .map_err(|error| {
                    format!("not a policy input (`reef schema policy input`): {error}")
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(session: &str, client_session: &str, agent: &str, actor: &str) -> Provenance {
        Provenance {
            session: session.to_owned(),
            client_session: client_session.to_owned(),
            agent: agent.to_owned(),
            key: Key {
                actor: actor.to_owned(),
                ..Key::default()
            },
            ..Provenance::default()
        }
    }

    #[test]
    fn stack_change_of_collects_authors() {
        let change = Change {
            id: "c0ffee".to_owned(),
            paths: ["b.rs", "a.rs"].map(str::to_owned).to_vec(),
            ..Change::default()
        };
        let provenance = [
            record("ses_2", "client-1", "", "agent"),
            record("ses_1", "client-1", "me@host", "human"),
        ];
        let entry = StackChange::of(&change, &provenance);
        assert_eq!(entry.records, 2);
        assert_eq!(entry.sessions, ["ses_1", "ses_2"]);
        assert_eq!(entry.client_sessions, ["client-1"]);
        assert_eq!(entry.agents, ["me@host"]);
        assert_eq!(entry.actors, ["agent", "human"]);
        assert_eq!(entry.models, Vec::<String>::new());
        assert_eq!(entry.paths, ["a.rs", "b.rs"]);
        assert_eq!(entry.paths_total, 2);
        assert_eq!(entry.position, 0);

        let many = Change {
            paths: (0..10_001).map(|n| format!("p{n:05}")).collect(),
            ..Change::default()
        };
        let entry = StackChange::of(&many, &[]);
        assert_eq!(entry.paths.len(), crate::MAX_STACK_PATHS);
        assert_eq!(entry.paths_total, 10_001);
        assert_eq!(entry.records, 0);
        assert_eq!(entry.sessions, Vec::<String>::new());
    }
}
