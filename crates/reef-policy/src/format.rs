//! `reef-policy.toml`, format version 1: strict TOML whose tables declare
//! what a change needs, with CEL conditions, loaded into a [`Policy`].
//!
//! Loading parses the file, checks every reference between its tables,
//! compiles every pattern, and parses and statically checks every
//! expression ([`crate::check`]). Every problem it finds is a
//! [`Diagnostic`] with its line and column; a TOML syntax or schema error
//! stops at the first, since the parser cannot go on past it.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use toml::Spanned;

use crate::authorship::Authorship;
use crate::check::{self, Scope};
use crate::env::{self, Parsed};
use crate::glob::{PathFilter, Patterns};
use crate::origin::Origin;

/// The format version this crate reads.
pub const VERSION: u32 = 1;

/// The largest policy file, in bytes.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

/// The most `[[require]]`, `[[forbid]]`, `[[signoff]]`,
/// `[[independent_tests]]`, `[[conflicts.rule]]`, `[[priority.rule]]` and
/// `[[rule]]` entries a file may have together.
pub const MAX_ENTRIES: usize = 256;

/// The most groups a file may name.
pub const MAX_GROUPS: usize = 64;

/// The most members of one group.
pub const MAX_GROUP_MEMBERS: usize = 256;

/// The most attestor sets a file may name.
pub const MAX_ATTESTOR_SETS: usize = 64;

/// The most patterns, identities or other entries in one list.
pub const MAX_LIST: usize = 256;

/// The longest CEL expression, in bytes of source.
pub const MAX_EXPRESSION_BYTES: usize = 8 * 1024;

/// The most sign-offs a `count` may ask for.
pub const MAX_COUNT: i64 = 64;

/// The fewest and most conflict resolution attempts a policy may allow.
pub const ATTEMPTS: std::ops::RangeInclusive<i64> = 1..=20;

/// `[landing] batch_max`'s range (R3.14).
pub const BATCH_MAX: std::ops::RangeInclusive<i64> = 1..=32;

/// `[landing] batch_max`'s default.
pub const DEFAULT_BATCH_MAX: u32 = 8;

/// `[landing] batch_wait`'s longest value.
pub const MAX_BATCH_WAIT: std::time::Duration = std::time::Duration::from_mins(10);

/// What a `[[priority.rule]]`'s `add` may be, and the bounds a priority's
/// added amount is clamped to (R3.21).
pub const PRIORITY: std::ops::RangeInclusive<i64> = -1000..=1000;

/// What `[priority] human` adds when a person waits on a change (R3.21).
pub const DEFAULT_HUMAN_PRIORITY: i64 = 100;

/// Each `[budgets]` cap's range (R3.20).
pub const BUDGET_SPAN: std::ops::RangeInclusive<std::time::Duration> =
    std::time::Duration::from_mins(1)..=std::time::Duration::from_hours(1000);

/// The files whose changes `builtin:owners` covers: the policy itself and
/// R3.06's check declarations, since a change to either changes how a tree
/// is judged.
pub const POLICY_FILES: [&str; 2] = [crate::POLICY_PATH, "reef-checks.toml"];

/// Why `[[require]]`, `[targets]` and `[[transfer]]` refuse
/// [`crate::BUDGET_KIND`].
const BUDGET_NOT_A_CHECK: &str =
    "\"budget\" is a person's raise of a spending budget, not a check's evidence";

/// Why `[[signoff]]` and `[[independent_tests]]` refuse
/// [`crate::BUDGET_KIND`].
const BUDGET_NOT_A_SIGNOFF: &str =
    "\"budget\" is a person's raise of a spending budget, not a sign-off";

/// One problem with a policy file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "policy.Diagnostic")]
pub struct Diagnostic {
    /// The rule or table it is in (`tests`, `attestors.ci`, `limits`), or
    /// empty for the file.
    pub rule: String,
    /// The key it is about (`when`, `paths`), or empty.
    pub field: String,
    /// The line, from 1; 0 when not known.
    pub line: u32,
    /// The column, from 1, in characters; 0 when not known.
    pub column: u32,
    /// What is wrong.
    pub message: String,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: ", self.line, self.column)?;
        match (self.rule.is_empty(), self.field.is_empty()) {
            (false, false) => write!(f, "{}.{}: ", self.rule, self.field)?,
            (false, true) => write!(f, "{}: ", self.rule)?,
            (true, false) => write!(f, "{}: ", self.field)?,
            (true, true) => {}
        }
        f.write_str(&self.message)
    }
}

// ---------------------------------------------------------------------------
// The file as TOML.

type Text = Spanned<String>;
type List = Vec<Text>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[allow(dead_code)]
    version: i64,
    owners: Option<Spanned<RawOwners>>,
    #[serde(default)]
    groups: BTreeMap<String, Spanned<List>>,
    #[serde(default)]
    passkeys: BTreeMap<String, Spanned<Vec<Spanned<toml::Value>>>>,
    #[serde(default)]
    attestors: BTreeMap<String, Spanned<RawAttestor>>,
    #[serde(default)]
    require: Vec<Spanned<RawRequire>>,
    limits: Option<Spanned<RawLimits>>,
    #[serde(default)]
    forbid: Vec<Spanned<RawForbid>>,
    #[serde(default)]
    signoff: Vec<Spanned<RawSignoff>>,
    #[serde(default)]
    independent_tests: Vec<Spanned<RawIndependentTests>>,
    conflicts: Option<Spanned<RawConflicts>>,
    landing: Option<Spanned<RawLanding>>,
    history: Option<Spanned<RawHistory>>,
    #[serde(default)]
    rule: Vec<Spanned<RawRule>>,
    priority: Option<Spanned<RawPriority>>,
    #[serde(default)]
    transfer: Vec<Spanned<RawTransfer>>,
    #[serde(default)]
    targets: BTreeMap<String, Spanned<List>>,
    budgets: Option<Spanned<RawBudgets>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHistory {
    message: Option<Text>,
    trailers: Option<Spanned<List>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLanding {
    checks: Option<Text>,
    batch_max: Option<Spanned<i64>>,
    batch_wait: Option<Text>,
    #[serde(default)]
    alone: List,
    push: Option<Text>,
    automatic: Option<Spanned<toml::Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOwners {
    #[serde(default)]
    groups: List,
    #[serde(default)]
    identities: List,
    count: Option<Spanned<i64>>,
    presence: Option<Text>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAttestor {
    #[serde(default)]
    identities: List,
    #[serde(default)]
    groups: List,
    #[serde(default)]
    identity_kinds: List,
    actors: Option<Spanned<List>>,
    #[serde(default)]
    authorities: List,
    #[serde(default)]
    issuer_kinds: List,
    presence: Option<Text>,
    #[serde(rename = "self")]
    self_: Option<Text>,
    when: Option<Text>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequire {
    name: Text,
    #[serde(default)]
    paths: List,
    #[serde(default)]
    except: List,
    kinds: Spanned<List>,
    #[serde(default)]
    targets: List,
    attestors: Spanned<List>,
    when: Option<Text>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    max_files: Option<Spanned<i64>>,
    max_lines: Option<Spanned<i64>>,
    max_file_size: Option<Spanned<toml::Value>>,
    #[serde(default)]
    except: List,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawForbid {
    name: Text,
    paths: Spanned<List>,
    #[serde(default)]
    except: List,
    when: Option<Text>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSignoff {
    name: Text,
    #[serde(default)]
    paths: List,
    #[serde(default)]
    except: List,
    #[serde(default)]
    groups: List,
    #[serde(default)]
    identities: List,
    count: Option<Spanned<i64>>,
    presence: Option<Text>,
    kinds: Option<Spanned<List>>,
    when: Option<Text>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIndependentTests {
    name: Text,
    code: Option<List>,
    tests: Option<List>,
    #[serde(default)]
    except: List,
    by: Option<Text>,
    signoff: Option<Spanned<toml::Value>>,
    #[serde(default)]
    groups: List,
    #[serde(default)]
    identities: List,
    count: Option<Spanned<i64>>,
    presence: Option<Text>,
    kinds: Option<Spanned<List>>,
    when: Option<Text>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConflicts {
    tier: Option<Text>,
    attempts: Option<Spanned<i64>>,
    ancestors: Option<Spanned<i64>>,
    #[serde(default)]
    rule: Vec<Spanned<RawConflictRule>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConflictRule {
    #[serde(default)]
    paths: List,
    #[serde(default)]
    except: List,
    tier: Option<Text>,
    attempts: Option<Spanned<i64>>,
    when: Option<Text>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    name: Text,
    when: Option<Text>,
    expr: Text,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPriority {
    human: Option<Spanned<i64>>,
    #[serde(default)]
    rule: Vec<Spanned<RawPriorityRule>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPriorityRule {
    #[serde(default)]
    paths: List,
    #[serde(default)]
    except: List,
    when: Option<Text>,
    add: Spanned<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTransfer {
    name: Text,
    #[serde(default)]
    from: Option<Text>,
    kinds: Spanned<List>,
    #[serde(default)]
    unchanged: List,
    #[serde(default)]
    ignore: List,
    #[serde(default)]
    uses: BTreeMap<String, Spanned<List>>,
    mode: Option<Text>,
    when: Option<Text>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBudgets {
    proposal: Option<Text>,
    agent: Option<Text>,
    repository: Option<Text>,
    presence: Option<Text>,
}

#[derive(Deserialize)]
struct VersionOnly {
    version: Option<Spanned<toml::Value>>,
}

// ---------------------------------------------------------------------------
// The loaded policy.

/// A pinned passkey (R3.43, #346): its touches count only at `origin`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    /// The passkey's fingerprint: the SHA-256 of its DER public key, as hex.
    pub fingerprint: String,
    /// The web origin its touch must run at.
    pub origin: Origin,
}

impl Pin {
    /// The pin `value` writes.
    fn parse(value: &toml::Value) -> Result<Self, String> {
        const FORM: &str = "a pin names a fingerprint and an origin: { fingerprint = \"3c9e…\", origin = \"http://reef.localhost:17333\" }";
        let toml::Value::Table(table) = value else {
            return Err(FORM.to_owned());
        };
        if let Some(key) = table
            .keys()
            .find(|key| !matches!(key.as_str(), "fingerprint" | "origin"))
        {
            return Err(format!("unknown key {key:?}; {FORM}"));
        }
        let text = |key: &str| match table.get(key) {
            Some(toml::Value::String(text)) => Ok(text.as_str()),
            _ => Err(FORM.to_owned()),
        };
        let (fingerprint, origin) = (text("fingerprint")?, text("origin")?);
        if !is_hex64(fingerprint) {
            return Err(format!(
                "{fingerprint:?} is not a passkey fingerprint (64 lowercase hex digits: the SHA-256 of its public key)"
            ));
        }
        Ok(Self {
            fingerprint: fingerprint.to_owned(),
            origin: Origin::parse(origin)
                .map_err(|why| format!("{origin:?} is not a web origin: {why}"))?,
        })
    }
}

/// A loaded policy: every table checked, every pattern compiled and every
/// expression parsed and checked. Evaluate it with [`Policy::evaluate`].
#[derive(Debug)]
pub struct Policy {
    pub(crate) sha256: String,
    pub(crate) owners: Signoff,
    pub(crate) groups: BTreeMap<String, Vec<String>>,
    /// `[passkeys]`: each pinned identity, by name or id, and its pins.
    pub(crate) passkeys: BTreeMap<String, BTreeSet<Pin>>,
    pub(crate) attestors: BTreeMap<String, Attestor>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) conflicts: Conflicts,
    pub(crate) landing: LandingSettings,
    pub(crate) history: HistorySettings,
    pub(crate) priority: PrioritySettings,
    pub(crate) transfers: Vec<TransferRule>,
    pub(crate) targets: BTreeMap<String, TargetRule>,
    pub(crate) budgets: Option<Budgets>,
    pub(crate) reads_destination: bool,
    pub(crate) reads_budget: bool,
    pub(crate) warnings: Vec<Diagnostic>,
}

impl Policy {
    /// What loading found that does not stop the policy from loading, such
    /// as a `presence = "user_verified"` no pinned passkey can meet. Every
    /// evaluation reports them among its diagnostics.
    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    /// Whether any of its expressions reads the `landing` or `batch`
    /// input, which follow the destination's head: a decision under it can
    /// change when the destination moves (R3.45, ADR 0081).
    pub fn reads_destination(&self) -> bool {
        self.reads_destination
    }

    /// Whether `[passkeys]` pins a passkey (R3.43): without one, no key's
    /// presence counts as `user_verified` under this policy.
    pub fn pins_passkeys(&self) -> bool {
        !self.passkeys.is_empty()
    }

    /// The `[landing]` table, or its defaults (R3.14, ADR 0067).
    pub fn landing(&self) -> &LandingSettings {
        &self.landing
    }

    /// The `[history]` table, or its defaults (R3.16, ADR 0075).
    pub fn history(&self) -> &HistorySettings {
        &self.history
    }

    /// The names of the `[[independent_tests]]` entries, in file order
    /// (R3.23).
    pub fn independent_test_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::IndependentTests(independent) => Some(independent.name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The evidence kinds that count as a sign-off: `[owners]`' and every
    /// `[[signoff]]`'s. A stack's sign-offs reach the changes below them
    /// (R3.10, ADR 0078).
    pub fn signoff_kinds(&self) -> BTreeSet<&str> {
        signoff_kinds(&self.owners, &self.entries)
    }

    /// Whether the policy has `[[transfer]]` rules from a submitted tree
    /// (R3.15): without one, a landing offers nothing for transfer.
    pub fn has_transfers(&self) -> bool {
        self.rules_from(TransferFrom::Submitted).next().is_some()
    }

    /// Whether the policy has `[[transfer]]` rules with `from = "earlier"`
    /// (R3.48): without one, a judgment offers no earlier versions.
    pub fn has_earlier(&self) -> bool {
        self.rules_from(TransferFrom::Earlier).next().is_some()
    }

    /// Whether the policy has `[[transfer]]` rules with
    /// `from = "unaffected"` (R3.18): without one, a judgment offers no
    /// cached trees.
    pub fn has_unaffected(&self) -> bool {
        self.rules_from(TransferFrom::Unaffected).next().is_some()
    }

    /// The evidence kinds some `from = "unaffected"` rule names: what a
    /// judgment reads from each cached tree (R3.18).
    pub fn unaffected_kinds(&self) -> BTreeSet<&str> {
        self.rules_from(TransferFrom::Unaffected)
            .flat_map(|rule| rule.kinds.iter().map(String::as_str))
            .collect()
    }

    /// Whether some `from = "earlier"` rule has `unchanged` patterns: the
    /// daemon then compares the versions' whole trees.
    pub fn earlier_watches_any(&self) -> bool {
        self.rules_from(TransferFrom::Earlier)
            .any(|rule| !rule.unchanged.is_empty())
    }

    /// An earlier version's paths as the input carries them (R3.48):
    /// `edited` sorted and cut to [`crate::MAX_OVERLAP_PATHS`] with its
    /// total, and the paths of `differing` a `from = "earlier"` rule's
    /// `unchanged` matches, sorted and cut the same way, with their total.
    pub fn earlier_offer(
        &self,
        edited: impl IntoIterator<Item = String>,
        differing: impl IntoIterator<Item = String>,
    ) -> ((Vec<String>, i64), (Vec<String>, i64)) {
        let cut = |mut paths: Vec<String>| {
            let total = i64::try_from(paths.len()).unwrap_or(i64::MAX);
            paths.sort();
            paths.truncate(crate::MAX_OVERLAP_PATHS);
            (paths, total)
        };
        let moved = differing
            .into_iter()
            .filter(|path| {
                self.rules_from(TransferFrom::Earlier)
                    .any(|rule| rule.unchanged.matches(path))
            })
            .collect();
        (cut(edited.into_iter().collect()), cut(moved))
    }

    pub(crate) fn rules_from(&self, from: TransferFrom) -> impl Iterator<Item = &TransferRule> {
        self.transfers.iter().filter(move |rule| rule.from == from)
    }

    /// The `[budgets]` table, R3.20; `None` without one.
    pub fn budgets(&self) -> Option<&Budgets> {
        self.budgets.as_ref()
    }

    /// Whether an expression reads the `budget` input, R3.20: a decision
    /// under it can change as jobs run.
    pub fn reads_budget(&self) -> bool {
        self.reads_budget
    }

    /// Whether some `[[transfer]]` rule's `unchanged` matches `path`: a
    /// path whose change between the submitted and the tested tree the
    /// landing reports (R3.15).
    pub fn transfer_watches(&self, path: &str) -> bool {
        self.rules_from(TransferFrom::Submitted)
            .any(|rule| rule.unchanged.matches(path))
    }

    /// The paths among `differing` that a landing offers for `[[transfer]]`
    /// (R3.15): those `own` lists and those a rule's `unchanged` matches,
    /// sorted, with the total before [`crate::MAX_OVERLAP_PATHS`] cuts the
    /// list. Paths compare ASCII case-insensitively, as every policy path
    /// does.
    pub fn offered_changes(
        &self,
        own: &[String],
        differing: impl IntoIterator<Item = String>,
    ) -> (Vec<String>, i64) {
        let own: BTreeSet<String> = own.iter().map(|path| path.to_ascii_lowercase()).collect();
        let mut changed: Vec<String> = differing
            .into_iter()
            .filter(|path| own.contains(&path.to_ascii_lowercase()) || self.transfer_watches(path))
            .collect();
        let total = i64::try_from(changed.len()).unwrap_or(i64::MAX);
        changed.sort();
        changed.truncate(crate::MAX_OVERLAP_PATHS);
        (changed, total)
    }

    /// The kinds some `[[transfer]]` rule from a submitted tree names.
    pub(crate) fn transfer_kinds(&self) -> BTreeSet<&str> {
        self.rules_from(TransferFrom::Submitted)
            .flat_map(|rule| rule.kinds.iter().map(String::as_str))
            .collect()
    }

    /// Whether the policy has a `[targets]` table (R3.19): without one,
    /// the daemon reads no target sets.
    pub fn has_targets(&self) -> bool {
        !self.targets.is_empty()
    }

    /// Each `[targets]` kind and its patterns as written, by kind.
    pub fn target_patterns(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.targets
            .iter()
            .map(|(kind, rule)| (kind.as_str(), rule.patterns.as_slice()))
    }

    /// The `[targets]` kinds whose patterns match `path`, a file of a tree.
    pub fn target_kinds_of(&self, path: &str) -> Vec<&str> {
        self.targets
            .iter()
            .filter(|(_, rule)| rule.compiled.matches(path))
            .map(|(kind, _)| kind.as_str())
            .collect()
    }

    /// The directories, lowercased, below which a `[targets]` pattern can
    /// match, by the glob language's own reading of it
    /// (`glob::literal_prefix`); `[""]` (the root) when any pattern starts
    /// there. The daemon's walk reads nothing else.
    pub fn target_dirs(&self) -> Vec<String> {
        let dirs: BTreeSet<String> = self
            .targets
            .values()
            .flat_map(|rule| &rule.patterns)
            .map(|pattern| crate::glob::literal_prefix(pattern).to_ascii_lowercase())
            .collect();
        if dirs.contains("") {
            vec![String::new()]
        } else {
            dirs.into_iter().collect()
        }
    }
}

/// The evidence kinds that count as a sign-off under `owners` and
/// `entries` (R3.15): `[owners]`', every `[[signoff]]`'s and every
/// `[[independent_tests]]` sign-off's, plus `"signoff"` itself.
fn signoff_kinds<'a>(
    owners: &'a Signoff,
    entries: impl IntoIterator<Item = &'a Entry>,
) -> BTreeSet<&'a str> {
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Signoff(signoff) => Some(signoff),
            Entry::IndependentTests(independent) => independent.signoff.as_ref(),
            _ => None,
        })
        .chain(std::iter::once(owners))
        .flat_map(|signoff| signoff.kinds.iter().map(String::as_str))
        .chain(std::iter::once("signoff"))
        .collect()
}

/// The target a marker file names (R3.19): its directory, or `.` for a
/// file at the root.
pub fn target_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or(".", |(dir, _)| dir)
}

/// `[history] message`: how a landed change's description is written on
/// the destination (R3.16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Message {
    /// As the change has it: the commit lands as written. The default when
    /// the policy has no `[history]` table.
    #[default]
    Keep,
    /// The change's description normalized, the trailers the projection
    /// owns removed and its own appended. The default in a `[history]`
    /// table.
    Summary,
}

impl Message {
    /// Its text in the file.
    pub fn as_str(self) -> &'static str {
        match self {
            Message::Keep => "keep",
            Message::Summary => "summary",
        }
    }

    /// The value `text` names.
    pub fn parse(text: &str) -> Option<Message> {
        match text {
            "keep" => Some(Message::Keep),
            "summary" => Some(Message::Summary),
            _ => None,
        }
    }
}

/// A set of trailers `[history] trailers` names (R3.16), in the order the
/// projection writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrailerSet {
    /// `Reef-Change: <change id>`.
    Change,
    /// `Reef-Landing: lnd_…`, and `Reef-Batch: bat_…` for a batch that
    /// landed more than one change.
    Landing,
    /// `Reef-Agent: <name>` for each agent of the change's provenance.
    Agents,
    /// `Reviewed-by: <name> <<email>>` for each person whose sign-off
    /// counted.
    Signoffs,
}

impl TrailerSet {
    /// Every set, in the order they are written.
    pub const ALL: [TrailerSet; 4] = [
        TrailerSet::Change,
        TrailerSet::Landing,
        TrailerSet::Agents,
        TrailerSet::Signoffs,
    ];

    /// Its text in the file.
    pub fn as_str(self) -> &'static str {
        match self {
            TrailerSet::Change => "change",
            TrailerSet::Landing => "landing",
            TrailerSet::Agents => "agents",
            TrailerSet::Signoffs => "signoffs",
        }
    }

    /// The value `text` names.
    pub fn parse(text: &str) -> Option<TrailerSet> {
        TrailerSet::ALL.into_iter().find(|set| set.as_str() == text)
    }
}

/// `[history]`: how landed changes are written on the destination whose
/// tree has this policy (R3.16, ADR 0075).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistorySettings {
    /// How each landed change's description is written.
    pub message: Message,
    /// The trailer sets a summary appends, in the order written; empty
    /// under [`Message::Keep`].
    pub trailers: Vec<TrailerSet>,
}

impl HistorySettings {
    /// The trailers a `[history]` table writes when it names none.
    pub const DEFAULT_TRAILERS: [TrailerSet; 2] = [TrailerSet::Change, TrailerSet::Landing];

    /// Whether landed changes are summarized.
    pub fn summarized(&self) -> bool {
        self.message == Message::Summary
    }
}

/// Where a landing judges a change's `[[require]]` evidence (R3.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "policy.Checks")]
pub enum Checks {
    /// On the submitted tree at the gate, and again on the batch's tested
    /// tree at landing.
    #[default]
    Batch,
    /// On the submitted tree only (R3.13's landing).
    Proposal,
}

impl Checks {
    /// Its text in the file.
    pub fn as_str(self) -> &'static str {
        match self {
            Checks::Batch => "batch",
            Checks::Proposal => "proposal",
        }
    }

    /// The value `text` names.
    pub fn parse(text: &str) -> Option<Checks> {
        match text {
            "batch" => Some(Checks::Batch),
            "proposal" => Some(Checks::Proposal),
            _ => None,
        }
    }
}

/// `[landing]`: how the landing service batches and checks landings onto
/// the destination whose tree has this policy (R3.14, ADR 0067).
#[derive(Debug)]
pub struct LandingSettings {
    /// Where `[[require]]` evidence must hold.
    pub checks: Checks,
    /// The most changes in a batch.
    pub batch_max: u32,
    /// How long a batch waits for more changes after its oldest was queued.
    pub batch_wait: std::time::Duration,
    /// Paths whose changes land in a batch of their own.
    pub alone: Patterns,
    /// The git remote each landing's destination is pushed to, after the
    /// landing, onto the branch of the destination's own name (R3.17, ADR
    /// 0077); `None` when the destination does not push.
    pub push: Option<String>,
    /// Whether the landing service queues, with no request, a proposal
    /// onto this destination that the gate allows (R3.45, ADR 0081).
    pub automatic: bool,
}

impl Default for LandingSettings {
    fn default() -> Self {
        LandingSettings {
            checks: Checks::Batch,
            batch_max: DEFAULT_BATCH_MAX,
            batch_wait: std::time::Duration::ZERO,
            alone: Patterns::empty(),
            push: None,
            automatic: false,
        }
    }
}

/// One `[budgets]` cap (R3.20, ADR 0103): what a proposal's, an agent's or
/// the repository's spent executor time counts against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    /// One proposal, over its round.
    Proposal,
    /// One agent's proposals, over the window.
    Agent,
    /// The repository's proposals, over the window.
    Repository,
}

impl Cap {
    /// Every cap, in the order the rule and the queue name them.
    pub const ALL: [Cap; 3] = [Cap::Proposal, Cap::Agent, Cap::Repository];

    /// The cap as the policy's text and a status's `missing` name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Cap::Proposal => "proposal",
            Cap::Agent => "agent",
            Cap::Repository => "repository",
        }
    }
}

/// `[budgets]` (R3.20, ADR 0103): the executor time the landing service may
/// ask for, per proposal and per agent and repository over the last 24
/// hours, and what a person's raise needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    /// One proposal, over its round: every revision, and its share of each
    /// batch that tested it. `None` sets no cap.
    pub proposal: Option<std::time::Duration>,
    /// One agent's proposals, over the last 24 hours. `None` sets no cap.
    pub agent: Option<std::time::Duration>,
    /// The repository's proposals, over the last 24 hours. `None` sets no
    /// cap.
    pub repository: Option<std::time::Duration>,
    /// What a person's raise (evidence of kind `budget`) needs; `none` by
    /// default.
    pub presence: Presence,
}

impl Budgets {
    /// The caps `budget` has reached, in [`Cap::ALL`]'s order (R3.20). An
    /// empty `budget.agent` reaches no agent cap: a person's proposal has
    /// none. A budget the daemon did not measure reaches none.
    pub fn spent(&self, budget: &crate::input::Budget) -> Vec<Cap> {
        if !budget.measured {
            return Vec::new();
        }
        let reached = |used: i64, cap: Option<std::time::Duration>| {
            cap.is_some_and(|cap| used >= i64::try_from(cap.as_millis()).unwrap_or(i64::MAX))
        };
        let mut spent = Vec::new();
        if reached(budget.proposal_ms, self.proposal) {
            spent.push(Cap::Proposal);
        }
        if !budget.agent.is_empty() && reached(budget.agent_ms, self.agent) {
            spent.push(Cap::Agent);
        }
        if reached(budget.repository_ms, self.repository) {
            spent.push(Cap::Repository);
        }
        spent
    }
}

/// `[priority]` (R3.21): what a destination adds to a landing's place in
/// the queue.
#[derive(Debug)]
pub(crate) struct PrioritySettings {
    /// `[priority] human`: what a person's wait adds (100 by default).
    pub(crate) human: i64,
    /// Every `[[priority.rule]]`, in the order they may add.
    pub(crate) rules: Vec<PriorityRule>,
}

impl Default for PrioritySettings {
    fn default() -> Self {
        Self {
            human: DEFAULT_HUMAN_PRIORITY,
            rules: Vec::new(),
        }
    }
}

/// A `[[priority.rule]]`: what it covers, when it applies, and how much it
/// adds.
#[derive(Debug)]
pub(crate) struct PriorityRule {
    pub(crate) filter: PathFilter,
    pub(crate) when: Option<Expression>,
    pub(crate) add: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransferFrom {
    Submitted,
    Earlier,
    Unaffected,
}

/// A `[[transfer]]` rule: kinds whose verdict on a change's submitted tree
/// may stand on its batch's tested tree (R3.15), whose verdict or sign-off
/// on an earlier version of the change may stand on its current one
/// (R3.48), or whose verdict on a related tree may stand for each target
/// the diff between the trees cannot affect (R3.18); the paths whose change
/// stops it, its targets' declared dependencies, and when it applies.
#[derive(Debug)]
pub(crate) struct TransferRule {
    pub(crate) name: String,
    pub(crate) from: TransferFrom,
    pub(crate) kinds: Vec<String>,
    pub(crate) unchanged: Patterns,
    pub(crate) ignore: Patterns,
    /// `[transfer.uses]` (R3.18): target pattern to the target patterns it
    /// depends on.
    pub(crate) uses: Vec<(Patterns, Patterns)>,
    /// `mode = "report"` (R3.18): compute and report the selection, never
    /// reuse a pair.
    pub(crate) report: bool,
    pub(crate) when: Option<Expression>,
}

/// One `[targets]` entry (R3.19): the marker-file patterns that name a
/// kind's targets, as written, and compiled.
#[derive(Debug)]
pub(crate) struct TargetRule {
    pub(crate) patterns: Vec<String>,
    pub(crate) compiled: Patterns,
}

/// Whether `name` can be `[landing] push`: a git remote's name, never a
/// URL (R3.17). The same rule as the push path's (#258): a letter or
/// digit, then up to 99 of letters, digits, `.`, `_` and `-`, and not
/// `git`, which jj reserves.
pub fn valid_remote_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= 100
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && name != "git"
}

impl LandingSettings {
    /// Whether a change touching `paths` lands in a batch of its own: it
    /// touches a policy file ([`POLICY_FILES`]) or an `alone` path.
    pub fn alone<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> bool {
        paths.into_iter().any(|path| {
            POLICY_FILES
                .iter()
                .any(|file| path.eq_ignore_ascii_case(file))
                || (!self.alone.is_empty() && self.alone.matches(path))
        })
    }
}

/// `text` as a duration: digits then `ms`, `s`, `m` or `h`.
fn parse_duration(text: &str) -> Option<std::time::Duration> {
    let text = text.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    if digits == 0 {
        return None;
    }
    let value: u64 = text[..digits].parse().ok()?;
    match &text[digits..] {
        "ms" => Some(std::time::Duration::from_millis(value)),
        "s" => Some(std::time::Duration::from_secs(value)),
        "m" => value.checked_mul(60).map(std::time::Duration::from_secs),
        "h" => value.checked_mul(3600).map(std::time::Duration::from_secs),
        _ => None,
    }
}

/// One rule of the file, in file order.
#[derive(Debug)]
pub(crate) enum Entry {
    Require(Require),
    Limits(Limits),
    Forbid(Forbid),
    Signoff(Signoff),
    IndependentTests(Box<IndependentTests>),
    Rule(Rule),
}

impl Entry {
    pub(crate) fn name(&self) -> &str {
        match self {
            Entry::Require(require) => &require.name,
            Entry::Limits(_) => "limits",
            Entry::Forbid(forbid) => &forbid.name,
            Entry::Signoff(signoff) => &signoff.name,
            Entry::IndependentTests(independent) => &independent.name,
            Entry::Rule(rule) => &rule.name,
        }
    }
}

/// An expression with what it sees.
#[derive(Debug)]
pub(crate) struct Expression {
    pub(crate) source: String,
    pub(crate) parsed: Parsed,
    pub(crate) scope: Scope,
}

/// A key's presence, or the least a requirement accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Presence {
    /// Nothing verified a person: every key has at least this.
    None,
    /// A person verified on a passkey the policy pins (R3.43).
    UserVerified,
}

impl Presence {
    /// Its name in the policy file and the input: `none` or
    /// `user_verified`.
    pub fn as_str(self) -> &'static str {
        match self {
            Presence::None => "none",
            Presence::UserVerified => "user_verified",
        }
    }

    /// A key's presence; an unknown one is below every requirement.
    pub(crate) fn of_key(text: &str) -> Option<Presence> {
        match text {
            "none" | "" => Some(Presence::None),
            "user_verified" => Some(Presence::UserVerified),
            _ => None,
        }
    }
}

/// An `[attestors.<name>]` set.
#[derive(Debug)]
pub(crate) struct Attestor {
    pub(crate) members: Members,
    pub(crate) identity_kinds: Vec<String>,
    pub(crate) actors: Vec<String>,
    pub(crate) authorities: Vec<String>,
    pub(crate) issuer_kinds: Vec<String>,
    pub(crate) presence: Presence,
    pub(crate) allow_self: bool,
    pub(crate) when: Option<Expression>,
}

/// Identities, directly and through groups, resolved at load.
#[derive(Debug, Default)]
pub(crate) struct Members {
    /// Every person: `builtin:resolution`'s approvers.
    pub(crate) anyone: bool,
    pub(crate) groups: Vec<String>,
    pub(crate) identities: Vec<String>,
    pub(crate) ids: BTreeSet<String>,
    pub(crate) names: BTreeSet<String>,
}

impl Members {
    /// Whether a key's identity, by id or by name, is a member.
    pub(crate) fn contains(&self, id: &str, name: &str) -> bool {
        self.anyone
            || (!id.is_empty() && self.ids.contains(id))
            || (!name.is_empty() && self.names.contains(name))
    }

    /// Whether the identity `entry` names (an id or a name) could be a
    /// member: listed in the same form, or listed in the other, which only
    /// the daemon can map.
    fn could_include(&self, entry: &str) -> bool {
        self.anyone
            || if is_identity_id(entry) {
                self.ids.contains(entry) || !self.names.is_empty()
            } else {
                self.names.contains(entry) || !self.ids.is_empty()
            }
    }
}

/// A `[[require]]` entry.
#[derive(Debug)]
pub(crate) struct Require {
    pub(crate) name: String,
    pub(crate) filter: PathFilter,
    pub(crate) kinds: Vec<String>,
    pub(crate) targets: Vec<String>,
    pub(crate) attestors: Vec<String>,
    pub(crate) when: Option<Expression>,
    pub(crate) message: String,
}

/// `[limits]`.
#[derive(Debug)]
pub(crate) struct Limits {
    pub(crate) max_files: Option<i64>,
    pub(crate) max_lines: Option<i64>,
    pub(crate) max_file_size: Option<i64>,
    pub(crate) except: Patterns,
}

/// A `[[forbid]]` entry.
#[derive(Debug)]
pub(crate) struct Forbid {
    pub(crate) name: String,
    pub(crate) filter: PathFilter,
    pub(crate) when: Option<Expression>,
    pub(crate) message: String,
}

/// A `[[signoff]]` entry, or `[owners]` as `builtin:owners`.
#[derive(Debug)]
pub(crate) struct Signoff {
    pub(crate) name: String,
    pub(crate) filter: PathFilter,
    pub(crate) members: Members,
    pub(crate) count: i64,
    pub(crate) presence: Presence,
    pub(crate) kinds: Vec<String>,
    pub(crate) when: Option<Expression>,
    pub(crate) message: String,
}

/// An `[[independent_tests]]` entry (R3.24): for its `code` and `tests`
/// paths, code and tests in one stack must come from changes with no author
/// in common, unless a person signs off.
#[derive(Debug)]
pub(crate) struct IndependentTests {
    pub(crate) name: String,
    pub(crate) code: Patterns,
    pub(crate) tests: Patterns,
    pub(crate) except: Patterns,
    pub(crate) by: Authorship,
    /// The sign-off that satisfies it; `None` for `signoff = false`.
    pub(crate) signoff: Option<Signoff>,
    pub(crate) when: Option<Expression>,
    pub(crate) message: String,
}

/// A `[[rule]]` entry.
#[derive(Debug)]
pub(crate) struct Rule {
    pub(crate) name: String,
    pub(crate) when: Option<Expression>,
    pub(crate) expr: Expression,
    pub(crate) message: String,
}

/// A conflict resolution tier (R3.28 applies it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "policy.Tier")]
pub enum Tier {
    /// Resolve and land.
    Land,
    /// Resolve and require approval.
    Approve,
    /// Ask before attempting.
    Ask,
}

/// The tier a policy without `[conflicts]`, or without a policy file,
/// gives every conflict.
pub const DEFAULT_TIER: Tier = Tier::Approve;
/// The attempts a policy without `[conflicts]`, or without a policy file,
/// gives every conflict.
pub const DEFAULT_ATTEMPTS: i64 = 3;

impl Tier {
    /// Its name in the policy file: `land`, `approve` or `ask`.
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Land => "land",
            Tier::Approve => "approve",
            Tier::Ask => "ask",
        }
    }

    /// The tier `text` names.
    pub fn parse(text: &str) -> Option<Tier> {
        match text {
            "land" => Some(Tier::Land),
            "approve" => Some(Tier::Approve),
            "ask" => Some(Tier::Ask),
            _ => None,
        }
    }
}

/// `[conflicts]`.
#[derive(Debug)]
pub(crate) struct Conflicts {
    pub(crate) tier: Tier,
    pub(crate) attempts: i64,
    pub(crate) ancestors: u32,
    pub(crate) rules: Vec<ConflictRule>,
}

/// A `[[conflicts.rule]]` entry.
#[derive(Debug)]
pub(crate) struct ConflictRule {
    pub(crate) filter: PathFilter,
    pub(crate) tier: Option<Tier>,
    pub(crate) attempts: Option<i64>,
    pub(crate) when: Option<Expression>,
}

// ---------------------------------------------------------------------------
// Loading.

/// Positions in the file being loaded.
struct Source<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> Source<'a> {
    fn new(text: &'a str) -> Source<'a> {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Source { text, line_starts }
    }

    /// The 1-based line and character column of byte `offset`.
    fn position(&self, offset: usize) -> (u32, u32) {
        let offset = offset.min(self.text.len());
        let line = self.line_starts.partition_point(|start| *start <= offset);
        let start = self.line_starts[line - 1];
        let column = self
            .text
            .get(start..offset)
            .map_or(0, |prefix| prefix.chars().count());
        (
            u32::try_from(line).unwrap_or(u32::MAX),
            u32::try_from(column + 1).unwrap_or(u32::MAX),
        )
    }

    /// Where byte `offset` of a string value's contents is in the file,
    /// given the value's span (its quotes included).
    fn in_string(&self, span: &Range<usize>, offset: usize) -> usize {
        let Some(raw) = self.text.get(span.clone()) else {
            return span.start;
        };
        let (open, literal) = if raw.starts_with("'''") {
            (3, true)
        } else if raw.starts_with("\"\"\"") {
            (3, false)
        } else if raw.starts_with('\'') {
            (1, true)
        } else if raw.starts_with('"') {
            (1, false)
        } else {
            return span.start;
        };
        let mut start = open;
        // A newline right after a multi-line string's opening is trimmed.
        if open == 3 {
            if raw[start..].starts_with("\r\n") {
                start += 2;
            } else if raw[start..].starts_with('\n') {
                start += 1;
            }
        }
        if literal {
            return span.start + start + offset;
        }
        // A basic string: map the decoded offset through its escapes.
        let body = &raw[start..];
        let mut decoded = 0usize;
        let mut chars = body.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            if decoded >= offset {
                return span.start + start + at;
            }
            if c != '\\' {
                decoded += c.len_utf8();
                continue;
            }
            match chars.next() {
                Some((_, 'u')) => {
                    let hex: String = (0..4)
                        .filter_map(|_| chars.next().map(|(_, c)| c))
                        .collect();
                    decoded += u32::from_str_radix(&hex, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map_or(1, char::len_utf8);
                }
                Some((_, 'U')) => {
                    let hex: String = (0..8)
                        .filter_map(|_| chars.next().map(|(_, c)| c))
                        .collect();
                    decoded += u32::from_str_radix(&hex, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map_or(1, char::len_utf8);
                }
                Some((_, c)) if c.is_whitespace() => {
                    // A line-ending backslash: the whitespace that follows is
                    // dropped.
                    while chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
                        chars.next();
                    }
                }
                Some(_) => decoded += 1,
                None => {}
            }
        }
        span.start + start + body.len().min(offset)
    }
}

struct Loader<'a> {
    source: Source<'a>,
    diagnostics: Vec<Diagnostic>,
    warnings: Vec<Diagnostic>,
    entries: usize,
    /// Whether an expression reads `landing` or `batch` (R3.45).
    reads_destination: bool,
    /// Whether an expression reads `budget` (R3.20).
    reads_budget: bool,
    /// Whether a requirement asks for `presence = "user_verified"` (R3.43).
    asks_verified: bool,
}

impl Loader<'_> {
    fn diagnostic(&self, rule: &str, field: &str, offset: usize, message: String) -> Diagnostic {
        let (line, column) = self.source.position(offset);
        Diagnostic {
            rule: rule.to_owned(),
            field: field.to_owned(),
            line,
            column,
            message,
        }
    }

    fn at(&mut self, rule: &str, field: &str, offset: usize, message: impl Into<String>) {
        let diagnostic = self.diagnostic(rule, field, offset, message.into());
        self.diagnostics.push(diagnostic);
    }

    fn list<'b>(&mut self, rule: &str, field: &str, list: &'b [Text]) -> Vec<&'b str> {
        self.at_most_max_list(rule, field, list);
        list.iter().map(|item| item.get_ref().as_str()).collect()
    }

    fn at_most_max_list<T>(&mut self, rule: &str, field: &str, list: &[Spanned<T>]) {
        if list.len() > MAX_LIST {
            let at = list.get(MAX_LIST).map_or(0, |item| item.span().start);
            self.at(
                rule,
                field,
                at,
                format!("{} entries; a list has at most {MAX_LIST}", list.len()),
            );
        }
    }

    fn patterns(&mut self, rule: &str, field: &str, list: &[Text]) -> Patterns {
        self.list(rule, field, list);
        let mut ok = Vec::new();
        for item in list {
            match crate::glob::compile(item.get_ref()) {
                Ok(_) => ok.push(item.get_ref().as_str()),
                Err(error) => {
                    self.at(
                        rule,
                        field,
                        item.span().start,
                        format!("pattern {:?}: {error}", item.get_ref()),
                    );
                }
            }
        }
        Patterns::new(ok).unwrap_or_else(|_| Patterns::empty())
    }

    /// `[transfer.uses]` (R3.18): each key a target pattern, each value the
    /// target patterns it depends on.
    fn uses(
        &mut self,
        rule: &str,
        at: usize,
        uses: &BTreeMap<String, Spanned<List>>,
    ) -> Vec<(Patterns, Patterns)> {
        if uses.len() > crate::MAX_USES {
            self.at(
                rule,
                "uses",
                at,
                format!(
                    "{} keys; [transfer.uses] has at most {}",
                    uses.len(),
                    crate::MAX_USES
                ),
            );
        }
        let patterns = uses.len()
            + uses
                .values()
                .map(|list| list.get_ref().len())
                .sum::<usize>();
        if patterns > crate::MAX_USES_PATTERNS {
            self.at(
                rule,
                "uses",
                at,
                format!(
                    "{patterns} patterns; [transfer.uses] has at most {}",
                    crate::MAX_USES_PATTERNS
                ),
            );
        }
        let mut compiled = Vec::new();
        for (key, values) in uses {
            let key_ok = match crate::glob::compile(key) {
                Ok(_) => true,
                Err(error) => {
                    self.at(rule, "uses", at, format!("target pattern {key:?}: {error}"));
                    false
                }
            };
            let values = self.patterns(rule, "uses", values.get_ref());
            if key_ok {
                let key = Patterns::new([key.as_str()]).unwrap_or_else(|_| Patterns::empty());
                compiled.push((key, values));
            }
        }
        compiled
    }

    fn filter(&mut self, rule: &str, paths: &[Text], except: &[Text]) -> PathFilter {
        PathFilter {
            paths: self.patterns(rule, "paths", paths),
            except: self.patterns(rule, "except", except),
        }
    }

    fn name(&mut self, name: &Text, first: &BTreeMap<String, usize>) -> String {
        let text = name.get_ref();
        if !is_rule_name(text) {
            self.at(
                text,
                "name",
                name.span().start,
                format!("{text:?} is not a rule name: [a-z0-9][a-z0-9_-]{{0,63}}"),
            );
        } else if text == "limits" {
            self.at(
                text,
                "name",
                name.span().start,
                "`limits` is the name of the [limits] table's rule",
            );
        } else if first.get(text).is_some_and(|at| *at != name.span().start) {
            self.at(
                text,
                "name",
                name.span().start,
                format!("a second rule named {text:?}; names are unique in the file"),
            );
        }
        text.clone()
    }

    fn entry(&mut self, rule: &str, at: usize) {
        self.entries += 1;
        if self.entries == MAX_ENTRIES + 1 {
            self.at(
                rule,
                "",
                at,
                format!("more than {MAX_ENTRIES} entries across [[require]], [[forbid]], [[signoff]], [[independent_tests]], [[conflicts.rule]], [[priority.rule]], [[transfer]] and [[rule]]"),
            );
        }
    }

    fn expression(
        &mut self,
        rule: &str,
        field: &str,
        text: &Text,
        scope: Scope,
    ) -> Option<Expression> {
        let source = text.get_ref();
        let span = text.span();
        if source.len() > MAX_EXPRESSION_BYTES {
            self.at(
                rule,
                field,
                span.start,
                format!(
                    "{} bytes; an expression is at most {MAX_EXPRESSION_BYTES}",
                    source.len()
                ),
            );
            return None;
        }
        let parsed = match env::parse(source) {
            Ok(parsed) => parsed,
            Err(errors) => {
                for (offset, message) in errors {
                    let at = self.source.in_string(&span, offset);
                    self.at(rule, field, at, message);
                }
                return None;
            }
        };
        let mut parsed = parsed;
        let checked = check::check(&parsed.ast, scope);
        self.reads_destination |= checked
            .reads
            .iter()
            .any(|name| matches!(*name, "landing" | "batch"));
        self.reads_budget |= checked.reads.iter().any(|name| *name == "budget");
        if checked.problems.is_empty() {
            env::rewrite_matches(&mut parsed.ast);
            Some(Expression {
                source: source.clone(),
                parsed,
                scope,
            })
        } else {
            for problem in checked.problems {
                let at = self.source.in_string(&span, parsed.offset(problem.node));
                self.at(rule, field, at, problem.message);
            }
            None
        }
    }

    /// An optional `when`; an empty one is none.
    fn when(
        &mut self,
        rule: &str,
        when: Option<&Text>,
        scope: Scope,
    ) -> (Option<Expression>, bool) {
        match when {
            Some(text) if !text.get_ref().trim().is_empty() => {
                let expression = self.expression(rule, "when", text, scope);
                let failed = expression.is_none();
                (expression, failed)
            }
            _ => (None, false),
        }
    }

    /// A requirement's least presence, with a warning when it asks for
    /// `user_verified` and `[passkeys]` pins no identity among `members`.
    fn presence(
        &mut self,
        rule: &str,
        presence: Option<&Text>,
        members: &Members,
        passkeys: &BTreeMap<String, BTreeSet<Pin>>,
    ) -> Presence {
        match presence.map(|p| (p.get_ref().as_str(), p.span().start)) {
            None | Some(("none", _)) => Presence::None,
            Some(("user_verified", at)) => {
                self.asks_verified = true;
                if !passkeys.keys().any(|who| members.could_include(who)) {
                    let who: Vec<&str> = members
                        .names
                        .iter()
                        .chain(&members.ids)
                        .map(String::as_str)
                        .collect();
                    let who = match who.len() {
                        n if n > 5 => format!("{} and {} more", who[..5].join(", "), n - 5),
                        _ => who.join(", "),
                    };
                    let warning = self.diagnostic(
                        rule,
                        "presence",
                        at,
                        format!("no passkey pinned for {who}: no key of theirs will meet presence user_verified; pin one in [passkeys]"),
                    );
                    self.warnings.push(warning);
                }
                Presence::UserVerified
            }
            Some((other, at)) => {
                self.at(
                    rule,
                    "presence",
                    at,
                    format!("{other:?} is not a presence: none or user_verified"),
                );
                Presence::None
            }
        }
    }

    fn count(&mut self, rule: &str, count: Option<&Spanned<i64>>) -> i64 {
        match count {
            None => 1,
            Some(count) if (1..=MAX_COUNT).contains(count.get_ref()) => *count.get_ref(),
            Some(count) => {
                self.at(
                    rule,
                    "count",
                    count.span().start,
                    format!("{} is not a count from 1 to {MAX_COUNT}", count.get_ref()),
                );
                1
            }
        }
    }

    fn members(
        &mut self,
        rule: &str,
        groups: &[Text],
        identities: &[Text],
        defined: &BTreeMap<String, Vec<String>>,
        at: usize,
    ) -> Members {
        self.list(rule, "groups", groups);
        self.list(rule, "identities", identities);
        let mut members = Members::default();
        if groups.is_empty() && identities.is_empty() {
            self.at(
                rule,
                "",
                at,
                "names no identities and no groups; at least one is needed",
            );
        }
        for group in groups {
            match defined.get(group.get_ref()) {
                Some(entries) => {
                    members.groups.push(group.get_ref().clone());
                    for entry in entries {
                        add_member(&mut members, entry);
                    }
                }
                None => self.at(
                    rule,
                    "groups",
                    group.span().start,
                    format!("no group named {:?} in [groups]", group.get_ref()),
                ),
            }
        }
        for identity in identities {
            if is_identity_id(identity.get_ref()) || is_identity_name(identity.get_ref()) {
                members.identities.push(identity.get_ref().clone());
                add_member(&mut members, identity.get_ref());
            } else {
                self.at(
                    rule,
                    "identities",
                    identity.span().start,
                    format!("{:?} is neither an identity name nor an identity id (idn_ and 16 hex digits)", identity.get_ref()),
                );
            }
        }
        members
    }

    fn vocabulary(
        &mut self,
        rule: &str,
        field: &str,
        list: &[Text],
        allowed: &[&str],
    ) -> Vec<String> {
        let mut out = Vec::new();
        for item in list {
            if allowed.contains(&item.get_ref().as_str()) {
                out.push(item.get_ref().clone());
            } else {
                self.at(
                    rule,
                    field,
                    item.span().start,
                    format!("{:?} is not one of {}", item.get_ref(), allowed.join(", ")),
                );
            }
        }
        out
    }

    fn kinds(&mut self, rule: &str, field: &str, list: &[Text], at: usize) -> Vec<String> {
        self.list(rule, field, list);
        if list.is_empty() {
            self.at(rule, field, at, "is empty; name at least one evidence kind");
        }
        let mut out = Vec::new();
        for kind in list {
            if is_kind(kind.get_ref()) {
                out.push(kind.get_ref().clone());
            } else {
                self.at(
                    rule,
                    field,
                    kind.span().start,
                    format!(
                        "{:?} is not an evidence kind: [a-z][a-z0-9_.-]{{0,63}}",
                        kind.get_ref()
                    ),
                );
            }
        }
        out
    }

    /// The `kinds` a sign-off table counts, `["signoff"]` when it names none.
    fn signoff_table_kinds(&mut self, rule: &str, kinds: Option<&Spanned<List>>) -> Vec<String> {
        let Some(kinds) = kinds else {
            return vec!["signoff".to_owned()];
        };
        for kind in kinds.get_ref() {
            if kind.get_ref() == crate::BUDGET_KIND {
                self.at(rule, "kinds", kind.span().start, BUDGET_NOT_A_SIGNOFF);
            }
        }
        self.kinds(rule, "kinds", kinds.get_ref(), kinds.span().start)
    }
}

fn add_member(members: &mut Members, entry: &str) {
    if is_identity_id(entry) {
        members.ids.insert(entry.to_owned());
    } else {
        members.names.insert(entry.to_owned());
    }
}

/// `[a-z0-9][a-z0-9_-]{0,63}`: a rule, group or attestor set name.
pub(crate) fn is_rule_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.len() <= 64
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// An identity name as R3.03 defines one: `[a-z0-9][a-z0-9._-]{0,62}`, not
/// starting with `idn_` or `ses_`.
fn is_identity_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.len() <= 63
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
        && !name.starts_with("idn_")
        && !name.starts_with("ses_")
}

/// `idn_` and 16 lowercase hex digits.
fn is_identity_id(text: &str) -> bool {
    text.strip_prefix("idn_").is_some_and(|rest| {
        rest.len() == 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// 64 lowercase hex digits: a SHA-256, as Reef writes key ids and
/// fingerprints.
fn is_hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An evidence kind, as R3.01's vocabulary allows: `[a-z][a-z0-9_.-]{0,63}`.
fn is_kind(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && kind.len() <= 64
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
}

/// `"5MiB"` and the like, or a bare integer of bytes.
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number.parse().ok()?;
    let shift = match unit.trim() {
        "" | "B" => 0,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        "TiB" => 40,
        _ => return None,
    };
    number.checked_mul(1u64 << shift)
}

impl Policy {
    /// Loads a policy file's bytes, or every problem it has. It runs on a
    /// thread of its own ([`crate::env::STACK_BYTES`]).
    pub fn load(bytes: &[u8]) -> Result<Policy, Vec<Diagnostic>> {
        env::on_policy_stack(|| Policy::load_here(bytes)).unwrap_or_else(|| {
            Err(vec![Diagnostic {
                message: "could not start a thread to load the policy".to_owned(),
                ..Diagnostic::default()
            }])
        })
    }

    fn load_here(bytes: &[u8]) -> Result<Policy, Vec<Diagnostic>> {
        let file = |message: String| {
            vec![Diagnostic {
                message,
                ..Diagnostic::default()
            }]
        };
        if bytes.len() > MAX_FILE_BYTES {
            return Err(file(format!(
                "the file is {} bytes; a policy is at most {MAX_FILE_BYTES}",
                bytes.len()
            )));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|error| file(format!("the file is not UTF-8: {error}")))?;
        let source = Source::new(text);
        let toml_error = |error: toml::de::Error| {
            let (line, column) = error
                .span()
                .map_or((0, 0), |span| source.position(span.start));
            vec![Diagnostic {
                line,
                column,
                message: error.message().trim().to_owned(),
                ..Diagnostic::default()
            }]
        };
        // The version first, so a file for a later format is reported as
        // that, not as its unknown tables.
        let version: VersionOnly = toml::from_str(text).map_err(toml_error)?;
        match version.version {
            None => {
                return Err(file(format!(
                    "no `version`; a policy starts with `version = {VERSION}`"
                )));
            }
            Some(found) if found.get_ref().as_integer() != Some(i64::from(VERSION)) => {
                let (line, column) = source.position(found.span().start);
                return Err(vec![Diagnostic {
                    field: "version".to_owned(),
                    line,
                    column,
                    message: format!(
                        "this Reef reads policy version {VERSION}; the file is version {}",
                        found.get_ref()
                    ),
                    ..Diagnostic::default()
                }]);
            }
            Some(_) => {}
        }
        let raw: RawFile = toml::from_str(text).map_err(toml_error)?;
        let mut loader = Loader {
            source,
            diagnostics: Vec::new(),
            warnings: Vec::new(),
            entries: 0,
            reads_destination: false,
            reads_budget: false,
            asks_verified: false,
        };
        let mut policy = loader.load(&raw, text);
        if loader.diagnostics.is_empty() {
            loader.warnings.sort_by_key(|a| (a.line, a.column));
            policy.warnings = loader.warnings;
            Ok(policy)
        } else {
            loader.diagnostics.sort_by_key(|a| (a.line, a.column));
            Err(loader.diagnostics)
        }
    }
}

impl Loader<'_> {
    #[allow(clippy::too_many_lines)]
    fn load(&mut self, raw: &RawFile, text: &str) -> Policy {
        // Groups.
        if raw.groups.len() > MAX_GROUPS {
            self.at(
                "groups",
                "",
                0,
                format!("{} groups; at most {MAX_GROUPS}", raw.groups.len()),
            );
        }
        let mut groups = BTreeMap::new();
        for (name, members) in &raw.groups {
            let rule = format!("groups.{name}");
            let at = members.span().start;
            if !is_rule_name(name) {
                self.at(
                    &rule,
                    "",
                    at,
                    format!("{name:?} is not a group name: [a-z0-9][a-z0-9_-]{{0,63}}"),
                );
            }
            if members.get_ref().len() > MAX_GROUP_MEMBERS {
                self.at(
                    &rule,
                    "",
                    at,
                    format!(
                        "{} members; a group has at most {MAX_GROUP_MEMBERS}",
                        members.get_ref().len()
                    ),
                );
            }
            let mut list = Vec::new();
            for member in members.get_ref() {
                if is_identity_id(member.get_ref()) || is_identity_name(member.get_ref()) {
                    list.push(member.get_ref().clone());
                } else {
                    self.at(
                        &rule,
                        "",
                        member.span().start,
                        format!("{:?} is neither an identity name nor an identity id (idn_ and 16 hex digits)", member.get_ref()),
                    );
                }
            }
            groups.insert(name.clone(), list);
        }
        let passkeys = self.passkeys(&raw.passkeys);

        // Owners.
        let owners = if let Some(owners) = &raw.owners {
            let at = owners.span().start;
            let owners = owners.get_ref();
            let members = self.members("owners", &owners.groups, &owners.identities, &groups, at);
            Signoff {
                name: "builtin:owners".to_owned(),
                filter: PathFilter {
                    paths: Patterns::new(POLICY_FILES).unwrap_or_else(|_| Patterns::empty()),
                    except: Patterns::empty(),
                },
                count: self.count("owners", owners.count.as_ref()),
                presence: self.presence("owners", owners.presence.as_ref(), &members, &passkeys),
                members,
                kinds: vec!["signoff".to_owned()],
                when: None,
                message: String::new(),
            }
        } else {
            self.at("owners", "", 0, "no [owners]; a policy names who signs off a change to reef-policy.toml and reef-checks.toml");
            Signoff {
                name: "builtin:owners".to_owned(),
                filter: PathFilter {
                    paths: Patterns::empty(),
                    except: Patterns::empty(),
                },
                members: Members::default(),
                count: 1,
                presence: Presence::None,
                kinds: vec!["signoff".to_owned()],
                when: None,
                message: String::new(),
            }
        };

        // Attestor sets.
        if raw.attestors.len() > MAX_ATTESTOR_SETS {
            self.at(
                "attestors",
                "",
                0,
                format!(
                    "{} attestor sets; at most {MAX_ATTESTOR_SETS}",
                    raw.attestors.len()
                ),
            );
        }
        let mut attestors = BTreeMap::new();
        for (name, set) in &raw.attestors {
            let rule = format!("attestors.{name}");
            let at = set.span().start;
            let set = set.get_ref();
            if !is_rule_name(name) {
                self.at(
                    &rule,
                    "",
                    at,
                    format!("{name:?} is not an attestor set name: [a-z0-9][a-z0-9_-]{{0,63}}"),
                );
            }
            let members = self.members(&rule, &set.groups, &set.identities, &groups, at);
            self.list(&rule, "identity_kinds", &set.identity_kinds);
            let identity_kinds = self.vocabulary(
                &rule,
                "identity_kinds",
                &set.identity_kinds,
                &["person", "ci"],
            );
            let actors = match &set.actors {
                Some(actors) => {
                    if actors.get_ref().is_empty() {
                        self.at(
                            &rule,
                            "actors",
                            actors.span().start,
                            "is empty; leave it out for [\"executor\"]",
                        );
                    }
                    self.list(&rule, "actors", actors.get_ref());
                    self.vocabulary(
                        &rule,
                        "actors",
                        actors.get_ref(),
                        &["human", "agent", "executor"],
                    )
                }
                None => vec!["executor".to_owned()],
            };
            self.list(&rule, "authorities", &set.authorities);
            let mut authorities = Vec::new();
            for authority in &set.authorities {
                let text = authority.get_ref();
                if is_hex64(text) {
                    authorities.push(text.clone());
                } else {
                    self.at(
                        &rule,
                        "authorities",
                        authority.span().start,
                        format!("{text:?} is not an authority key id (64 lowercase hex digits)"),
                    );
                }
            }
            self.list(&rule, "issuer_kinds", &set.issuer_kinds);
            let issuer_kinds = self.vocabulary(
                &rule,
                "issuer_kinds",
                &set.issuer_kinds,
                &["reef-daemon", "sigstore"],
            );
            let presence = self.presence(&rule, set.presence.as_ref(), &members, &passkeys);
            let allow_self = match set
                .self_
                .as_ref()
                .map(|s| (s.get_ref().as_str(), s.span().start))
            {
                None | Some(("exclude", _)) => false,
                Some(("allow", _)) => true,
                Some((other, at)) => {
                    self.at(
                        &rule,
                        "self",
                        at,
                        format!("{other:?} is not exclude or allow"),
                    );
                    false
                }
            };
            let (when, _) = self.when(&rule, set.when.as_ref(), Scope::Evidence);
            attestors.insert(
                name.clone(),
                Attestor {
                    members,
                    identity_kinds,
                    actors,
                    authorities,
                    issuer_kinds,
                    presence,
                    allow_self,
                    when,
                },
            );
        }

        // Rules, in file order; a name's first use, in file order, is the
        // one a duplicate is reported against.
        let mut names: Vec<(usize, &String)> = raw
            .require
            .iter()
            .map(|r| &r.get_ref().name)
            .chain(raw.forbid.iter().map(|f| &f.get_ref().name))
            .chain(raw.signoff.iter().map(|s| &s.get_ref().name))
            .chain(raw.independent_tests.iter().map(|i| &i.get_ref().name))
            .chain(raw.rule.iter().map(|r| &r.get_ref().name))
            .chain(raw.transfer.iter().map(|t| &t.get_ref().name))
            .map(|name| (name.span().start, name.get_ref()))
            .collect();
        names.sort();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for (at, name) in names {
            seen.entry(name.clone()).or_insert(at);
        }
        let mut entries: Vec<(usize, Entry)> = Vec::new();
        for require in &raw.require {
            let at = require.span().start;
            let require = require.get_ref();
            let name = self.name(&require.name, &seen);
            self.entry(&name, at);
            let filter = self.filter(&name, &require.paths, &require.except);
            let kinds = self.kinds(
                &name,
                "kinds",
                require.kinds.get_ref(),
                require.kinds.span().start,
            );
            for kind in require.kinds.get_ref() {
                if kind.get_ref() == crate::BUDGET_KIND {
                    self.at(&name, "kinds", kind.span().start, BUDGET_NOT_A_CHECK);
                }
            }
            self.list(&name, "targets", &require.targets);
            let targets: Vec<String> = require
                .targets
                .iter()
                .map(|t| t.get_ref().clone())
                .collect();
            for target in &require.targets {
                if target.get_ref().is_empty() {
                    self.at(
                        &name,
                        "targets",
                        target.span().start,
                        "an empty target; leave `targets` out for the whole check",
                    );
                }
            }
            self.list(&name, "attestors", require.attestors.get_ref());
            if require.attestors.get_ref().is_empty() {
                self.at(
                    &name,
                    "attestors",
                    require.attestors.span().start,
                    "is empty; name at least one [attestors.<name>] set",
                );
            }
            let mut sets = Vec::new();
            for set in require.attestors.get_ref() {
                if attestors.contains_key(set.get_ref()) {
                    sets.push(set.get_ref().clone());
                } else {
                    self.at(
                        &name,
                        "attestors",
                        set.span().start,
                        format!("no attestor set named {:?}", set.get_ref()),
                    );
                }
            }
            let (when, _) = self.when(&name, require.when.as_ref(), Scope::Change);
            entries.push((
                at,
                Entry::Require(Require {
                    name,
                    filter,
                    kinds,
                    targets,
                    attestors: sets,
                    when,
                    message: require.message.clone().unwrap_or_default(),
                }),
            ));
        }
        if let Some(limits) = &raw.limits {
            let at = limits.span().start;
            let limits = limits.get_ref();
            let positive = |loader: &mut Self, field: &str, value: Option<&Spanned<i64>>| {
                value.and_then(|value| {
                    if *value.get_ref() >= 0 {
                        Some(*value.get_ref())
                    } else {
                        loader.at("limits", field, value.span().start, "is negative");
                        None
                    }
                })
            };
            let max_files = positive(self, "max_files", limits.max_files.as_ref());
            let max_lines = positive(self, "max_lines", limits.max_lines.as_ref());
            let max_file_size = limits.max_file_size.as_ref().and_then(|size| {
                let parsed = match size.get_ref() {
                    toml::Value::Integer(bytes) => u64::try_from(*bytes).ok(),
                    toml::Value::String(text) => parse_size(text),
                    _ => None,
                };
                if let Some(bytes) = parsed.and_then(|bytes| i64::try_from(bytes).ok()) {
                    Some(bytes)
                } else {
                    self.at(
                        "limits",
                        "max_file_size",
                        size.span().start,
                        "is not a size such as \"5MiB\", \"512KiB\" or a number of bytes",
                    );
                    None
                }
            });
            let except = self.patterns("limits", "except", &limits.except);
            entries.push((
                at,
                Entry::Limits(Limits {
                    max_files,
                    max_lines,
                    max_file_size,
                    except,
                }),
            ));
        }
        for forbid in &raw.forbid {
            let at = forbid.span().start;
            let forbid = forbid.get_ref();
            let name = self.name(&forbid.name, &seen);
            self.entry(&name, at);
            if forbid.paths.get_ref().is_empty() {
                self.at(
                    &name,
                    "paths",
                    forbid.paths.span().start,
                    "is empty; name the paths no change may touch",
                );
            }
            let filter = self.filter(&name, forbid.paths.get_ref(), &forbid.except);
            let (when, _) = self.when(&name, forbid.when.as_ref(), Scope::Change);
            entries.push((
                at,
                Entry::Forbid(Forbid {
                    name,
                    filter,
                    when,
                    message: forbid.message.clone().unwrap_or_default(),
                }),
            ));
        }
        for signoff in &raw.signoff {
            let at = signoff.span().start;
            let signoff = signoff.get_ref();
            let name = self.name(&signoff.name, &seen);
            self.entry(&name, at);
            let filter = self.filter(&name, &signoff.paths, &signoff.except);
            let members = self.members(&name, &signoff.groups, &signoff.identities, &groups, at);
            let count = self.count(&name, signoff.count.as_ref());
            let presence = self.presence(&name, signoff.presence.as_ref(), &members, &passkeys);
            let kinds = self.signoff_table_kinds(&name, signoff.kinds.as_ref());
            let (when, _) = self.when(&name, signoff.when.as_ref(), Scope::Change);
            entries.push((
                at,
                Entry::Signoff(Signoff {
                    name,
                    filter,
                    members,
                    count,
                    presence,
                    kinds,
                    when,
                    message: signoff.message.clone().unwrap_or_default(),
                }),
            ));
        }
        for independent in &raw.independent_tests {
            let at = independent.span().start;
            let independent = independent.get_ref();
            let name = self.name(&independent.name, &seen);
            self.entry(&name, at);
            let code = match &independent.code {
                Some(code) if !code.is_empty() => self.patterns(&name, "code", code),
                _ => {
                    self.at(&name, "code", at, "is empty; name the code paths");
                    Patterns::empty()
                }
            };
            let tests = match &independent.tests {
                Some(tests) if !tests.is_empty() => self.patterns(&name, "tests", tests),
                _ => {
                    self.at(&name, "tests", at, "is empty; name the test paths");
                    Patterns::empty()
                }
            };
            let except = if independent.except.is_empty() {
                Patterns::empty()
            } else {
                self.patterns(&name, "except", &independent.except)
            };
            let by = match &independent.by {
                None => Authorship::Session,
                Some(text) => {
                    if let Some(by) = Authorship::parse(text.get_ref()) {
                        by
                    } else {
                        self.at(
                            &name,
                            "by",
                            text.span().start,
                            format!(
                                "{:?} is not one of workspace, session or agent",
                                text.get_ref()
                            ),
                        );
                        Authorship::Session
                    }
                }
            };
            let enabled = match &independent.signoff {
                None => true,
                Some(value) => match value.get_ref() {
                    toml::Value::Boolean(enabled) => *enabled,
                    other => {
                        self.at(
                            &name,
                            "signoff",
                            value.span().start,
                            format!("{other} is not true or false"),
                        );
                        true
                    }
                },
            };
            let signoff = if enabled {
                let members = if independent.groups.is_empty() && independent.identities.is_empty()
                {
                    Members {
                        anyone: true,
                        ..Members::default()
                    }
                } else {
                    self.members(
                        &name,
                        &independent.groups,
                        &independent.identities,
                        &groups,
                        at,
                    )
                };
                let count = self.count(&name, independent.count.as_ref());
                let presence =
                    self.presence(&name, independent.presence.as_ref(), &members, &passkeys);
                let kinds = self.signoff_table_kinds(&name, independent.kinds.as_ref());
                Some(Signoff {
                    name: name.clone(),
                    filter: PathFilter {
                        paths: Patterns::empty(),
                        except: Patterns::empty(),
                    },
                    members,
                    count,
                    presence,
                    kinds,
                    when: None,
                    message: String::new(),
                })
            } else {
                for (field, found) in [
                    (
                        "groups",
                        independent.groups.first().map(|text| text.span().start),
                    ),
                    (
                        "identities",
                        independent.identities.first().map(|text| text.span().start),
                    ),
                    (
                        "count",
                        independent.count.as_ref().map(|value| value.span().start),
                    ),
                    (
                        "presence",
                        independent.presence.as_ref().map(|text| text.span().start),
                    ),
                    (
                        "kinds",
                        independent.kinds.as_ref().map(|value| value.span().start),
                    ),
                ] {
                    if let Some(found) = found {
                        self.at(
                            &name,
                            field,
                            found,
                            "has no sign-off to configure: signoff = false needs independence",
                        );
                    }
                }
                None
            };
            let (when, _) = self.when(&name, independent.when.as_ref(), Scope::Change);
            entries.push((
                at,
                Entry::IndependentTests(Box::new(IndependentTests {
                    name,
                    code,
                    tests,
                    except,
                    by,
                    signoff,
                    when,
                    message: independent.message.clone().unwrap_or_default(),
                })),
            ));
        }
        for rule in &raw.rule {
            let at = rule.span().start;
            let rule = rule.get_ref();
            let name = self.name(&rule.name, &seen);
            self.entry(&name, at);
            let (when, _) = self.when(&name, rule.when.as_ref(), Scope::Change);
            let expr = if rule.expr.get_ref().trim().is_empty() {
                self.at(&name, "expr", rule.expr.span().start, "is empty");
                None
            } else {
                self.expression(&name, "expr", &rule.expr, Scope::Change)
            };
            if let Some(expr) = expr {
                entries.push((
                    at,
                    Entry::Rule(Rule {
                        name,
                        when,
                        expr,
                        message: rule.message.clone().unwrap_or_default(),
                    }),
                ));
            }
        }
        entries.sort_by_key(|(at, _)| *at);

        // Conflicts.
        let conflicts = match &raw.conflicts {
            None => Conflicts {
                tier: DEFAULT_TIER,
                attempts: DEFAULT_ATTEMPTS,
                ancestors: crate::conflict::DEFAULT_ANCESTORS,
                rules: Vec::new(),
            },
            Some(conflicts) => {
                let conflicts = conflicts.get_ref();
                let tier = self.tier(conflicts.tier.as_ref()).unwrap_or(DEFAULT_TIER);
                let attempts = self
                    .attempts(conflicts.attempts.as_ref())
                    .unwrap_or(DEFAULT_ATTEMPTS);
                let ancestors = self
                    .ancestors(conflicts.ancestors.as_ref())
                    .unwrap_or(crate::conflict::DEFAULT_ANCESTORS);
                let mut rules = Vec::new();
                for (index, rule) in conflicts.rule.iter().enumerate() {
                    let at = rule.span().start;
                    let rule = rule.get_ref();
                    let label = format!("conflicts.rule[{index}]");
                    self.entry(&label, at);
                    let filter = self.filter(&label, &rule.paths, &rule.except);
                    let tier = self.tier(rule.tier.as_ref());
                    let attempts = self.attempts(rule.attempts.as_ref());
                    let (when, _) = self.when(&label, rule.when.as_ref(), Scope::Conflict);
                    rules.push(ConflictRule {
                        filter,
                        tier,
                        attempts,
                        when,
                    });
                }
                Conflicts {
                    tier,
                    attempts,
                    ancestors,
                    rules,
                }
            }
        };

        let landing = self.landing(raw.landing.as_ref());
        let history = self.history(raw.history.as_ref());
        let priority = self.priority(raw.priority.as_ref());
        // `[[transfer]]` and `[targets]` read the same two sets of kinds.
        let signoffs = signoff_kinds(&owners, entries.iter().map(|(_, entry)| entry));
        let required: BTreeSet<&str> = entries
            .iter()
            .filter_map(|(_, entry)| match entry {
                Entry::Require(require) => Some(require),
                _ => None,
            })
            .flat_map(|require| require.kinds.iter().map(String::as_str))
            .collect();
        // The sign-off kinds an earlier version can carry: `[owners]` and the
        // built-ins take only the judged tree.
        let carried_signoffs: BTreeSet<&str> = entries
            .iter()
            .filter_map(|(_, entry)| match entry {
                Entry::Signoff(signoff) => Some(signoff),
                Entry::IndependentTests(independent) => independent.signoff.as_ref(),
                _ => None,
            })
            .flat_map(|signoff| signoff.kinds.iter().map(String::as_str))
            .collect();
        let transfers = self.transfers(
            &raw.transfer,
            &seen,
            landing.checks,
            (&signoffs, &carried_signoffs),
            &required,
            &raw.targets,
        );
        let targets = self.targets(&raw.targets, &signoffs, &required);
        let budgets = self.budgets(raw.budgets.as_ref(), &passkeys, landing.checks);

        // Pins and presence rules are only as strong as what may change
        // them: the owners' sign-off on this file.
        if (!passkeys.is_empty() || self.asks_verified) && owners.presence != Presence::UserVerified
        {
            let at = raw.owners.as_ref().map_or(0, |owners| owners.span().start);
            let warning = self.diagnostic(
                "owners",
                "presence",
                at,
                "[owners] does not ask for presence user_verified, so anyone who can sign off as an owner, an agent running as one included, can change [passkeys] and the presence rules; add presence = \"user_verified\" to [owners]".to_owned(),
            );
            self.warnings.push(warning);
        }

        Policy {
            sha256: crate::sha256_hex(text.as_bytes()),
            owners,
            groups,
            passkeys,
            attestors,
            entries: entries.into_iter().map(|(_, entry)| entry).collect(),
            conflicts,
            landing,
            history,
            priority,
            transfers,
            targets,
            budgets,
            reads_destination: self.reads_destination,
            reads_budget: self.reads_budget,
            warnings: Vec::new(),
        }
    }

    /// `[passkeys]` (R3.43, #346): each identity, by name or id, and the
    /// passkeys whose verification counts for it, each with the origin it
    /// must run at.
    fn passkeys(
        &mut self,
        raw: &BTreeMap<String, Spanned<Vec<Spanned<toml::Value>>>>,
    ) -> BTreeMap<String, BTreeSet<Pin>> {
        if raw.len() > MAX_LIST {
            self.at(
                "passkeys",
                "",
                0,
                format!(
                    "{} identities; [passkeys] pins at most {MAX_LIST}",
                    raw.len()
                ),
            );
        }
        let mut passkeys = BTreeMap::new();
        for (identity, pins) in raw {
            let at = pins.span().start;
            if !is_identity_id(identity) && !is_identity_name(identity) {
                self.at(
                    "passkeys",
                    identity,
                    at,
                    format!("{identity:?} is neither an identity name nor an identity id (idn_ and 16 hex digits)"),
                );
            }
            self.at_most_max_list("passkeys", identity, pins.get_ref());
            if pins.get_ref().is_empty() {
                self.at(
                    "passkeys",
                    identity,
                    at,
                    "is empty; pin at least one passkey, or leave the identity out",
                );
            }
            let mut pinned = BTreeSet::new();
            for pin in pins.get_ref() {
                match Pin::parse(pin.get_ref()) {
                    Ok(pin) => {
                        pinned.insert(pin);
                    }
                    Err(problem) => self.at("passkeys", identity, pin.span().start, problem),
                }
            }
            passkeys.insert(identity.clone(), pinned);
        }
        passkeys
    }

    fn history(&mut self, raw: Option<&Spanned<RawHistory>>) -> HistorySettings {
        let Some(raw) = raw else {
            return HistorySettings::default();
        };
        let raw = raw.get_ref();
        let mut settings = HistorySettings {
            message: Message::Summary,
            trailers: Vec::new(),
        };
        if let Some(message) = &raw.message {
            match Message::parse(message.get_ref()) {
                Some(parsed) => settings.message = parsed,
                None => self.at(
                    "history",
                    "message",
                    message.span().start,
                    format!("{:?} is not summary or keep", message.get_ref()),
                ),
            }
        }
        match &raw.trailers {
            None if settings.summarized() => {
                settings.trailers = HistorySettings::DEFAULT_TRAILERS.to_vec();
            }
            None => {}
            Some(trailers) if !settings.summarized() => self.at(
                "history",
                "trailers",
                trailers.span().start,
                "trailers are written only with message = \"summary\"".to_owned(),
            ),
            Some(trailers) => {
                for name in trailers.get_ref() {
                    match TrailerSet::parse(name.get_ref()) {
                        Some(set) if settings.trailers.contains(&set) => self.at(
                            "history",
                            "trailers",
                            name.span().start,
                            format!("{:?} is named twice", name.get_ref()),
                        ),
                        Some(set) => settings.trailers.push(set),
                        None => self.at(
                            "history",
                            "trailers",
                            name.span().start,
                            format!(
                                "{:?} is not a trailer set: change, landing, agents or signoffs",
                                name.get_ref()
                            ),
                        ),
                    }
                }
                settings.trailers.sort();
            }
        }
        settings
    }

    fn priority(&mut self, raw: Option<&Spanned<RawPriority>>) -> PrioritySettings {
        let mut settings = PrioritySettings::default();
        let Some(raw) = raw else {
            return settings;
        };
        let raw = raw.get_ref();
        if let Some(human) = &raw.human {
            if (0..=1_000).contains(human.get_ref()) {
                settings.human = *human.get_ref();
            } else {
                self.at(
                    "priority",
                    "human",
                    human.span().start,
                    format!("{} is not from 0 to 1000", human.get_ref()),
                );
            }
        }
        for (index, rule) in raw.rule.iter().enumerate() {
            let at = rule.span().start;
            let rule = rule.get_ref();
            let label = format!("priority.rule[{index}]");
            self.entry(&label, at);
            let filter = self.filter(&label, &rule.paths, &rule.except);
            let (when, _) = self.when(&label, rule.when.as_ref(), Scope::Change);
            let add = if PRIORITY.contains(rule.add.get_ref()) {
                *rule.add.get_ref()
            } else {
                self.at(
                    &label,
                    "add",
                    rule.add.span().start,
                    format!("{} is not from -1000 to 1000", rule.add.get_ref()),
                );
                0
            };
            settings.rules.push(PriorityRule { filter, when, add });
        }
        settings
    }

    /// `[[transfer]]`: the kinds a batch may take from a change's submitted
    /// tree (R3.15), or a judgment from the change's earlier versions
    /// (R3.48, `from = "earlier"`), and what stops each rule.
    #[expect(
        clippy::too_many_lines,
        reason = "one pass over the rules, each source's checks side by side"
    )]
    fn transfers(
        &mut self,
        raw: &[Spanned<RawTransfer>],
        seen: &BTreeMap<String, usize>,
        checks: Checks,
        (signoffs, carried_signoffs): (&BTreeSet<&str>, &BTreeSet<&str>),
        required: &BTreeSet<&str>,
        targets: &BTreeMap<String, Spanned<List>>,
    ) -> Vec<TransferRule> {
        let mut transfers = Vec::new();
        let mut warned_proposal = false;
        for rule in raw {
            let at = rule.span().start;
            let rule = rule.get_ref();
            let name = self.name(&rule.name, seen);
            self.entry(&name, at);
            let from = match rule
                .from
                .as_ref()
                .map(|from| (from.get_ref().as_str(), from))
            {
                None | Some(("submitted", _)) => TransferFrom::Submitted,
                Some(("earlier", _)) => TransferFrom::Earlier,
                Some(("unaffected", _)) => TransferFrom::Unaffected,
                Some((_, from)) => {
                    self.at(
                        &name,
                        "from",
                        from.span().start,
                        "from must be \"submitted\" (R3.15), \"earlier\" (R3.48) or \"unaffected\" (R3.18)",
                    );
                    TransferFrom::Submitted
                }
            };
            let kinds = self.kinds(
                &name,
                "kinds",
                rule.kinds.get_ref(),
                rule.kinds.span().start,
            );
            if from == TransferFrom::Unaffected {
                let report = match rule
                    .mode
                    .as_ref()
                    .map(|mode| (mode.get_ref().as_str(), mode))
                {
                    None | Some(("enforce", _)) => false,
                    Some(("report", _)) => true,
                    Some((text, mode)) => {
                        self.at(
                            &name,
                            "mode",
                            mode.span().start,
                            format!("{text:?} is not a mode: enforce or report"),
                        );
                        false
                    }
                };
                for kind in rule.kinds.get_ref() {
                    let text = kind.get_ref();
                    if text == crate::BUDGET_KIND {
                        self.at(&name, "kinds", kind.span().start, BUDGET_NOT_A_CHECK);
                    } else if signoffs.contains(text.as_str()) {
                        self.at(
                            &name,
                            "kinds",
                            kind.span().start,
                            format!(
                                "{text:?} is a sign-off kind: a sign-off is a person's reading of one tree, so it never stands for another"
                            ),
                        );
                    } else if text == crate::BEHAVIORAL_DIFF {
                        self.at(
                            &name,
                            "kinds",
                            kind.span().start,
                            format!(
                                "{text:?} is measured against a base its requester chose, so it never stands for another tree"
                            ),
                        );
                    } else {
                        if !required.contains(text.as_str()) {
                            let warning = self.diagnostic(
                                &name,
                                "kinds",
                                kind.span().start,
                                format!(
                                    "no [[require]] names kind {text:?}: this rule {} nothing",
                                    if report { "would reuse" } else { "reuses" }
                                ),
                            );
                            self.warnings.push(warning);
                        }
                        if !targets.contains_key(text.as_str()) && rule.ignore.is_empty() {
                            let warning = self.diagnostic(
                                &name,
                                "kinds",
                                kind.span().start,
                                format!(
                                    "kind {text:?} is checked whole: this rule reuses it only across changes ignore covers"
                                ),
                            );
                            self.warnings.push(warning);
                        }
                    }
                }
                let unchanged = self.patterns(&name, "unchanged", &rule.unchanged);
                let ignore = self.patterns(&name, "ignore", &rule.ignore);
                let uses = self.uses(&name, at, &rule.uses);
                let (when, _) = self.when(&name, rule.when.as_ref(), Scope::Change);
                transfers.push(TransferRule {
                    name,
                    from,
                    kinds,
                    unchanged,
                    ignore,
                    uses,
                    report,
                    when,
                });
                continue;
            }
            if !rule.uses.is_empty() {
                let offset = rule
                    .uses
                    .values()
                    .next()
                    .map_or(at, |list| list.span().start);
                self.at(
                    &name,
                    "uses",
                    offset,
                    "uses applies only to from = \"unaffected\"",
                );
            }
            if let Some(mode) = &rule.mode {
                self.at(
                    &name,
                    "mode",
                    mode.span().start,
                    "mode applies only to from = \"unaffected\"",
                );
            }
            if from == TransferFrom::Earlier {
                for kind in rule.kinds.get_ref() {
                    let signoff = signoffs.contains(kind.get_ref().as_str());
                    if kind.get_ref() == crate::BUDGET_KIND {
                        self.at(&name, "kinds", kind.span().start, BUDGET_NOT_A_CHECK);
                    } else if kind.get_ref() == crate::BEHAVIORAL_DIFF {
                        self.at(
                            &name,
                            "kinds",
                            kind.span().start,
                            format!(
                                "{:?} is measured against a base its requester chose, so it never carries from an earlier version",
                                kind.get_ref()
                            ),
                        );
                    } else if signoff && !rule.ignore.is_empty() {
                        self.at(
                            &name,
                            "kinds",
                            kind.span().start,
                            format!(
                                "{:?} is a sign-off kind: a sign-off follows only an unchanged diff, so this rule cannot have ignore",
                                kind.get_ref()
                            ),
                        );
                    } else if !required.contains(kind.get_ref().as_str())
                        && !carried_signoffs.contains(kind.get_ref().as_str())
                    {
                        let warning = self.diagnostic(
                            &name,
                            "kinds",
                            kind.span().start,
                            format!(
                                "no [[require]] or sign-off rule counts kind {:?}: this rule carries nothing",
                                kind.get_ref()
                            ),
                        );
                        self.warnings.push(warning);
                    }
                }
                let unchanged = self.patterns(&name, "unchanged", &rule.unchanged);
                let ignore = self.patterns(&name, "ignore", &rule.ignore);
                let (when, _) = self.when(&name, rule.when.as_ref(), Scope::Change);
                transfers.push(TransferRule {
                    name,
                    from,
                    kinds,
                    unchanged,
                    ignore,
                    uses: Vec::new(),
                    report: false,
                    when,
                });
                continue;
            }
            if !rule.ignore.is_empty() {
                self.at(
                    &name,
                    "ignore",
                    rule.ignore[0].span().start,
                    "ignore applies only to from = \"earlier\"",
                );
            }
            for kind in rule.kinds.get_ref() {
                if kind.get_ref() == crate::BUDGET_KIND {
                    self.at(&name, "kinds", kind.span().start, BUDGET_NOT_A_CHECK);
                } else if signoffs.contains(kind.get_ref().as_str()) {
                    self.at(
                        &name,
                        "kinds",
                        kind.span().start,
                        format!(
                            "{:?} is a sign-off kind; a sign-off is a person's judgment of one tree and never transfers",
                            kind.get_ref()
                        ),
                    );
                } else if !required.contains(kind.get_ref().as_str()) {
                    let warning = self.diagnostic(
                        &name,
                        "kinds",
                        kind.span().start,
                        format!(
                            "no [[require]] names kind {:?}: this rule transfers nothing",
                            kind.get_ref()
                        ),
                    );
                    self.warnings.push(warning);
                }
            }
            if !warned_proposal && checks == Checks::Proposal {
                warned_proposal = true;
                let warning = self.diagnostic(
                    &name,
                    "",
                    at,
                    "[[transfer]] carries evidence to a batch's tested tree, which [landing] checks = \"proposal\" does not judge: these rules do nothing".to_owned(),
                );
                self.warnings.push(warning);
            }
            let unchanged = self.patterns(&name, "unchanged", &rule.unchanged);
            let (when, _) = self.when(&name, rule.when.as_ref(), Scope::Change);
            transfers.push(TransferRule {
                name,
                from,
                kinds,
                unchanged,
                ignore: Patterns::empty(),
                uses: Vec::new(),
                report: false,
                when,
            });
        }
        transfers
    }

    /// `[targets]` (R3.19): each evidence kind's marker-file patterns.
    fn targets(
        &mut self,
        raw: &BTreeMap<String, Spanned<List>>,
        signoffs: &BTreeSet<&str>,
        required: &BTreeSet<&str>,
    ) -> BTreeMap<String, TargetRule> {
        if raw.len() > MAX_GROUPS {
            self.at(
                "targets",
                "",
                0,
                format!("{} kinds; [targets] has at most {MAX_GROUPS}", raw.len()),
            );
        }
        let mut targets = BTreeMap::new();
        for (kind, list) in raw {
            let rule = format!("targets.{kind}");
            let at = list.span().start;
            let valid = if !is_kind(kind) {
                self.at(
                    &rule,
                    "",
                    at,
                    format!("{kind:?} is not an evidence kind: [a-z][a-z0-9_.-]{{0,63}}"),
                );
                false
            } else if kind == crate::BUDGET_KIND {
                self.at(&rule, "", at, BUDGET_NOT_A_CHECK);
                false
            } else if signoffs.contains(kind.as_str()) {
                self.at(
                    &rule,
                    "",
                    at,
                    format!(
                        "{kind:?} is a sign-off kind; a sign-off is a person's judgment of one tree, not of a target"
                    ),
                );
                false
            } else {
                true
            };
            if list.get_ref().is_empty() {
                self.at(&rule, "", at, "is empty; name at least one pattern");
            }
            for item in list.get_ref() {
                let pattern = item.get_ref();
                let components: Vec<&str> = pattern.split('/').collect();
                if pattern.ends_with('/') || components.last() == Some(&"**") {
                    self.at(
                        &rule,
                        "",
                        item.span().start,
                        format!(
                            "{pattern:?} names no file; name a file in each target's directory, such as \"crates/*/Cargo.toml\""
                        ),
                    );
                }
            }
            let compiled = self.patterns(&rule, "", list.get_ref());
            if valid {
                if !required.contains(kind.as_str()) {
                    let warning = self.diagnostic(
                        &rule,
                        "",
                        at,
                        format!(
                            "no [[require]] names kind {kind:?}: its targets are never required"
                        ),
                    );
                    self.warnings.push(warning);
                }
                targets.insert(
                    kind.clone(),
                    TargetRule {
                        patterns: list
                            .get_ref()
                            .iter()
                            .map(|item| item.get_ref().clone())
                            .collect(),
                        compiled,
                    },
                );
            }
        }
        targets
    }

    /// `[budgets]` (R3.20, ADR 0103): each cap's duration, and what a
    /// person's raise needs.
    fn budgets(
        &mut self,
        raw: Option<&Spanned<RawBudgets>>,
        passkeys: &BTreeMap<String, BTreeSet<Pin>>,
        checks: Checks,
    ) -> Option<Budgets> {
        let raw = raw?;
        let inner = raw.get_ref();
        let at = raw.span().start;
        let mut cap = |key: &str, text: Option<&Text>| -> Option<std::time::Duration> {
            let text = text?;
            match parse_duration(text.get_ref()) {
                Some(value) if BUDGET_SPAN.contains(&value) => Some(value),
                _ => {
                    self.at(
                        "budgets",
                        key,
                        text.span().start,
                        format!(
                            "{:?} is not a duration from \"1m\" to \"1000h\" (such as \"2h\")",
                            text.get_ref()
                        ),
                    );
                    None
                }
            }
        };
        let proposal = cap("proposal", inner.proposal.as_ref());
        let agent = cap("agent", inner.agent.as_ref());
        let repository = cap("repository", inner.repository.as_ref());
        let presence = self.presence(
            "budgets",
            inner.presence.as_ref(),
            &Members {
                anyone: true,
                ..Members::default()
            },
            passkeys,
        );
        if proposal.is_none() && agent.is_none() && repository.is_none() {
            let warning = self.diagnostic(
                "budgets",
                "",
                at,
                "[budgets] sets no cap: name proposal, agent or repository".to_owned(),
            );
            self.warnings.push(warning);
        }
        if checks == Checks::Proposal {
            let warning = self.diagnostic(
                "budgets",
                "",
                at,
                "[budgets] caps the jobs the landing service asks executors for, which [landing] checks = \"proposal\" never does: these caps do nothing".to_owned(),
            );
            self.warnings.push(warning);
        }
        Some(Budgets {
            proposal,
            agent,
            repository,
            presence,
        })
    }

    fn landing(&mut self, raw: Option<&Spanned<RawLanding>>) -> LandingSettings {
        let mut settings = LandingSettings::default();
        let Some(raw) = raw else {
            return settings;
        };
        let raw = raw.get_ref();
        if let Some(checks) = &raw.checks {
            match Checks::parse(checks.get_ref()) {
                Some(parsed) => settings.checks = parsed,
                None => self.at(
                    "landing",
                    "checks",
                    checks.span().start,
                    format!("{:?} is not batch or proposal", checks.get_ref()),
                ),
            }
        }
        if let Some(max) = &raw.batch_max {
            match u32::try_from(*max.get_ref()) {
                Ok(value) if BATCH_MAX.contains(max.get_ref()) => settings.batch_max = value,
                _ => self.at(
                    "landing",
                    "batch_max",
                    max.span().start,
                    format!(
                        "{} is not from {} to {}",
                        max.get_ref(),
                        BATCH_MAX.start(),
                        BATCH_MAX.end()
                    ),
                ),
            }
        }
        if let Some(wait) = &raw.batch_wait {
            match parse_duration(wait.get_ref()) {
                Some(value) if value <= MAX_BATCH_WAIT => settings.batch_wait = value,
                _ => self.at(
                    "landing",
                    "batch_wait",
                    wait.span().start,
                    format!(
                        "{:?} is not a duration from \"0s\" to \"10m\" (such as \"30s\")",
                        wait.get_ref()
                    ),
                ),
            }
        }
        settings.alone = self.patterns("landing", "alone", &raw.alone);
        if let Some(push) = &raw.push {
            if valid_remote_name(push.get_ref()) {
                settings.push = Some(push.get_ref().clone());
            } else {
                self.at(
                    "landing",
                    "push",
                    push.span().start,
                    format!(
                        "{:?} is not a git remote's name (letters, digits, '.', '_', '-'; not a URL, not \"git\")",
                        push.get_ref()
                    ),
                );
            }
        }
        if let Some(automatic) = &raw.automatic {
            match automatic.get_ref() {
                toml::Value::Boolean(value) => settings.automatic = *value,
                other => self.at(
                    "landing",
                    "automatic",
                    automatic.span().start,
                    format!("{other} is not true or false"),
                ),
            }
        }
        settings
    }

    fn tier(&mut self, tier: Option<&Text>) -> Option<Tier> {
        let tier = tier?;
        let parsed = Tier::parse(tier.get_ref());
        if parsed.is_none() {
            self.at(
                "conflicts",
                "tier",
                tier.span().start,
                format!("{:?} is not a tier: land, approve or ask", tier.get_ref()),
            );
        }
        parsed
    }

    fn attempts(&mut self, attempts: Option<&Spanned<i64>>) -> Option<i64> {
        let attempts = attempts?;
        if ATTEMPTS.contains(attempts.get_ref()) {
            Some(*attempts.get_ref())
        } else {
            self.at(
                "conflicts",
                "attempts",
                attempts.span().start,
                format!(
                    "{} is not from {} to {}",
                    attempts.get_ref(),
                    ATTEMPTS.start(),
                    ATTEMPTS.end()
                ),
            );
            None
        }
    }

    fn ancestors(&mut self, ancestors: Option<&Spanned<i64>>) -> Option<u32> {
        let ancestors = ancestors?;
        if crate::conflict::ANCESTORS.contains(ancestors.get_ref()) {
            u32::try_from(*ancestors.get_ref()).ok()
        } else {
            self.at(
                "conflicts",
                "ancestors",
                ancestors.span().start,
                format!(
                    "{} is not from {} to {}",
                    ancestors.get_ref(),
                    crate::conflict::ANCESTORS.start(),
                    crate::conflict::ANCESTORS.end()
                ),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    const FULL: &str = r#"
version = 1

[owners]
groups = ["maintainers"]
identities = []
count = 1
presence = "user_verified"

[groups]
maintainers = ["alice", "idn_8f3a0c2d91e4b675"]

[passkeys]
alice = [{ fingerprint = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f", origin = "http://reef.localhost:17333" }]
idn_8f3a0c2d91e4b675 = [{ fingerprint = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", origin = "https://reef.example" }]

[attestors.ci]
identities = ["ci-main"]
groups = []
identity_kinds = ["ci"]
actors = ["executor"]
authorities = []
presence = "none"
self = "exclude"
when = 'e.fresh && e.artifacts.exists(a, a.state == "stored")'

[[require]]
name = "tests"
paths = ["crates/**"]
except = ["crates/**/*.md"]
kinds = ["test", "lint"]
targets = []
attestors = ["ci"]
when = 'change.lines_added > 0'
message = "crate changes need CI's tests and lint"

[[transfer]]
name = "cheap"
kinds = ["lint"]
unchanged = ["rustfmt.toml"]
when = '!change.paths.exists(p, p.endsWith(".lock"))'

[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff"]

[targets]
test = ["crates/*/Cargo.toml"]

[budgets]
proposal = "2h"
agent = "8h"
repository = "24h"
presence = "user_verified"

[limits]
max_files = 400
max_lines = 4000
max_file_size = "5MiB"
except = ["Cargo.lock", "web/package-lock.json"]

[[forbid]]
name = "secrets"
paths = ["**/*.pem", "secrets/**"]
except = []
when = ''
message = "no keys in the tree"

[[signoff]]
name = "ci-config"
paths = [".github/**", "scripts/release*"]
groups = ["maintainers"]
identities = []
count = 1
presence = "none"
kinds = ["signoff"]
when = ''

[[independent_tests]]
name = "core-tests"
code = ["crates/**"]
tests = ["crates/*/tests/**", "crates/*/benches/**"]
except = ["**/*.md"]
by = "session"
signoff = true
groups = ["maintainers"]
identities = []
count = 1
presence = "none"
kinds = ["signoff"]
when = 'change.state != "draft"'
message = "write the tests in a change by another agent"

[conflicts]
tier = "approve"
attempts = 3

[[conflicts.rule]]
paths = ["docs/**"]
tier = "land"
attempts = 5
when = ''

[[rule]]
name = "provenance"
when = 'change.files.size() > 0'
expr = 'provenance.all(r, r.signature == "valid" && r.key.status == "bound")'
message = "every commit of the change has a signed, bound provenance record"
"#;

    fn errors(text: &str) -> Vec<Diagnostic> {
        Policy::load(text.as_bytes()).unwrap_err()
    }

    fn with(extra: &str) -> String {
        format!("version = 1\n[owners]\nidentities = [\"alice\"]\n{extra}")
    }

    fn one(text: &str, wanted: &str) -> Diagnostic {
        let found = errors(text);
        found
            .iter()
            .find(|d| d.message.contains(wanted))
            .cloned()
            .unwrap_or_else(|| panic!("no {wanted:?} in {found:#?}"))
    }

    #[test]
    fn a_file_with_every_key_loads() {
        let policy = Policy::load(FULL.as_bytes()).unwrap();
        let names: Vec<&str> = policy.entries.iter().map(Entry::name).collect();
        assert_eq!(
            names,
            [
                "tests",
                "limits",
                "secrets",
                "ci-config",
                "core-tests",
                "provenance"
            ]
        );
        assert_eq!(policy.attestors.len(), 1);
        assert_eq!(policy.conflicts.rules.len(), 1);
        assert_eq!(policy.transfers.len(), 2);
        assert_eq!(policy.targets.len(), 1);
        let budgets = policy.budgets().expect("the [budgets] table");
        assert_eq!(budgets.proposal, Some(std::time::Duration::from_hours(2)));
        assert_eq!(budgets.agent, Some(std::time::Duration::from_hours(8)));
        assert_eq!(
            budgets.repository,
            Some(std::time::Duration::from_hours(24))
        );
        assert_eq!(budgets.presence, Presence::UserVerified);
        assert_eq!(policy.sha256.len(), 64);
        let Entry::Limits(limits) = &policy.entries[1] else {
            panic!()
        };
        assert_eq!(limits.max_file_size, Some(5 << 20));
        assert!(policy.owners.members.contains("idn_8f3a0c2d91e4b675", ""));
        assert!(policy.owners.members.contains("", "alice"));
        assert_eq!(
            policy.passkeys.keys().collect::<Vec<_>>(),
            ["alice", "idn_8f3a0c2d91e4b675"]
        );
        assert_eq!(policy.warnings(), []);
    }

    #[test]
    fn independent_tests_load_and_refuse() {
        let full = with(
            r#"[[independent_tests]]
name = "core-tests"
code = ["src/**"]
tests = ["tests/**"]
except = ["**/*.md"]
by = "agent"
signoff = true
identities = ["alice"]
count = 2
presence = "none"
kinds = ["approval"]
when = 'change.state != "draft"'
message = "write the tests elsewhere"
"#,
        );
        let policy = Policy::load(full.as_bytes()).unwrap();
        let Some(Entry::IndependentTests(rule)) = policy
            .entries
            .iter()
            .find(|entry| entry.name() == "core-tests")
        else {
            panic!("{:?}", policy.entries)
        };
        assert_eq!(rule.by, Authorship::Agent);
        assert!(rule.code.matches("src/a.rs"));
        assert!(rule.tests.matches("tests/a.rs"));
        assert!(rule.except.matches("tests/a.md"));
        let spec = rule.signoff.as_ref().unwrap();
        assert_eq!(spec.count, 2);
        assert_eq!(spec.kinds, ["approval"]);
        assert!(spec.members.contains("", "alice"));
        assert!(policy.signoff_kinds().contains("approval"));

        // No groups and no identities: any person.
        let anyone = Policy::load(
            with("[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\n")
                .as_bytes(),
        )
        .unwrap();
        let Some(Entry::IndependentTests(rule)) =
            anyone.entries.iter().find(|entry| entry.name() == "core")
        else {
            panic!()
        };
        assert!(rule.signoff.as_ref().unwrap().members.anyone);

        for (entry, wanted, field) in [
            (
                "[[independent_tests]]\nname = \"core\"\ntests = [\"tests/**\"]\n",
                "is empty; name the code paths",
                "code",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\n",
                "is empty; name the test paths",
                "tests",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\nexcept = [\"a/[\"]\n",
                "pattern",
                "except",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\nby = \"team\"\n",
                "is not one of",
                "by",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\ncount = 0\n",
                "is not a count",
                "count",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\npresence = \"always\"\n",
                "is not a presence",
                "presence",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\nkinds = []\n",
                "is empty; name at least one",
                "kinds",
            ),
            (
                "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\ngroups = [\"nobody\"]\nsignoff = false\n",
                "has no sign-off to configure",
                "groups",
            ),
        ] {
            let found = one(&with(entry), wanted);
            assert_eq!(found.field, field, "{entry}");
        }

        let duplicate = one(
            &with(
                "[[signoff]]\nname = \"area\"\npaths = [\"**\"]\nidentities = [\"alice\"]\n[[independent_tests]]\nname = \"area\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\n",
            ),
            "a second rule named",
        );
        assert_eq!(duplicate.field, "name");
    }

    const FINGERPRINT: &str = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";

    /// `fingerprint` pinned at the default origin, as a policy writes it.
    fn pin(fingerprint: &str) -> String {
        format!("{{ fingerprint = \"{fingerprint}\", origin = \"http://reef.localhost:17333\" }}")
    }

    #[test]
    fn passkeys_are_checked_with_positions() {
        let short = one(
            &with(&format!("[passkeys]\nalice = [{}]\n", pin("3c9e"))),
            "\"3c9e\" is not a passkey fingerprint",
        );
        assert_eq!(
            (short.rule.as_str(), short.field.as_str()),
            ("passkeys", "alice")
        );
        assert_eq!((short.line, short.column), (5, 10));
        let upper = FINGERPRINT.to_uppercase();
        let upper = one(
            &with(&format!(
                "[passkeys]\nalice = [\n  {},\n  {},\n]\n",
                pin(FINGERPRINT),
                pin(&upper)
            )),
            "is not a passkey fingerprint",
        );
        assert_eq!((upper.line, upper.column), (7, 3));
        let not_a_list = one(
            &with(&format!("[passkeys]\nalice = \"{FINGERPRINT}\"\n")),
            "expected a sequence",
        );
        assert_eq!((not_a_list.line, not_a_list.column), (5, 9));
        // A bare fingerprint, as before #346, would count at any origin.
        for not_a_pin in [
            "1".to_owned(),
            format!("\"{FINGERPRINT}\""),
            format!("{{ fingerprint = \"{FINGERPRINT}\" }}"),
            "{ origin = \"http://reef.localhost:17333\" }".to_owned(),
            format!("{{ fingerprint = \"{FINGERPRINT}\", origin = 17333 }}"),
        ] {
            let found = one(
                &with(&format!("[passkeys]\nalice = [{not_a_pin}]\n")),
                "a pin names a fingerprint and an origin: { fingerprint = \"3c9e…\", origin = \"http://reef.localhost:17333\" }",
            );
            assert_eq!((found.line, found.column), (5, 10), "{not_a_pin}");
        }
        one(
            &with(&format!(
                "[passkeys]\nalice = [{{ fingerprint = \"{FINGERPRINT}\", origin = \"http://reef.localhost:17333\", label = \"mac\" }}]\n"
            )),
            "unknown key \"label\"",
        );
        let origin = one(
            &with(&format!(
                "[passkeys]\nalice = [{{ fingerprint = \"{FINGERPRINT}\", origin = \"http://127.0.0.1:17333\" }}]\n"
            )),
            "\"http://127.0.0.1:17333\" is not a web origin: its host is not a lowercase DNS name",
        );
        assert_eq!((origin.line, origin.column), (5, 10));
        let who = one(
            &with(&format!(
                "[passkeys]\n\"Bad Name\" = [{}]\n",
                pin(FINGERPRINT)
            )),
            "neither an identity name nor an identity id",
        );
        assert_eq!(who.line, 5);
        one(
            &with("[passkeys]\nalice = []\n"),
            "is empty; pin at least one passkey",
        );
        let policy = Policy::load(
            with(&format!(
                "[passkeys]\nalice = [{0}, {0}, {{ fingerprint = \"{FINGERPRINT}\", origin = \"https://reef.example:8443\" }}]\nidn_0000000000000001 = [{1}]\n",
                pin(FINGERPRINT),
                pin(&"0".repeat(64))
            ))
            .as_bytes(),
        )
        .unwrap();
        // One passkey at two origins is two pins.
        assert_eq!(policy.passkeys["alice"].len(), 2);
        assert_eq!(policy.passkeys.len(), 2);
    }

    fn warnings(text: &str) -> Vec<String> {
        Policy::load(text.as_bytes())
            .unwrap_or_else(|errors| panic!("{text}\n{errors:#?}"))
            .warnings()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn user_verified_without_a_pin_that_could_meet_it_is_a_warning() {
        // Only the pin warnings here; the owners' presence has its own test.
        let warnings = |text: &str| -> Vec<String> {
            warnings(text)
                .into_iter()
                .filter(|warning| !warning.contains("[owners] does not ask"))
                .collect()
        };
        let head = "version = 1\n[groups]\nleads = [\"bob\", \"idn_0000000000000002\"]\n";
        let owners =
            format!("{head}[owners]\nidentities = [\"alice\"]\npresence = \"user_verified\"\n");
        assert_eq!(
            warnings(&owners),
            [
                "6:12: owners.presence: no passkey pinned for alice: no key of theirs will meet presence user_verified; pin one in [passkeys]"
            ]
        );
        let set = format!(
            "{head}[owners]\nidentities = [\"alice\"]\n[attestors.ci]\ngroups = [\"leads\"]\npresence = \"user_verified\"\n"
        );
        assert_eq!(
            warnings(&set),
            [
                "8:12: attestors.ci.presence: no passkey pinned for bob, idn_0000000000000002: no key of theirs will meet presence user_verified; pin one in [passkeys]"
            ]
        );
        let area = format!(
            "{head}[owners]\nidentities = [\"alice\"]\n[[signoff]]\nname = \"area\"\nidentities = [\"alice\"]\npresence = \"user_verified\"\n"
        );
        assert_eq!(warnings(&area).len(), 1);
        // A pin for another identity does not help; one for a member does,
        // and so does one in the other form, which only the daemon can map.
        let pin = |who: &str| format!("[passkeys]\n{who} = [{}]\n", pin(FINGERPRINT));
        assert_eq!(warnings(&format!("{area}{}", pin("carol"))).len(), 1);
        assert_eq!(
            warnings(&format!("{area}{}", pin("alice"))),
            Vec::<String>::new()
        );
        assert_eq!(
            warnings(&format!("{area}{}", pin("idn_0000000000000009"))),
            Vec::<String>::new()
        );
        assert_eq!(
            warnings(&format!("{set}{}", pin("idn_0000000000000002"))),
            Vec::<String>::new()
        );
        assert_eq!(
            warnings(&format!("{set}{}", pin("bob"))),
            Vec::<String>::new()
        );
        // Pins nothing asks for are not a problem: CEL can read them.
        assert_eq!(warnings(&with(&pin("carol"))), Vec::<String>::new());
    }

    #[test]
    fn pins_the_owners_need_no_touch_to_change_are_a_warning() {
        let pin = format!("[passkeys]\nalice = [{}]\n", pin(FINGERPRINT));
        let unguarded = [
            "2:1: owners.presence: [owners] does not ask for presence user_verified, so anyone who can sign off as an owner, an agent running as one included, can change [passkeys] and the presence rules; add presence = \"user_verified\" to [owners]",
        ];
        assert_eq!(warnings(&with(&pin)), unguarded);
        assert_eq!(
            warnings(&with(
                "[[signoff]]\nname = \"area\"\nidentities = [\"alice\"]\npresence = \"user_verified\"\n"
            ))
            .iter()
            .filter(|warning| warning.contains("[owners] does not ask"))
            .count(),
            1
        );
        let guarded = format!(
            "version = 1\n[owners]\nidentities = [\"alice\"]\npresence = \"user_verified\"\n{pin}"
        );
        assert_eq!(warnings(&guarded), Vec::<String>::new());
        assert_eq!(warnings(&with("")), Vec::<String>::new());
    }

    #[test]
    fn file_level_problems_are_refused() {
        let unknown = one(&with("[nope]\n"), "unknown field");
        assert_eq!(unknown.line, 4);
        let version = one("version = 2\n[nope]\n", "reads policy version 1");
        assert_eq!((version.line, version.column), (1, 11));
        one("[owners]\nidentities = [\"a\"]\n", "no `version`");
        one("version = 1\n", "no [owners]");
        let big = format!("version = 1\n# {}\n", "x".repeat(MAX_FILE_BYTES));
        one(&big, "at most 262144");
        let key = one(
            &with("[[rule]]\nname = \"a\"\nexpr = \"true\"\nbogus = 1\n"),
            "unknown field",
        );
        assert_eq!(key.line, 7);
    }

    #[test]
    fn references_names_and_patterns_are_checked() {
        let dup = one(
            &with(
                "[[rule]]\nname = \"a\"\nexpr = \"true\"\n[[forbid]]\nname = \"a\"\npaths = [\"x\"]\n",
            ),
            "a second rule named",
        );
        assert_eq!(dup.line, 8);
        one(
            &with("[attestors.ci]\ngroups = [\"nobody\"]\n"),
            "no group named \"nobody\"",
        );
        one(
            &with("[[require]]\nname = \"t\"\nkinds = [\"test\"]\nattestors = [\"ci\"]\n"),
            "no attestor set named \"ci\"",
        );
        one(
            &with("[attestors.ci]\nidentities = [\"Bad Name\"]\n"),
            "neither an identity name",
        );
        let glob = one(
            &with("[[forbid]]\nname = \"f\"\npaths = [\"a/[\"]\n"),
            "pattern \"a/[\"",
        );
        assert_eq!((glob.line, glob.column), (6, 10));
        one(
            &with("[[forbid]]\nname = \"Bad\"\npaths = [\"a\"]\n"),
            "not a rule name",
        );
        one(&with("[conflicts]\nattempts = 21\n"), "is not from 1 to 20");
        one(
            &with("[conflicts]\n[[conflicts.rule]]\nattempts = 0\n"),
            "is not from 1 to 20",
        );
        one(
            &with("[conflicts]\nancestors = 33\n"),
            "is not from 0 to 32",
        );
        one(
            &with("[conflicts]\nancestors = -1\n"),
            "is not from 0 to 32",
        );
        one(
            &with("[conflicts]\n[[conflicts.rule]]\nancestors = 2\n"),
            "unknown field",
        );
        one(
            &with("[attestors.ci]\nidentities = [\"a\"]\nactors = [\"robot\"]\n"),
            "not one of human, agent, executor",
        );
        one(
            &with("[attestors.ci]\nidentities = [\"a\"]\nauthorities = [\"abc\"]\n"),
            "not an authority key id",
        );
    }

    #[test]
    fn entry_limits_are_enforced() {
        use std::fmt::Write;
        let mut rules = String::new();
        for i in 0..257 {
            writeln!(rules, "[[rule]]\nname = \"r{i}\"\nexpr = \"true\"").unwrap();
        }
        one(&with(&rules), "more than 256 entries");
    }

    #[test]
    fn expressions_are_parsed_and_checked_with_positions() {
        let parse = one(
            &with("[[rule]]\nname = \"a\"\nexpr = 'change.empty &&'\n"),
            "",
        );
        assert_eq!(parse.rule, "a");
        assert_eq!(parse.field, "expr");
        assert_eq!(parse.line, 6);
        let unknown = one(
            &with("[[rule]]\nname = \"a\"\nexpr = 'chnage.paths.size() > 0'\n"),
            "unknown variable `chnage`",
        );
        assert_eq!((unknown.line, unknown.column), (6, 9));
        let field = one(
            &with("[[rule]]\nname = \"a\"\nexpr = \"change.empty || change.pahts == []\"\n"),
            "no field `pahts`",
        );
        // The select node's offset, through a basic string's quotes.
        assert_eq!(field.line, 6);
        assert!(field.column > 9, "{field:?}");
        let escaped = one(
            &with("[[rule]]\nname = \"a\"\nexpr = \"'\\u00e9' == 'x' && nope\"\n"),
            "unknown variable `nope`",
        );
        assert_eq!(escaped.column, 28, "{escaped:?}");
        one(
            &with("[[rule]]\nname = \"a\"\nexpr = 'e.fresh'\n"),
            "unknown variable `e`",
        );
        one(
            &with("[attestors.ci]\nidentities = [\"a\"]\nwhen = 'groups.all(g, true)'\n"),
            "over a map",
        );
        let deep = format!(
            "[[rule]]\nname = \"a\"\nexpr = '{}true{}'\n",
            "(".repeat(49),
            ")".repeat(49)
        );
        one(&with(&deep), "");
        let long = format!(
            "[[rule]]\nname = \"a\"\nexpr = '{}'\n",
            vec!["change.empty"; 700].join(" || ")
        );
        one(&with(&long), "bytes; an expression is at most");
        let nodes = format!(
            "[[rule]]\nname = \"a\"\nexpr = '{}'\n",
            vec!["true"; 600].join(" || ")
        );
        one(&with(&nodes), "nodes");
    }

    #[test]
    fn every_problem_is_reported() {
        let text = with(
            "[[rule]]\nname = \"a\"\nexpr = 'chnage.x'\n[[rule]]\nname = \"b\"\nexpr = 'nope()'\n[attestors.x]\ngroups = [\"g\"]\n",
        );
        let found = errors(&text);
        assert!(found.len() >= 3, "{found:#?}");
    }

    #[test]
    fn the_history_table() {
        let defaults = Policy::load(with("").as_bytes()).unwrap();
        assert_eq!(*defaults.history(), HistorySettings::default());
        assert!(!defaults.history().summarized());
        let bare = Policy::load(with("[history]\n").as_bytes()).unwrap();
        assert!(bare.history().summarized());
        assert_eq!(bare.history().trailers, HistorySettings::DEFAULT_TRAILERS);
        let set = Policy::load(
            with("[history]\nmessage = \"summary\"\ntrailers = [\"signoffs\", \"change\", \"agents\"]\n")
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            set.history().trailers,
            [TrailerSet::Change, TrailerSet::Agents, TrailerSet::Signoffs]
        );
        let none = Policy::load(with("[history]\ntrailers = []\n").as_bytes()).unwrap();
        assert!(none.history().summarized());
        assert_eq!(none.history().trailers, [] as [TrailerSet; 0]);
        let keep = Policy::load(with("[history]\nmessage = \"keep\"\n").as_bytes()).unwrap();
        assert_eq!(keep.history().message, Message::Keep);
        assert_eq!(keep.history().trailers, [] as [TrailerSet; 0]);
        one(
            &with("[history]\nmessage = \"squash\"\n"),
            "is not summary or keep",
        );
        one(
            &with("[history]\nmessage = \"keep\"\ntrailers = [\"change\"]\n"),
            "only with message",
        );
        one(
            &with("[history]\ntrailers = [\"change\", \"change\"]\n"),
            "named twice",
        );
        one(
            &with("[history]\ntrailers = [\"authors\"]\n"),
            "is not a trailer set",
        );
        one(&with("[history]\nsquash = \"stack\"\n"), "unknown field");
    }

    #[test]
    fn the_landing_table() {
        let defaults = Policy::load(with("").as_bytes()).unwrap();
        let landing = defaults.landing();
        assert_eq!(landing.checks, Checks::Batch);
        assert_eq!(landing.batch_max, DEFAULT_BATCH_MAX);
        assert_eq!(landing.batch_wait, std::time::Duration::ZERO);
        assert!(landing.alone(["reef-policy.toml"]));
        assert!(landing.alone(["Reef-Checks.toml"]));
        assert!(!landing.alone(["src/lib.rs"]));
        let set = Policy::load(
            with(
                "[landing]\nchecks = \"proposal\"\nbatch_max = 1\nbatch_wait = \"90s\"\nalone = [\"migrations/**\"]\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let landing = set.landing();
        assert_eq!(landing.checks, Checks::Proposal);
        assert_eq!(landing.batch_max, 1);
        assert_eq!(landing.batch_wait, std::time::Duration::from_secs(90));
        assert!(landing.alone(["src/a.rs", "migrations/0001.sql"]));
        one(
            &with("[landing]\nchecks = \"never\"\n"),
            "is not batch or proposal",
        );
        one(&with("[landing]\nbatch_max = 33\n"), "is not from 1 to 32");
        one(&with("[landing]\nbatch_max = 0\n"), "is not from 1 to 32");
        one(
            &with("[landing]\nbatch_wait = \"11m\"\n"),
            "is not a duration",
        );
        one(
            &with("[landing]\nbatch_wait = \"soon\"\n"),
            "is not a duration",
        );
        assert!(!landing.automatic);
        let automatic = Policy::load(with("[landing]\nautomatic = true\n").as_bytes()).unwrap();
        assert!(automatic.landing().automatic);
        one(
            &with("[landing]\nautomatic = \"yes\"\n"),
            "is not true or false",
        );
        one(
            &with("[landing]\nautomatic_later = true\n"),
            "unknown field",
        );
        assert_eq!(landing.push, None);
        let pushing = Policy::load(with("[landing]\npush = \"origin\"\n").as_bytes()).unwrap();
        assert_eq!(pushing.landing().push.as_deref(), Some("origin"));
        for bad in [
            "https://github.com/a/b.git",
            "git@github.com:a/b",
            "git",
            "-x",
            "",
            "a b",
        ] {
            one(
                &with(&format!("[landing]\npush = {bad:?}\n")),
                "is not a git remote's name",
            );
        }
        one(&with("[landing]\nalone = [\"a/[\"]\n"), "pattern \"a/[\"");
    }

    #[test]
    fn the_priority_table() {
        let defaults = Policy::load(with("").as_bytes()).unwrap();
        assert_eq!(defaults.priority.human, DEFAULT_HUMAN_PRIORITY);
        assert!(defaults.priority.rules.is_empty());
        let loaded = Policy::load(
            with(
                "[priority]\nhuman = 50\n\
                 [[priority.rule]]\npaths = [\"hot/**\"]\nexcept = [\"hot/README.md\"]\nadd = 50\n\
                 [[priority.rule]]\nwhen = '!change.description.startsWith(\"wip\")'\nadd = -10\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(loaded.priority.human, 50);
        assert_eq!(loaded.priority.rules.len(), 2);
        assert_eq!(loaded.priority.rules[0].add, 50);
        assert!(loaded.priority.rules[0].when.is_none());
        assert_eq!(loaded.priority.rules[1].add, -10);
        assert!(loaded.priority.rules[1].when.is_some());
        let human_under = one(&with("[priority]\nhuman = -1\n"), "is not from 0 to 1000");
        assert_eq!(
            (human_under.rule.as_str(), human_under.field.as_str()),
            ("priority", "human")
        );
        assert!(human_under.line > 0 && human_under.column > 0);
        let human_over = one(&with("[priority]\nhuman = 1001\n"), "is not from 0 to 1000");
        assert!(human_over.line > 0 && human_over.column > 0);
        let add_over = one(
            &with("[priority]\n[[priority.rule]]\nadd = 1001\n"),
            "is not from -1000 to 1000",
        );
        assert_eq!(
            (add_over.rule.as_str(), add_over.field.as_str()),
            ("priority.rule[0]", "add")
        );
        assert!(add_over.line > 0 && add_over.column > 0);
        assert_eq!(
            one(
                &with("[priority]\n[[priority.rule]]\npaths = [\"a\"]\n"),
                "missing field `add`"
            )
            .message,
            "missing field `add`"
        );
        one(&with("[priority]\nhuman = 1\nrank = 2\n"), "unknown field");
        one(
            &with("[priority]\n[[priority.rule]]\nwhen = 'conflict.tier == \"ask\"'\nadd = 1\n"),
            "unknown variable `conflict`",
        );
        let reading = Policy::load(
            with("[priority]\n[[priority.rule]]\nwhen = 'landing.rebased'\nadd = 1\n").as_bytes(),
        )
        .unwrap();
        assert!(reading.reads_destination());
    }

    #[test]
    fn the_budgets_table() {
        let defaults = Policy::load(with("").as_bytes()).unwrap();
        assert!(defaults.budgets().is_none());
        let loaded = Policy::load(
            with(
                "[budgets]\nproposal = \"2h\"\nagent = \"8h\"\nrepository = \"24h\"\npresence = \"user_verified\"\n[passkeys]\nalice = [{ fingerprint = \"3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f\", origin = \"http://reef.localhost:17333\" }]\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let budgets = loaded.budgets().expect("the [budgets] table");
        assert_eq!(budgets.proposal, Some(std::time::Duration::from_hours(2)));
        assert_eq!(budgets.agent, Some(std::time::Duration::from_hours(8)));
        assert_eq!(
            budgets.repository,
            Some(std::time::Duration::from_hours(24))
        );
        assert_eq!(budgets.presence, Presence::UserVerified);
        assert!(
            loaded
                .warnings()
                .iter()
                .all(|warning| warning.rule != "budgets")
        );

        let out_of_range = one(
            &with("[budgets]\nproposal = \"0m\"\n"),
            "is not a duration from \"1m\" to \"1000h\"",
        );
        assert_eq!(
            (out_of_range.rule.as_str(), out_of_range.field.as_str()),
            ("budgets", "proposal")
        );
        assert!(out_of_range.line > 0 && out_of_range.column > 0);
        one(
            &with("[budgets]\nproposal = \"1001h\"\n"),
            "is not a duration from \"1m\" to \"1000h\"",
        );
        one(
            &with("[budgets]\nagent = \"soon\"\n"),
            "is not a duration from \"1m\" to \"1000h\"",
        );
        one(
            &with("[budgets]\npresence = \"maybe\"\n"),
            "is not a presence",
        );
        one(&with("[budgets]\nlimit = \"1h\"\n"), "unknown field");
        one(
            &with("[landing]\nbatch_wait = \"1h\"\n"),
            "is not a duration from \"0s\" to \"10m\"",
        );

        let empty = Policy::load(with("[budgets]\n").as_bytes()).unwrap();
        assert!(empty.warnings().iter().any(|warning| {
            warning
                .message
                .contains("[budgets] sets no cap: name proposal, agent or repository")
        }));
        let proposal_checks = Policy::load(
            with("[budgets]\nproposal = \"2h\"\n[landing]\nchecks = \"proposal\"\n").as_bytes(),
        )
        .unwrap();
        assert!(
            proposal_checks
                .warnings()
                .iter()
                .any(|warning| warning.message.contains("these caps do nothing"))
        );
    }

    #[test]
    fn the_earlier_transfer_table() {
        let table = r#"
[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "checks"
kinds = ["lint", "test"]
attestors = ["ci"]

[[signoff]]
name = "review"
paths = ["**"]
identities = ["bob", "dave"]

[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff", "lint"]
unchanged = ["CODEOWNERS"]

[[transfer]]
name = "docs-only"
from = "earlier"
kinds = ["test"]
ignore = ["**/*.md"]
"#;
        let loaded = Policy::load(with(table).as_bytes()).unwrap();
        assert_eq!(loaded.warnings(), []);
        assert!(loaded.has_earlier());
        assert!(!loaded.has_transfers());
        assert!(!loaded.transfer_watches("CODEOWNERS"));
        let rebased = crate::input::Earlier {
            tree: "c1".to_owned(),
            complete: true,
            ..crate::input::Earlier::default()
        };
        assert_eq!(
            loaded.earlier_kinds_for(&rebased),
            ["lint", "signoff", "test"]
        );
        let docs = crate::input::Earlier {
            edited: vec!["README.md".to_owned()],
            edited_total: 1,
            ..rebased.clone()
        };
        assert_eq!(loaded.earlier_kinds_for(&docs), ["test"]);
        let unread = crate::input::Earlier {
            complete: false,
            ..rebased.clone()
        };
        assert_eq!(loaded.earlier_kinds_for(&unread), Vec::<String>::new());
        assert!(loaded.earlier_watches_any());
        let ((edited, edited_total), (moved, moved_total)) = loaded.earlier_offer(
            ["b".to_owned(), "a".to_owned()],
            ["src/lib.rs".to_owned(), "codeowners".to_owned()],
        );
        assert_eq!(
            (edited, edited_total),
            (vec!["a".to_owned(), "b".to_owned()], 2)
        );
        assert_eq!((moved, moved_total), (vec!["codeowners".to_owned()], 1));
        let generated = Policy::load(
            with("[[transfer]]\nname = \"cheap\"\nfrom = \"earlier\"\nkinds = [\"signoff\"]\nunchanged = [\"gen/**\"]\n")
                .as_bytes(),
        )
        .unwrap();
        let ((edited, edited_total), (moved, moved_total)) = generated.earlier_offer(
            (0..1_500).map(|n| format!("e{n:04}")),
            (0..1_200)
                .map(|n| format!("gen/{n:04}"))
                .chain(["src/lib.rs".to_owned()]),
        );
        assert_eq!(
            (edited.len(), edited_total),
            (crate::MAX_OVERLAP_PATHS, 1_500)
        );
        assert_eq!(edited[0], "e0000");
        assert_eq!(
            (moved.len(), moved_total),
            (crate::MAX_OVERLAP_PATHS, 1_200)
        );
        assert_eq!(moved[0], "gen/0000");
        let plain = Policy::load(with("").as_bytes()).unwrap();
        assert!(!plain.has_earlier());
        assert!(!plain.earlier_watches_any());

        one(
            &with("[[transfer]]\nname = \"cheap\"\nfrom = \"later\"\nkinds = [\"lint\"]\n"),
            "from must be",
        );
        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = [\"lint\"]\nignore = [\"**/*.md\"]\n"),
            "applies only to",
        );
        let refused = one(
            &with(
                "[[transfer]]\nname = \"cheap\"\nfrom = \"earlier\"\nkinds = [\"signoff\"]\nignore = [\"**/*.md\"]\n",
            ),
            "cannot have ignore",
        );
        assert_eq!(refused.field, "kinds");
        one(
            &with(
                "[[transfer]]\nname = \"cheap\"\nfrom = \"earlier\"\nkinds = [\"lint\"]\nignore = [\"/x\"]\n",
            ),
            "pattern \"/x\"",
        );

        let unused = Policy::load(
            with("[[transfer]]\nname = \"cheap\"\nfrom = \"earlier\"\nkinds = [\"lnit\", \"signoff\"]\n")
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            unused
                .warnings()
                .iter()
                .map(|warning| warning.message.as_str())
                .collect::<Vec<_>>(),
            [
                "no [[require]] or sign-off rule counts kind \"lnit\": this rule carries nothing",
                "no [[require]] or sign-off rule counts kind \"signoff\": this rule carries nothing"
            ]
        );
        let proposal = Policy::load(
            with("[landing]\nchecks = \"proposal\"\n[[signoff]]\nname = \"review\"\npaths = [\"**\"]\nidentities = [\"bob\"]\n[[transfer]]\nname = \"cheap\"\nfrom = \"earlier\"\nkinds = [\"signoff\"]\n")
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(proposal.warnings(), []);
    }

    #[test]
    fn the_transfer_table() {
        let table = r#"
[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "checks"
kinds = ["lint", "fmt"]
attestors = ["ci"]

[[transfer]]
name = "cheap"
kinds = ["lint"]

[[transfer]]
name = "format"
kinds = ["fmt"]
unchanged = ["rustfmt.toml"]
"#;
        let loaded = Policy::load(with(table).as_bytes()).unwrap();
        assert_eq!(loaded.transfers.len(), 2);
        assert!(loaded.has_transfers());
        assert!(loaded.transfer_watches("RUSTFMT.toml"));
        assert!(!loaded.transfer_watches("src/lib.rs"));

        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = []\n"),
            "is empty",
        );
        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = [\"signoff\"]\n"),
            "is a sign-off kind",
        );
        one(
            &with(
                "[[signoff]]\nname = \"review-area\"\npaths = [\"docs/**\"]\nidentities = [\"alice\"]\nkinds = [\"review\"]\n\
                 [[transfer]]\nname = \"cheap\"\nkinds = [\"review\"]\n",
            ),
            "is a sign-off kind",
        );
        one(
            &with(
                "[[require]]\nname = \"checks\"\nkinds = [\"lint\"]\nattestors = []\n\
                 [[transfer]]\nname = \"checks\"\nkinds = [\"lint\"]\n",
            ),
            "a second rule named",
        );
        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = [\"lint\"]\nunchanged = [\"/x\"]\n"),
            "pattern \"/x\"",
        );
        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = [\"lint\"]\ntargets = [\"a\"]\n"),
            "unknown field",
        );
        one(
            &with("[[transfer]]\nname = \"cheap\"\nkinds = [\"lint\"]\nwhen = 'e.kind == \"x\"'\n"),
            "unknown variable `e`",
        );

        let unrequired =
            Policy::load(with("[[transfer]]\nname = \"cheap\"\nkinds = [\"lnit\"]\n").as_bytes())
                .unwrap();
        assert!(
            unrequired.warnings().iter().any(|warning| warning
                .message
                .contains("no [[require]] names kind \"lnit\"")),
            "{:#?}",
            unrequired.warnings()
        );
        let proposal = Policy::load(
            with("[landing]\nchecks = \"proposal\"\n[[transfer]]\nname = \"cheap\"\nkinds = [\"lint\"]\n")
                .as_bytes(),
        )
        .unwrap();
        assert!(
            proposal.warnings().iter().any(|warning| warning
                .message
                .contains("checks = \"proposal\" does not judge")),
            "{:#?}",
            proposal.warnings()
        );
    }

    #[test]
    fn the_targets_table() {
        let table = r#"
[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]
"#;
        let loaded = Policy::load(with(table).as_bytes()).unwrap();
        assert!(loaded.has_targets());
        let patterns: Vec<(&str, Vec<String>)> = loaded
            .target_patterns()
            .map(|(kind, patterns)| (kind, patterns.to_vec()))
            .collect();
        assert_eq!(patterns, [("test", vec!["crates/*/Cargo.toml".to_owned()])]);
        assert_eq!(loaded.target_kinds_of("CRATES/a/cargo.toml"), ["test"]);
        assert_eq!(
            loaded.target_kinds_of("crates/a/src/lib.rs"),
            Vec::<&str>::new()
        );
        assert_eq!(loaded.warnings(), []);

        one(
            &with("[targets]\nTest = [\"x/Cargo.toml\"]\n"),
            "is not an evidence kind",
        );
        one(
            &with("[targets]\ntest = []\n"),
            "is empty; name at least one pattern",
        );
        one(&with("[targets]\ntest = [\"/x\"]\n"), "pattern \"/x\"");
        one(
            &with("[targets]\ntest = [\"crates/**\"]\n"),
            "names no file",
        );
        one(&with("[targets]\ntest = [\"crates/\"]\n"), "names no file");
        one(
            &with("[targets]\nsignoff = [\"x/Cargo.toml\"]\n"),
            "is a sign-off kind",
        );
        one(
            &with(
                "[[signoff]]\nname = \"review-area\"\npaths = [\"docs/**\"]\nidentities = [\"alice\"]\nkinds = [\"review\"]\n\
                 [targets]\nreview = [\"x/Cargo.toml\"]\n",
            ),
            "is a sign-off kind",
        );
        let mut many = String::from("[targets]\n");
        for index in 0..65 {
            let _ = writeln!(many, "kind{index} = [\"x{index}/Cargo.toml\"]");
        }
        one(&with(&many), "65 kinds; [targets] has at most 64");

        let unrequired =
            Policy::load(with("[targets]\ntset = [\"x/Cargo.toml\"]\n").as_bytes()).unwrap();
        assert!(
            unrequired.warnings().iter().any(|warning| warning
                .message
                .contains("no [[require]] names kind \"tset\": its targets are never required")),
            "{:#?}",
            unrequired.warnings()
        );
    }

    fn refusal(extra: &str) -> Option<Vec<Diagnostic>> {
        Policy::load(with(extra).as_bytes()).err()
    }

    fn budget_refused(rule: &str, field: &str, line: u32, column: u32) -> Vec<Diagnostic> {
        vec![Diagnostic {
            rule: rule.to_owned(),
            field: field.to_owned(),
            line,
            column,
            message: "\"budget\" is a person's raise of a spending budget, not a check's evidence"
                .to_owned(),
        }]
    }

    #[test]
    fn a_require_rule_cannot_name_the_budget_kind() {
        let found = refusal(
            "[attestors.ci]\nidentities = [\"ci-main\"]\nidentity_kinds = [\"ci\"]\n\
             [[require]]\nname = \"tests\"\nkinds = [\"test\", \"budget\"]\nattestors = [\"ci\"]\n",
        );
        assert_eq!(found, Some(budget_refused("tests", "kinds", 9, 18)));
    }

    #[test]
    fn targets_cannot_name_the_budget_kind() {
        let found = refusal("[targets]\nbudget = [\"x/Cargo.toml\"]\n");
        assert_eq!(found, Some(budget_refused("targets.budget", "", 5, 10)));
    }

    #[test]
    fn a_transfer_rule_cannot_name_the_budget_kind() {
        let found = ["submitted", "earlier", "unaffected"].map(|from| {
            refusal(&format!(
                "[[transfer]]\nname = \"cheap\"\nfrom = \"{from}\"\nkinds = [\"budget\"]\n"
            ))
        });
        let wanted = [(); 3].map(|()| Some(budget_refused("cheap", "kinds", 7, 10)));
        assert_eq!(found, wanted);
    }

    fn budget_sign_off_refused(rule: &str, line: u32, column: u32) -> Vec<Diagnostic> {
        vec![Diagnostic {
            rule: rule.to_owned(),
            field: "kinds".to_owned(),
            line,
            column,
            message: "\"budget\" is a person's raise of a spending budget, not a sign-off"
                .to_owned(),
        }]
    }

    #[test]
    fn a_signoff_rule_cannot_name_the_budget_kind() {
        let found = refusal(
            "[[signoff]]\nname = \"review\"\nidentities = [\"alice\"]\nkinds = [\"signoff\", \"budget\"]\n",
        );
        assert_eq!(found, Some(budget_sign_off_refused("review", 7, 21)));
    }

    #[test]
    fn an_independent_tests_sign_off_cannot_name_the_budget_kind() {
        let found = refusal(
            "[[independent_tests]]\nname = \"core\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\nkinds = [\"budget\"]\n",
        );
        assert_eq!(found, Some(budget_sign_off_refused("core", 8, 10)));
    }

    #[test]
    fn target_dirs_and_target_dir() {
        let dirs = |patterns: &[&str]| {
            let mut table = String::from("[targets]\ntest = [");
            table.push_str(
                &patterns
                    .iter()
                    .map(|pattern| format!("{pattern:?}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            table.push_str("]\n");
            Policy::load(with(&table).as_bytes()).unwrap().target_dirs()
        };
        assert_eq!(dirs(&["crates/*/Cargo.toml"]), ["crates"]);
        assert_eq!(dirs(&["svc/API/**/go.mod"]), ["svc/api"]);
        assert_eq!(dirs(&["a/b/c.toml"]), ["a/b"]);
        assert_eq!(dirs(&["Cargo.toml"]), [""]);
        assert_eq!(dirs(&["**/BUILD"]), [""]);
        assert_eq!(
            dirs(&["crates/*/Cargo.toml", "tools/*/Cargo.toml"]),
            ["crates", "tools"]
        );
        assert_eq!(target_dir("crates/a/Cargo.toml"), "crates/a");
        assert_eq!(target_dir("Cargo.toml"), ".");
    }

    #[test]
    fn offered_changes_keeps_owned_and_watched_paths() {
        let policy = Policy::load(
            with(
                "[[transfer]]\nname = \"format\"\nkinds = [\"fmt\"]\nunchanged = [\"config/**\"]\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let own = vec!["src/lib.rs".to_owned(), "README.md".to_owned()];
        let differing = ["config/lint.toml", "src/lib.rs", "docs/x.md", "README.md"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let (changed, total) = policy.offered_changes(&own, differing);
        assert_eq!(changed, ["README.md", "config/lint.toml", "src/lib.rs"]);
        assert_eq!(total, 3);

        let (changed, total) =
            policy.offered_changes(&["SRC/Lib.rs".to_owned()], vec!["src/lib.rs".to_owned()]);
        assert_eq!(changed, ["src/lib.rs"]);
        assert_eq!(total, 1);

        let many: Vec<String> = (0..=crate::MAX_OVERLAP_PATHS)
            .map(|index| format!("src/{index}.rs"))
            .collect();
        let (changed, total) = policy.offered_changes(&many, many.clone());
        assert_eq!(changed.len(), crate::MAX_OVERLAP_PATHS);
        assert_eq!(total, i64::try_from(many.len()).unwrap());
    }

    #[test]
    fn reads_destination() {
        assert!(
            !Policy::load(crate::starter("o").as_bytes())
                .unwrap()
                .reads_destination()
        );
        let landing = "[[rule]]\nname = \"ff\"\nexpr = '!landing.rebased'\n";
        assert!(
            Policy::load(with(landing).as_bytes())
                .unwrap()
                .reads_destination()
        );
        let batch = "[[rule]]\nname = \"small\"\nexpr = 'batch.size <= 4'\n";
        assert!(
            Policy::load(with(batch).as_bytes())
                .unwrap()
                .reads_destination()
        );
        let change = "[[rule]]\nname = \"desc\"\nexpr = 'change.description != \"\"'\n";
        assert!(
            !Policy::load(with(change).as_bytes())
                .unwrap()
                .reads_destination()
        );
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0s"), Some(std::time::Duration::ZERO));
        assert_eq!(
            parse_duration("250ms"),
            Some(std::time::Duration::from_millis(250))
        );
        assert_eq!(
            parse_duration("10m"),
            Some(std::time::Duration::from_mins(10))
        );
        assert_eq!(
            parse_duration("2h"),
            Some(std::time::Duration::from_hours(2))
        );
        assert_eq!(parse_duration("s"), None);
        assert_eq!(parse_duration("5d"), None);
        assert_eq!(parse_duration("-1s"), None);
    }
}
