//! Behavioral diffs (R3.22, ADR 0105): a `behavioral-diff` pair runs the
//! `test` checks that declare a report on the job's base tree and on its
//! tree, each with its own declarations, and signs one object whose
//! predicate's `behavior` counts how the tests' outcomes changed.
//!
//! | Case | Result | Counts |
//! | --- | --- | --- |
//! | both trees gave outcomes, and a test fails on the tree that did not on the base | `fail` | the diff |
//! | both trees gave outcomes, and no such test | `pass` | the diff |
//! | the tree's check failed and left no usable report: it does not build | `fail` | zero |
//! | no base; no check matched; the base gave no outcomes; a check stopped or never started; a report missing or refused after exit 0 | `error` | zero |
//!
//! The base tree's outcomes are kept in `<work>/outcomes/` ([`OutcomeCache`])
//! under a key of everything that decides them ([`cache_key`]), so every
//! proposal on the same parent runs the base once.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use reef_api::v1;
use reef_evidence::{
    Artifact, Behavior, Claim, Envelope, Invalid, Outcome, SigningKey, TestChange, TestState,
    TreeDigest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Config, Network};
use crate::declare::{self, PairPlan, TreeChecks};
use crate::job::{Runner, Side, Step, lost_claim, upload};
use crate::junit::{self, Outcomes};
use crate::materialize::{self, MaterializeError};
use crate::result::{self, CheckRun};
use crate::run::Ended;
use crate::sandbox::Backend;

/// The artifact that lists every changed test.
pub const ARTIFACT: &str = "behavioral-diff.json";

/// Its media type.
pub const MEDIA_TYPE: &str = "application/vnd.reef.behavioral-diff+json";

/// How old a file in `<work>/outcomes/` that is no entry must be before
/// eviction removes it: a write that never finished.
const LEFT_BEHIND: std::time::Duration = std::time::Duration::from_hours(1);

/// The largest base outcome kept: 8 MiB of JSON.
pub const MAX_KEPT_BYTES: u64 = 8 << 20;

/// How each test's state changed from `base` to `tree`: every test of
/// either in exactly one count, and `changes` holding every changed test,
/// newly failing first, then removed, newly skipped, newly passing and
/// added, by name within each. `base_tree` is empty; the caller sets it.
pub fn diff(base: &Outcomes, tree: &Outcomes) -> Behavior {
    let names: BTreeSet<&String> = base.keys().chain(tree.keys()).collect();
    let mut by_category: [Vec<TestChange>; 5] = Default::default();
    let mut unchanged = 0usize;
    for name in names {
        let before = base.get(name).copied().unwrap_or(TestState::Absent);
        let after = tree.get(name).copied().unwrap_or(TestState::Absent);
        if before == after {
            unchanged += 1;
            continue;
        }
        let category = match (before, after) {
            (_, TestState::Absent) => 1,
            (TestState::Absent, _) => 4,
            (_, TestState::Fail) => 0,
            (_, TestState::Skip) => 2,
            (_, TestState::Pass) => 3,
        };
        by_category[category].push(TestChange {
            test: name.clone(),
            before,
            after,
        });
    }
    let [newly_failing, removed, newly_skipped, newly_passing, added] =
        by_category.each_ref().map(Vec::len);
    let changes: Vec<TestChange> = by_category.into_iter().flatten().collect();
    Behavior {
        base_tree: String::new(),
        tests: count(tree.len()),
        base_tests: count(base.len()),
        newly_failing: count(newly_failing),
        newly_passing: count(newly_passing),
        newly_skipped: count(newly_skipped),
        added: count(added),
        removed: count(removed),
        unchanged: count(unchanged),
        changes_total: count(changes.len()),
        changes,
        unknown: std::collections::BTreeMap::new(),
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// `full` as the predicate carries it: the first
/// [`reef_evidence::MAX_LISTED_CHANGES`] changes, each named as
/// [`listed_name`] gives, a name listed once.
pub fn listed(full: &Behavior) -> Behavior {
    let mut names = HashSet::new();
    let changes = full
        .changes
        .iter()
        .filter_map(|change| {
            let test = listed_name(&change.test);
            names.insert(test.clone()).then_some(TestChange {
                test,
                before: change.before,
                after: change.after,
            })
        })
        .take(reef_evidence::MAX_LISTED_CHANGES)
        .collect();
    Behavior {
        base_tree: full.base_tree.clone(),
        tests: full.tests,
        base_tests: full.base_tests,
        newly_failing: full.newly_failing,
        newly_passing: full.newly_passing,
        newly_skipped: full.newly_skipped,
        added: full.added,
        removed: full.removed,
        unchanged: full.unchanged,
        changes,
        changes_total: full.changes_total,
        unknown: full.unknown.clone(),
    }
}

/// A test's name as the predicate lists it. A name every reader accepts
/// (1 to [`reef_evidence::MAX_TEST_NAME_BYTES`] bytes, no control
/// characters) is kept; any other has its control characters replaced, is
/// cut, and ends in `…` and 16 hex digits of its SHA-256, so two tests never
/// list alike and the full name is still found in the artifact.
pub fn listed_name(test: &str) -> String {
    if !test.is_empty()
        && test.len() <= reef_evidence::MAX_TEST_NAME_BYTES
        && !test.chars().any(char::is_control)
    {
        return test.to_owned();
    }
    let mark = format!("…{}", &reef_evidence::sha256_hex(test.as_bytes())[..16]);
    let clean: String = test
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect();
    let mut name = result::truncate(&clean, reef_evidence::MAX_TEST_NAME_BYTES - mark.len());
    name.push_str(&mark);
    name
}

/// A full diff's result: `fail` when a test fails on the tree that did not
/// on the base (newly failing, or added failing), else `pass`.
pub fn verdict(full: &Behavior) -> Outcome {
    if full.changes.iter().any(|c| c.after == TestState::Fail) {
        Outcome::Fail
    } else {
        Outcome::Pass
    }
}

/// `claim` with `behavior`, signed by `key`. When the envelope would be
/// over [`reef_evidence::MAX_ENVELOPE_BYTES`], the last listed change is
/// dropped until it fits: a long list never costs a pair its evidence.
pub fn sign(
    claim: &Claim,
    tree: &TreeDigest,
    behavior: Option<&Behavior>,
    key: &SigningKey,
) -> Result<Envelope, Invalid> {
    let mut behavior = behavior.cloned();
    loop {
        let envelope = claim.sign_with(tree, behavior.as_ref(), key)?;
        match &mut behavior {
            Some(listed)
                if !listed.changes.is_empty()
                    && envelope.to_bytes().len() > reef_evidence::MAX_ENVELOPE_BYTES =>
            {
                listed.changes.pop();
            }
            _ => return Ok(envelope),
        }
    }
}

/// The key a base tree's outcomes are kept under: SHA-256 of what decides
/// them besides the base tree's own files. The executor's version, the
/// repository, the base tree (which fixes its `reef-checks.toml`), the
/// pair's target, the declarations of the executor's own `test` checks
/// with a report, whether repository checks are read, the target pattern,
/// the sandbox's kind, the `[sandbox]` section (the network cap, the
/// variables and paths a check gets), and the values a check takes from
/// the executor's environment.
pub fn cache_key(
    config: &Config,
    sandbox: &str,
    repo: &str,
    base_tree: &str,
    target: Option<&str>,
) -> String {
    let declarations: Vec<&str> = config
        .checks
        .iter()
        .filter(|c| c.reports_tests())
        .map(|c| c.declaration.as_str())
        .collect();
    let canonical = json!({
        "executor": crate::VERSION,
        "repo": repo,
        "base_tree": base_tree,
        "target": target,
        "declarations": declarations,
        "repository_checks": config.repository.checks,
        "target_pattern": config.target_pattern.as_str(),
        "sandbox": sandbox,
        "sandbox_section": config.sandbox,
        "environment": environment(config),
    });
    reef_evidence::sha256_hex(canonical.to_string().as_bytes())
}

/// The values a check gets from the executor's own environment: `PATH`,
/// `LANG`, `LC_ALL`, `TZ` and the `[sandbox] pass_env` variables.
fn environment(config: &Config) -> Vec<(String, Option<String>)> {
    ["PATH", "LANG", "LC_ALL", "TZ"]
        .into_iter()
        .map(str::to_owned)
        .chain(config.sandbox.pass_env.iter().cloned())
        .map(|name| {
            let value = std::env::var_os(&name).map(|v| v.to_string_lossy().into_owned());
            (name, value)
        })
        .collect()
}

/// A complete base run, as kept: each test's state, and the checks that
/// gave them as the annotations name them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaseRun {
    /// Each test and its state.
    pub outcomes: Outcomes,
    /// Each check that ran, as the annotations' `checks` lists it.
    pub checks: Vec<Value>,
    /// The base tree's `reef-checks.toml` digest, when one of its checks
    /// ran.
    pub repository_checks: Option<String>,
}

/// Why an executor in `backend` claims no `behavioral-diff` job, or `None`
/// when it claims them. Only a sandbox that ends every process a check
/// starts ([`Backend::contains_processes`]) claims them: elsewhere a
/// process the job's tree leaves behind can outlive its check and fail a
/// later base run, so another change's break reads as unchanged (S-341).
/// Seatbelt contains a check's processes by its mark
/// ([`crate::sandbox::Mark`]) when the start-up self-check says the mark
/// works, and fails closed when it does not; `none` contains nothing.
pub fn not_claimed(backend: &Backend) -> Option<String> {
    (!backend.contains_processes()).then(|| {
        format!(
            "sandbox {} cannot end every process a check starts, so one the tree leaves behind could change a later base run",
            backend.kind()
        )
    })
}

/// Base outcomes kept in `<work>/outcomes/<key>.json`, which no check can
/// read: at most `[run] base_outcomes`, and none in a sandbox that cannot
/// contain a check's processes, where one the tree's code left could have
/// changed the base run (S-341). Seatbelt contains them by its mark;
/// `none` keeps none.
#[derive(Clone)]
pub struct OutcomeCache {
    dir: PathBuf,
    bound: usize,
}

impl OutcomeCache {
    /// The cache of `config`'s work directory, for checks in `backend`.
    pub fn new(config: &Config, backend: &Backend) -> OutcomeCache {
        OutcomeCache {
            dir: config.work_dir.join("outcomes"),
            bound: if backend.contains_processes() {
                config.run.base_outcomes
            } else {
                0
            },
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// The run kept under `key`, marked as just used. An entry that does
    /// not read is removed.
    pub fn get(&self, key: &str) -> Option<BaseRun> {
        if self.bound == 0 {
            return None;
        }
        let path = self.path(key);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .ok()?;
        let read = file
            .metadata()
            .ok()
            .filter(|meta| meta.is_file() && meta.len() <= MAX_KEPT_BYTES)
            .and_then(|_| std::io::read_to_string(&file).ok())
            .and_then(|text| serde_json::from_str::<BaseRun>(&text).ok());
        if let Some(run) = read {
            let _ = file.set_modified(SystemTime::now());
            Some(run)
        } else {
            let _ = std::fs::remove_file(&path);
            None
        }
    }

    /// Keeps `run` under `key`: written beside the others and renamed into
    /// place; nothing is kept over [`MAX_KEPT_BYTES`].
    pub fn put(&self, key: &str, run: &BaseRun) -> std::io::Result<()> {
        if self.bound == 0 {
            return Ok(());
        }
        let bytes = serde_json::to_vec(run).map_err(std::io::Error::other)?;
        if bytes.len() as u64 > MAX_KEPT_BYTES {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.persist(self.path(key)).map_err(|error| error.error)?;
        Ok(())
    }

    /// [`OutcomeCache::get`] off the async workers.
    async fn get_async(&self, key: &str) -> Option<BaseRun> {
        let cache = self.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || cache.get(&key))
            .await
            .ok()
            .flatten()
    }

    /// [`OutcomeCache::put`] off the async workers.
    async fn put_async(&self, key: &str, run: &BaseRun) -> std::io::Result<()> {
        let (cache, key, run) = (self.clone(), key.to_owned(), run.clone());
        tokio::task::spawn_blocking(move || cache.put(&key, &run))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Removes the least recently used entries past the bound; how many it
    /// removed. Only `<key>.json` files count: a file another job is still
    /// writing does not, and one left over an hour by a write that never
    /// finished is removed.
    pub fn evict(&self) -> std::io::Result<usize> {
        let bound = self.bound;
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut kept = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified()?;
            if path.extension().is_some_and(|e| e == "json") {
                kept.push((modified, path));
            } else if modified.elapsed().is_ok_and(|age| age > LEFT_BEHIND) {
                // A write a crash or a kill left behind.
                let _ = std::fs::remove_file(path);
            }
        }
        if kept.len() <= bound {
            return Ok(0);
        }
        kept.sort();
        let excess = kept.len() - bound;
        let mut removed = 0;
        for (_, path) in kept.into_iter().take(excess) {
            if std::fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// The most bytes of test ids one tree's reports may hold together: past
/// it the tree gives no verdict, so many reports within their own bounds
/// never add up to gigabytes (S-340).
pub const MAX_TREE_ID_BYTES: usize = 64 << 20;

/// The job's base tree, laid out in its `base/` the first time a pair
/// misses the cache, and its declarations.
#[derive(Default)]
pub(crate) struct BaseTree {
    laid_out: Option<Result<(TreeChecks, &'static str), String>>,
    /// Whether a base run of this job used a `cache = true` check: every
    /// base run shares `base/` and its `HOME`, so none of them is kept.
    cached_check_ran: bool,
}

impl BaseTree {
    /// The base tree's declarations and the hash checks its layout ran,
    /// laying it out (with its own `HOME` and `TMPDIR`) if no pair has yet;
    /// why it could not be, or the step the job ends at when its claim is
    /// lost.
    async fn read(
        &mut self,
        runner: &Runner<'_>,
        spec: &v1::JobSpec,
    ) -> Result<&Result<(TreeChecks, &'static str), String>, Step> {
        let laid_out = match self.laid_out.take() {
            Some(laid_out) => laid_out,
            None => lay_out(runner, spec).await?,
        };
        Ok(self.laid_out.insert(laid_out))
    }
}

/// Lays out the base tree in the job's `base/`, with its own `HOME` and
/// `TMPDIR`: its declarations and the hash checks the layout ran, or why it
/// could not be.
async fn lay_out(
    runner: &Runner<'_>,
    spec: &v1::JobSpec,
) -> Result<Result<(TreeChecks, &'static str), String>, Step> {
    let ctx = runner.ctx;
    let base = v1::JobSpec {
        tree_id: spec.base_tree_id.clone(),
        commit_id: spec.base_commit_id.clone(),
        ..spec.clone()
    };
    let side = Side::base(runner.dir, &spec.base_tree_id);
    let progress = |done: u64, total: u64| {
        runner
            .uplink
            .progress("materialize-base", done, total, "blobs");
    };
    if let Err(error) =
        std::fs::create_dir(&side.home).and_then(|()| std::fs::create_dir(&side.tmp))
    {
        return Ok(Err(format!("the base tree's directories: {error}")));
    }
    match materialize::materialize(
        &ctx.client,
        &runner.job.repo_id,
        &base,
        &side.tree,
        &ctx.cache,
        ctx.config.materialize.verify,
        &progress,
    )
    .await
    {
        Ok(tree) => Ok(Ok((
            TreeChecks::read(&ctx.config, tree.checks_file.as_deref()),
            tree.verify.as_str(),
        ))),
        Err(MaterializeError::Daemon(error)) if lost_claim(&error) => {
            Err(Step::Lost(error.to_string()))
        }
        Err(error) => match runner.stopped() {
            Some(step) => Err(step),
            None => Ok(Err(format!("the base tree {}: {error}", spec.base_tree_id))),
        },
    }
}

/// What one tree's runs say about its tests.
enum Tests {
    /// Every check ended on its own and left a report that parsed: each
    /// test's state, merged across checks.
    Outcomes(Outcomes),
    /// A check failed and left no usable report: the tree does not build.
    NoBuild(String),
    /// No verdict: a check stopped, never started, or ended with an
    /// `error_exit` code; or ended without a failure and without a usable
    /// report; or the reports hold too much.
    NoVerdict(String),
}

/// What `runs` say about their tree's tests; `whose` starts each message
/// (`"the base tree's "` or empty).
async fn tests_of(runs: &[CheckRun], whose: &str) -> Tests {
    let mut merged = Outcomes::new();
    let mut id_bytes = 0usize;
    let mut no_build = None;
    let mut no_verdict = None;
    for run in runs {
        let name = &run.planned.check.name;
        let ended = match &run.ran.ended {
            Ended::Stopped(why) => {
                no_verdict.get_or_insert_with(|| {
                    format!("{whose}check {name} was stopped: {}", why.as_str())
                });
                continue;
            }
            Ended::NotStarted(why) => {
                no_verdict
                    .get_or_insert_with(|| format!("{whose}check {name} did not start: {why}"));
                continue;
            }
            Ended::Exited(code) => format!("exited with {code}"),
            Ended::Signaled(signal) => format!("was killed by signal {signal}"),
        };
        let result = run.result();
        if result == Outcome::Error {
            no_verdict.get_or_insert_with(|| {
                format!("{whose}check {name} {ended}, which its declaration says is no verdict")
            });
            continue;
        }
        let parsed = match &run.report {
            Some(Ok(path)) => read_report(path.clone()).await,
            Some(Err(why)) => Err(why.clone()),
            None => Err("it declares no report".to_owned()),
        };
        match parsed {
            Ok(tests) => {
                for (id, state) in tests {
                    if !merged.contains_key(&id) {
                        id_bytes += id.len();
                    }
                    merged
                        .entry(id)
                        .and_modify(|seen| *seen = junit::worse(*seen, state))
                        .or_insert(state);
                }
                if id_bytes > MAX_TREE_ID_BYTES
                    || merged.len() > reef_evidence::MAX_BEHAVIOR_COUNT as usize
                {
                    let why = format!(
                        "{whose}reports hold {} tests and {id_bytes} bytes of ids; at most {} and {MAX_TREE_ID_BYTES}",
                        merged.len(),
                        reef_evidence::MAX_BEHAVIOR_COUNT
                    );
                    return no_build.map_or(Tests::NoVerdict(why), Tests::NoBuild);
                }
            }
            Err(why) if result == Outcome::Fail => {
                no_build.get_or_insert_with(|| {
                    format!("{whose}check {name} {ended} and left no usable report ({why})")
                });
            }
            Err(why) => {
                no_verdict.get_or_insert_with(|| {
                    format!("{whose}check {name} {ended}; its report: {why}")
                });
            }
        }
    }
    // A tree that does not build is a failure whatever else happened, as a
    // failed check is over an errored one in a summary.
    match (no_build, no_verdict) {
        (Some(why), _) => Tests::NoBuild(why),
        (None, Some(why)) => Tests::NoVerdict(why),
        (None, None) => Tests::Outcomes(merged),
    }
}

async fn read_report(path: PathBuf) -> Result<Outcomes, String> {
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
        junit::parse(&bytes)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// What a behavioral pair has gathered as it runs: the runs on each side,
/// the notes, the annotations' `base`, and whether the wall time ran out.
struct Gathered {
    base_runs: Vec<CheckRun>,
    tree_runs: Vec<CheckRun>,
    notes: Vec<String>,
    base_note: Value,
    budget_hit: bool,
}

/// The base tree's outcomes for `plan`'s pair: kept, or run on the base
/// tree and kept when the run is complete. `None` when there are none
/// (the notes say why); `Err` is the step the job ends at.
async fn base_outcomes(
    runner: &mut Runner<'_>,
    base: &mut BaseTree,
    context: &result::Context,
    spec: &v1::JobSpec,
    plan: &PairPlan,
    gathered: &mut Gathered,
) -> Result<Option<BaseRun>, Step> {
    let ctx = runner.ctx;
    let cache = OutcomeCache::new(&ctx.config, &ctx.backend);
    let key = cache_key(
        &ctx.config,
        ctx.backend.kind(),
        &runner.job.repo_id,
        &spec.base_tree_id,
        plan.pair.target.as_deref(),
    );
    if let Some(kept) = cache.get_async(&key).await {
        gathered.base_note["cached"] = json!(true);
        return Ok(Some(kept));
    }
    let (checks, verify) = match base.read(runner, spec).await? {
        Ok((checks, verify)) => (checks, *verify),
        Err(why) => {
            gathered.notes.push(why.clone());
            return Ok(None);
        }
    };
    let Some(base_plan) =
        declare::plan(&ctx.config, checks, std::slice::from_ref(&plan.pair)).pop()
    else {
        return Ok(None);
    };
    let base_context = result::Context {
        verify,
        repository_checks: checks.digest().map(str::to_owned),
        ..context.clone()
    };
    gathered
        .notes
        .extend(base_plan.note.iter().map(|n| format!("the base tree: {n}")));
    if base_plan.checks.is_empty() {
        return Ok(None);
    }
    let side = Side::base(runner.dir, &spec.base_tree_id);
    let (runs, hit) = runner
        .run_checks(&side, &base_plan, &base_plan.checks)
        .await?;
    gathered.base_runs = runs;
    gathered.budget_hit |= hit;
    base.cached_check_ran |= gathered.base_runs.iter().any(|r| r.planned.check.cache);
    let outcomes = match tests_of(&gathered.base_runs, "the base tree's ").await {
        Tests::Outcomes(outcomes) => outcomes,
        Tests::NoBuild(why) | Tests::NoVerdict(why) => {
            gathered.notes.push(why);
            return Ok(None);
        }
    };
    let annotated = result::annotations(&base_context, &gathered.base_runs, &[]);
    let run = BaseRun {
        outcomes,
        checks: annotated
            .get("checks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        repository_checks: annotated
            .get("repository_checks")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    // A check with a cache shares it with earlier trees' code, so no base
    // run of the job from then on is kept for other jobs; nor is one whose
    // check shared the host's network with other jobs' running checks
    // (S-341).
    let shared_network = gathered
        .base_runs
        .iter()
        .any(|r| r.planned.network == Network::Full);
    if !base.cached_check_ran
        && !shared_network
        && let Err(error) = cache.put_async(&key, &run).await
    {
        tracing::warn!(%error, "keeping a base tree's outcomes");
    }
    Ok(Some(run))
}

/// The objects of one behavioral pair, each with its `behavior`, and
/// whether the wall time ran out during it: the base's outcomes (kept, or
/// run on the base tree), then the tree's run, judged by the table above.
/// `Err` is the step the job ends at.
pub(crate) async fn run_pair(
    runner: &mut Runner<'_>,
    base: &mut BaseTree,
    context: &result::Context,
    spec: &v1::JobSpec,
    plan: &PairPlan,
) -> Result<(Vec<(Claim, Option<Behavior>)>, bool), Step> {
    let base_tree = (!spec.base_tree_id.is_empty()).then_some(spec.base_tree_id.as_str());
    let mut gathered = Gathered {
        base_runs: Vec::new(),
        tree_runs: Vec::new(),
        notes: plan.note.iter().cloned().collect(),
        base_note: json!({
            "tree": spec.base_tree_id,
            "commit": spec.base_commit_id,
            "cached": false,
        }),
        budget_hit: false,
    };
    let (verdict, full) = match base_tree {
        _ if plan.checks.is_empty() => (Outcome::Error, None),
        None => {
            gathered
                .notes
                .push("the job names no base tree to compare against".into());
            (Outcome::Error, None)
        }
        Some(base_tree) => {
            match base_outcomes(runner, base, context, spec, plan, &mut gathered).await? {
                None => (Outcome::Error, None),
                Some(kept) => {
                    gathered.base_note["checks"] = json!(kept.checks);
                    if let Some(digest) = &kept.repository_checks {
                        gathered.base_note["repository_checks"] = json!(digest);
                    }
                    let side = Side::tree(runner.dir, &spec.tree_id);
                    let (runs, hit) = runner.run_checks(&side, plan, &plan.checks).await?;
                    gathered.tree_runs = runs;
                    gathered.budget_hit |= hit;
                    judge(
                        &kept.outcomes,
                        &gathered.tree_runs,
                        base_tree,
                        &mut gathered.notes,
                    )
                    .await
                }
            }
        }
    };
    let Gathered {
        base_runs,
        tree_runs,
        mut notes,
        base_note,
        budget_hit,
    } = gathered;
    let mut artifacts = Vec::new();
    if let Some(full) = &full {
        match upload_diff(runner, spec, plan, full).await {
            Ok(artifact) => artifacts.push(artifact),
            Err(why) => notes.push(format!("{ARTIFACT}: {why}")),
        }
    }
    let runs = tree_runs.iter().chain(&base_runs);
    for run in runs.clone() {
        notes.extend(run.notes.iter().cloned());
        artifacts.extend(run.artifacts.iter().cloned());
    }
    artifacts.truncate(reef_evidence::MAX_ARTIFACTS);
    let now = SystemTime::now();
    let started = runs.clone().map(|r| r.started).min().unwrap_or(now);
    let finished = runs.map(|r| r.finished).max().unwrap_or(now);
    let mut annotations = result::annotations(context, &tree_runs, &notes);
    if base_tree.is_some() {
        annotations.insert("base".into(), base_note);
    }
    let behavior = base_tree.map(|base_tree| {
        let mut behavior = full
            .as_ref()
            .map_or_else(|| diff(&Outcomes::new(), &Outcomes::new()), listed);
        base_tree.clone_into(&mut behavior.base_tree);
        behavior
    });
    let claim = Claim {
        kind: plan.pair.kind.clone(),
        result: verdict,
        target: plan.pair.target.clone(),
        started_on: started,
        finished_on: finished.max(started),
        artifacts,
        annotations,
    };
    Ok((vec![(claim, behavior)], budget_hit))
}

/// The tree's runs judged against the base's outcomes: the result, and the
/// full diff when both trees gave outcomes. Why, when not, goes in `notes`.
async fn judge(
    base: &Outcomes,
    tree_runs: &[CheckRun],
    base_tree: &str,
    notes: &mut Vec<String>,
) -> (Outcome, Option<Behavior>) {
    match tests_of(tree_runs, "").await {
        Tests::Outcomes(tests) => {
            let mut full = diff(base, &tests);
            base_tree.clone_into(&mut full.base_tree);
            if full.changes_total > reef_evidence::MAX_BEHAVIOR_COUNT {
                notes.push(format!(
                    "{} tests changed; a behavior counts at most {}",
                    full.changes_total,
                    reef_evidence::MAX_BEHAVIOR_COUNT
                ));
                return (Outcome::Error, None);
            }
            (verdict(&full), Some(full))
        }
        Tests::NoBuild(why) => {
            notes.push(why);
            (Outcome::Fail, None)
        }
        Tests::NoVerdict(why) => {
            notes.push(why);
            (Outcome::Error, None)
        }
    }
}

/// Writes the full diff to the job's `out/` and uploads it as
/// [`ARTIFACT`].
async fn upload_diff(
    runner: &Runner<'_>,
    spec: &v1::JobSpec,
    plan: &PairPlan,
    full: &Behavior,
) -> Result<Artifact, String> {
    let document = json!({
        "format": 1,
        "tree": spec.tree_id,
        "target": plan.pair.target,
        "behavior": full,
    });
    let path = runner
        .dir
        .join("out")
        .join(format!("{:03}-{ARTIFACT}", runner.serial));
    write_new(&path, document.to_string().as_bytes()).map_err(|error| error.to_string())?;
    upload(
        runner.ctx,
        &runner.job.repo_id,
        &path,
        ARTIFACT,
        Some(MEDIA_TYPE),
        runner.ctx.config.run.max_artifact,
    )
    .await
}

fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    std::io::Write::write_all(&mut file, bytes)
}

#[cfg(test)]
mod tests {
    use reef_evidence::Verified;

    use super::*;

    fn outcomes(pairs: &[(&str, TestState)]) -> Outcomes {
        pairs.iter().map(|(id, s)| ((*id).to_owned(), *s)).collect()
    }

    fn listed_as(behavior: &Behavior) -> Vec<(&str, TestState, TestState)> {
        behavior
            .changes
            .iter()
            .map(|c| (c.test.as_str(), c.before, c.after))
            .collect()
    }

    fn claim(behavior: Option<&Behavior>) -> (Claim, TreeDigest) {
        let now = SystemTime::now();
        let claim = Claim {
            kind: reef_evidence::BEHAVIORAL_DIFF.into(),
            result: behavior.map_or(Outcome::Error, verdict),
            target: None,
            started_on: now,
            finished_on: now,
            artifacts: Vec::new(),
            annotations: serde_json::Map::new(),
        };
        (claim, TreeDigest::git(&"b".repeat(40)).unwrap())
    }

    /// `behavior` signed as the executor signs it, then read back as the
    /// daemon reads it.
    fn signed(behavior: &Behavior, artifacts: Vec<Artifact>) -> Behavior {
        let key = SigningKey::from_seed(&[7; 32]).unwrap();
        let (mut claim, tree) = claim(Some(behavior));
        claim.artifacts = artifacts;
        let envelope = sign(&claim, &tree, Some(behavior), &key).unwrap();
        let verified = Verified::check(&envelope.to_bytes(), key.public_key().spki()).unwrap();
        verified.statement.predicate.behavior.unwrap()
    }

    #[test]
    fn diff_partitions_every_test() {
        use TestState::{Absent, Fail, Pass, Skip};
        let base = outcomes(&[
            ("a", Pass),
            ("b", Pass),
            ("c", Pass),
            ("d", Fail),
            ("e", Pass),
        ]);
        let tree = outcomes(&[
            ("a", Pass),
            ("b", Fail),
            ("d", Pass),
            ("e", Skip),
            ("f", Fail),
        ]);
        let full = diff(&base, &tree);
        assert_eq!(
            (full.newly_failing, full.removed, full.newly_skipped),
            (1, 1, 1)
        );
        assert_eq!((full.newly_passing, full.added, full.unchanged), (1, 1, 1));
        assert_eq!((full.tests, full.base_tests, full.changes_total), (5, 5, 5));
        assert_eq!(
            listed_as(&full),
            vec![
                ("b", Pass, Fail),
                ("c", Pass, Absent),
                ("e", Pass, Skip),
                ("d", Fail, Pass),
                ("f", Absent, Fail),
            ]
        );
        let kept = full.newly_failing + full.newly_passing + full.newly_skipped + full.unchanged;
        assert_eq!(kept + full.added, full.tests);
        assert_eq!(kept + full.removed, full.base_tests);
        assert_eq!(verdict(&full), Outcome::Fail);
        let mut calm = tree.clone();
        calm.remove("b");
        calm.remove("f");
        assert_eq!(verdict(&diff(&base, &calm)), Outcome::Pass);
        let mut full = full;
        full.base_tree = "b".repeat(40);
        assert_eq!(signed(&listed(&full), Vec::new()), full);
    }

    #[test]
    fn the_predicate_lists_fifty_most_important_first() {
        let long = |n: usize| format!("{n}{}", "x".repeat(300));
        let mut base = Outcomes::new();
        let mut tree = Outcomes::new();
        for n in 0..55 {
            base.insert(format!("pass{n:02}"), TestState::Fail);
            tree.insert(format!("pass{n:02}"), TestState::Pass);
        }
        for n in 0..3 {
            base.insert(format!("fail{n}"), TestState::Pass);
            tree.insert(format!("fail{n}"), TestState::Fail);
        }
        base.insert(long(1), TestState::Pass);
        tree.insert(long(1), TestState::Fail);
        tree.insert(long(2), TestState::Pass);
        let mut full = diff(&base, &tree);
        full.base_tree = "b".repeat(40);
        assert_eq!(full.changes_total, 60);
        let listed = listed(&full);
        assert_eq!(listed.changes_total, 60);
        assert_eq!(listed.changes.len(), reef_evidence::MAX_LISTED_CHANGES);
        let shortened = &listed.changes[0].test;
        assert!(shortened.starts_with("1xxx"), "{shortened}");
        assert!(shortened.len() <= reef_evidence::MAX_TEST_NAME_BYTES);
        assert_eq!(listed.changes[0].after, TestState::Fail);
        assert_eq!(listed.changes[1].test, "fail0");
        assert_eq!(listed.changes[4].test, "pass00");
        assert_eq!(listed.changes[49].test, "pass45");
        assert_eq!(signed(&listed, Vec::new()), listed);
    }

    #[test]
    fn names_every_reader_refuses_are_listed_unique_and_signable() {
        // Two long names alike for their first 300 bytes, a name with a
        // control character, and a test literally named as a shortened
        // name would be: each listed once, every listed name readable.
        let stem = "crate::module::parametrized_case::".repeat(10);
        let first = format!("{stem}case_a");
        let second = format!("{stem}case_b");
        let tab = "tests::with\ta_tab".to_owned();
        let posing = listed_name(&first);
        let tree = outcomes(&[
            (first.as_str(), TestState::Fail),
            (second.as_str(), TestState::Fail),
            (tab.as_str(), TestState::Fail),
            (posing.as_str(), TestState::Fail),
        ]);
        let mut full = diff(&Outcomes::new(), &tree);
        full.base_tree = "b".repeat(40);
        let listed = listed(&full);
        let names: Vec<&str> = listed.changes.iter().map(|c| c.test.as_str()).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names.contains(&posing.as_str()));
        assert!(names.contains(&listed_name(&second).as_str()));
        assert_ne!(listed_name(&first), listed_name(&second));
        assert!(listed_name(&tab).starts_with("tests::with\u{fffd}a_tab…"));
        assert_eq!(listed_name("short::name"), "short::name");
        assert_eq!(listed.added, 4);
        assert_eq!(signed(&listed, Vec::new()), listed);
    }

    #[test]
    fn a_long_list_never_costs_the_evidence() {
        // 50 names of quotes, each escaped to twice its length, beside 64
        // artifacts with long names: the list shrinks until it fits.
        let mut tree = Outcomes::new();
        for n in 0..60 {
            tree.insert(format!("{n:02}{}", "\"".repeat(250)), TestState::Fail);
        }
        let mut full = diff(&Outcomes::new(), &tree);
        full.base_tree = "b".repeat(40);
        let artifacts = (0..64)
            .map(|n| Artifact {
                name: format!("{n:02}{}", "a".repeat(254)),
                sha256: "c".repeat(64),
                uri: None,
                media_type: Some("application/xml".into()),
            })
            .collect();
        let behavior = listed(&full);
        let read = signed(&behavior, artifacts);
        assert!(read.changes.len() < behavior.changes.len());
        assert_eq!(read.changes[..], behavior.changes[..read.changes.len()]);
        assert_eq!(read.changes_total, 60);
    }

    fn config(work: &Path, extra: &str) -> Config {
        Config::parse(
            &format!("[work]\ndir = {:?}\n{extra}", work.display().to_string()),
            None,
        )
        .unwrap()
    }

    #[test]
    fn cache_keys_change_with_what_decides_the_base() {
        let work = tempfile::tempdir().unwrap();
        let plain = config(work.path(), "");
        let suite = "[[check]]\nname = \"suite\"\nkind = \"test\"\nrun = [\"x\"]\nreport = { format = \"junit\", path = \"r.xml\" }\n";
        let with_check = config(work.path(), suite);
        let other_check = config(work.path(), &suite.replace("[\"x\"]", "[\"y\"]"));
        let lint = config(
            work.path(),
            "[[check]]\nname = \"fmt\"\nkind = \"lint\"\nrun = [\"x\"]\n",
        );
        let networked = config(
            work.path(),
            "[sandbox]\nmax_repository_network = \"full\"\n",
        );
        let tree = "a".repeat(40);
        let key = |config: &Config, sandbox: &str, base: &str, target: Option<&str>| {
            cache_key(config, sandbox, "repo", base, target)
        };
        let first = key(&plain, "none", &tree, None);
        assert_eq!(first, key(&plain, "none", &tree, None));
        assert_eq!(first, key(&lint, "none", &tree, None), "a lint check");
        for other in [
            key(&plain, "none", &"b".repeat(40), None),
            key(&plain, "none", &tree, Some("web")),
            key(&plain, "seatbelt", &tree, None),
            key(&with_check, "none", &tree, None),
            key(&networked, "none", &tree, None),
            key(
                &config(work.path(), "[sandbox]\npass_env = [\"PATH\", \"HOME\"]\n"),
                "none",
                &tree,
                None,
            ),
            cache_key(&plain, "none", "other-repo", &tree, None),
        ] {
            assert_ne!(first, other);
        }
        assert_ne!(
            key(&with_check, "none", &tree, None),
            key(&other_check, "none", &tree, None)
        );

        let contained = Backend::Bubblewrap {
            program: "/usr/bin/bwrap".into(),
        };
        let two = config(work.path(), "[run]\nbase_outcomes = 2\n");
        let cache = OutcomeCache::new(&two, &contained);
        let run = |n: usize| BaseRun {
            outcomes: outcomes(&[(&format!("t{n}"), TestState::Pass)]),
            checks: vec![json!({ "name": "suite" })],
            repository_checks: None,
        };
        assert_eq!(cache.get("k0"), None);
        for n in 0..3 {
            cache.put(&format!("k{n}"), &run(n)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(cache.get("k0"), Some(run(0)), "and k0 is used again");
        assert_eq!(cache.evict().unwrap(), 1);
        assert_eq!(cache.get("k1"), None, "the least recently used");
        assert_eq!(cache.get("k0"), Some(run(0)));
        assert_eq!(cache.get("k2"), Some(run(2)));
        std::fs::write(work.path().join("outcomes/k2.json"), "{").unwrap();
        assert_eq!(cache.get("k2"), None);
        assert!(!work.path().join("outcomes/k2.json").exists());
        let leftover = work.path().join("outcomes/.tmpleft");
        std::fs::write(&leftover, "{").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_hours(2);
        std::fs::File::options()
            .write(true)
            .open(&leftover)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let fresh = work.path().join("outcomes/.tmpfresh");
        std::fs::write(&fresh, "{").unwrap();
        assert_eq!(cache.evict().unwrap(), 0, "leftovers are not entries");
        assert!(!leftover.exists(), "an old leftover is removed");
        assert!(fresh.exists(), "a write in progress stays");
        let uncontained = OutcomeCache::new(&two, &Backend::None);
        uncontained.put("k3", &run(3)).unwrap();
        assert!(!work.path().join("outcomes/k3.json").exists());
        assert_eq!(uncontained.get("k0"), None, "nothing is read");
        let off = OutcomeCache::new(
            &config(work.path(), "[run]\nbase_outcomes = 0\n"),
            &contained,
        );
        off.put("k3", &run(3)).unwrap();
        assert_eq!(off.get("k0"), None);
        assert!(!work.path().join("outcomes/k3.json").exists());
        assert_eq!(off.evict().unwrap(), 1);
    }

    #[test]
    fn only_a_sandbox_that_contains_processes_claims_behavioral_diffs() {
        let work = tempfile::tempdir().unwrap();
        let defaults = config(work.path(), "");
        let bubblewrap = Backend::Bubblewrap {
            program: "/usr/bin/bwrap".into(),
        };
        let seatbelt = Backend::Seatbelt {
            program: crate::sandbox::SANDBOX_EXEC.into(),
        };
        for backend in [bubblewrap, seatbelt, Backend::None] {
            let contained = backend.contains_processes();
            let (kinds, withheld) = crate::serve::kinds(&defaults, &backend);
            assert_eq!(
                kinds.contains(&"behavioral-diff".to_owned()),
                contained,
                "{}",
                backend.kind()
            );
            if contained {
                assert!(withheld.is_empty(), "{}", backend.kind());
            } else {
                let why = &withheld["behavioral-diff"];
                assert!(why.contains(backend.kind()), "{why}");
            }
        }
        assert!(!Backend::None.contains_processes(), "none contains nothing");
        let own = config(
            work.path(),
            "[repository]\nchecks = \"deny\"\n[[check]]\nname = \"suite\"\nkind = \"test\"\nrun = [\"x\"]\nreport = { format = \"junit\", path = \"r.xml\" }\n",
        );
        let (kinds, withheld) = crate::serve::kinds(&own, &Backend::None);
        assert_eq!(kinds, ["test"]);
        assert_eq!(withheld.len(), 1, "an own check with a report");
        let lint = config(
            work.path(),
            "[repository]\nchecks = \"deny\"\n[[check]]\nname = \"fmt\"\nkind = \"lint\"\nrun = [\"x\"]\n",
        );
        assert!(crate::serve::kinds(&lint, &Backend::None).1.is_empty());
    }
}
