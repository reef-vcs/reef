//! The trees a judgment's checks may be reused from (R3.18, ADR 0111):
//! offered by relation, compared with the judged tree, cross-checked by the
//! symbol index, with their evidence.
//!
//! The evaluator decides which targets a tree may stand for; this module
//! gathers the facts it decides on. Every fact is the daemon's, read here:
//! an `--input` evaluates the same shape offline only under `reef policy
//! check`.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::diff::{DiffBase, DiffFormat, DiffOptions, DiffPair};
use reef_lib::jj::files;
use reef_lib::jj::git_check::checked_commit;
use reef_lib::jj::land::{self, LandError};
use reef_lib::jj::old_ids::Translated;
use reef_policy::input::{Cached, CachedSymbols};
use reef_policy::{MAX_CACHED, MAX_CACHED_PATHS};

use crate::daemon::AppState;
use crate::db::{EvidenceFilter, LandingFilter};
use crate::model::RepoId;
use crate::old_ids;
use crate::symbols::select::{self, Reached};
use crate::symbols::{State, SymbolError};

/// How long the landing service waits for the judged commit's index
/// (R3.18): past it the selection is the full set and the pass goes on.
pub(crate) const SELECT_WAIT: Duration = Duration::from_secs(30);

/// How much evidence of one tree is looked through for a result known only by the record.
const RECORDED_READ: usize = 200;

/// What a judgment offers beyond its parents.
pub(crate) struct Offer<'a> {
    pub(crate) repo: RepoId,
    /// The destination's policy, if any: without a `from = "unaffected"`
    /// rule no tree is offered.
    pub(crate) policy: Option<&'a [u8]>,
    /// The judged commit and its tree.
    pub(crate) commit: &'a str,
    pub(crate) tree: &'a str,
    /// The change whose recorded versions are offered; `None` in a batch's
    /// tested evaluation.
    pub(crate) change: Option<&'a str>,
    /// The destination bookmark whose head and landed heads are offered.
    pub(crate) destination: Option<&'a str>,
    /// A commit to offer as `destination` when no bookmark is named
    /// (`EvaluatePolicy`'s policy revision).
    pub(crate) destination_commit: Option<&'a str>,
    /// A batch's other trials and its members' queued commits, by relation.
    pub(crate) extra: &'a [(String, &'static str)],
    pub(crate) wait: Duration,
}

/// The cached trees for `offer`, at most [`reef_policy::MAX_CACHED`].
/// Never an error: a candidate that cannot be read is left out, logged.
#[expect(
    clippy::too_many_lines,
    reason = "the candidates by relation, then the facts of each"
)]
pub(crate) async fn offer(state: &AppState, offer: &Offer<'_>) -> Vec<Cached> {
    let Some(bytes) = offer.policy else {
        return Vec::new();
    };
    let Some(policy) = super::targets::loaded(&state.policy, bytes).await else {
        return Vec::new();
    };
    if !policy.has_unaffected() {
        return Vec::new();
    }
    let kinds: Vec<String> = policy
        .unaffected_kinds()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let Ok(judged) = offer.commit.parse::<CommitIdHex>() else {
        return Vec::new();
    };
    let Ok(handle) = state.manager.handle(offer.repo) else {
        return Vec::new();
    };
    let symbols_state = match state
        .symbols
        .ensure(state, offer.repo, judged.clone(), offer.wait)
        .await
    {
        Ok(status) if status.state == State::Complete => "followed",
        Ok(_) => "not_indexed",
        Err(SymbolError::Disabled) => "disabled",
        Err(error) => {
            tracing::warn!(
                repo = %offer.repo,
                commit = %offer.commit,
                error = %error,
                "cannot index the judged tree; every target is asked for"
            );
            "failed"
        }
    };
    let parents = {
        let judged = judged.clone();
        let handle = handle.clone();
        handle
            .call_async(move |head| {
                async move {
                    let repo = head.repo.readonly();
                    land::parents(&repo, &judged).await
                }
                .boxed_local()
            })
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .unwrap_or_default()
    };
    // Commits only the record names: their trees can stop a reuse and never give one.
    let mut recorded = HashSet::new();
    // Commits this judgment names by their current ids, whatever history also says.
    let mut current: HashSet<String> = parents
        .iter()
        .map(|commit| commit.as_str().to_owned())
        .chain(offer.extra.iter().map(|(commit, _)| commit.clone()))
        .chain(offer.destination_commit.map(str::to_owned))
        .collect();
    let mut versions = Vec::new();
    if let Some(change) = offer.change
        && let Ok(Some(row)) = state.db.lifecycle_row(offer.repo, change)
        && let Ok(mut transitions) = state.db.round_transitions(offer.repo, change, row.round)
    {
        if let Err(error) =
            super::earlier::under_checked_names(state, offer.repo, &mut transitions).await
        {
            tracing::warn!(repo = %offer.repo, %error, "cannot translate a change's versions");
        }
        match super::earlier::under_recorded_names(state, offer.repo, &mut transitions).await {
            Ok(found) => recorded.extend(found),
            Err(error) => {
                tracing::warn!(repo = %offer.repo, %error, "cannot translate a change's versions");
            }
        }
        versions =
            super::earlier::versions(Some(&row), &transitions, offer.commit, offer.destination)
                .into_iter()
                .map(|version| version.commit)
                .collect();
    }
    let mut destination = Vec::new();
    if let Some(bookmark) = offer.destination {
        let head = {
            let bookmark = bookmark.to_owned();
            let handle = handle.clone();
            handle
                .call_async(move |head| {
                    async move {
                        let repo = head.repo.readonly();
                        land::destination_head(&repo, &bookmark).ok()
                    }
                    .boxed_local()
                })
                .await
                .ok()
                .flatten()
        };
        if let Some(head) = head {
            current.insert(head.as_str().to_owned());
            destination.push(head.as_str().to_owned());
        }
        if let Ok(landings) = state.db.landing_page(
            offer.repo,
            &LandingFilter {
                destinations: vec![bookmark.to_owned()],
                outcomes: vec!["landed".to_owned()],
                ..LandingFilter::default()
            },
            None,
            MAX_CACHED,
        ) {
            let mut landed: Vec<String> = landings
                .into_iter()
                .filter_map(|landing| landing.row.destination_after)
                .collect();
            let commits = landed.iter_mut().collect();
            if let Err(error) = old_ids::translate(state, offer.repo, checked_commit, commits).await
            {
                tracing::warn!(repo = %offer.repo, %error, "cannot translate landed commits");
            }
            match old_ids::of(state, offer.repo).await {
                Ok(Some(old)) => {
                    for commit in &mut landed {
                        if let Ok(Some(Translated::Recorded(id))) = old.commit(commit) {
                            recorded.insert(id.clone());
                            *commit = id;
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(repo = %offer.repo, %error, "cannot translate landed commits");
                }
            }
            destination.extend(landed);
        }
    } else if let Some(commit) = offer.destination_commit.filter(|commit| !commit.is_empty()) {
        destination.push(commit.to_owned());
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    seen.insert(offer.commit.to_owned());
    let mut candidates: Vec<(String, &'static str)> = Vec::new();
    let ordered = parents
        .iter()
        .map(|commit| (commit.as_str().to_owned(), "parent"))
        .chain(offer.extra.iter().cloned())
        .chain(versions.into_iter().map(|commit| (commit, "version")))
        .chain(
            destination
                .into_iter()
                .map(|commit| (commit, "destination")),
        );
    for (commit, relation) in ordered {
        if commit.parse::<CommitIdHex>().is_err() || !seen.insert(commit.clone()) {
            continue;
        }
        candidates.push((commit, relation));
    }
    let trees = {
        let wanted: Vec<CommitIdHex> = candidates
            .iter()
            .filter_map(|(commit, _)| commit.parse().ok())
            .collect();
        let handle = handle.clone();
        handle
            .call_async(move |head| {
                async move {
                    let repo = head.repo.readonly();
                    let mut trees = Vec::with_capacity(wanted.len());
                    for commit in &wanted {
                        let tree = files::commit_tree_id(&repo, commit)
                            .await
                            .ok()
                            .and_then(|(_, tree)| tree);
                        trees.push(tree);
                    }
                    Ok::<_, LandError>(trees)
                }
                .boxed_local()
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    };
    // One per tree however many commits carry it, and never the judged tree. What only the
    // record offers is counted apart, so that it displaces nothing a checked pair offers.
    let mut kept: Vec<(String, String, &'static str, Held)> = Vec::new();
    let mut seen_trees: BTreeSet<String> = BTreeSet::new();
    let mut seen_recorded: BTreeSet<String> = BTreeSet::new();
    let (mut checked, mut only_recorded) = (0, 0);
    for ((commit, relation), tree) in candidates.into_iter().zip(trees) {
        let Some(tree) = tree else {
            continue;
        };
        if tree == offer.tree || seen_trees.contains(&tree) {
            continue;
        }
        let mut held = if relation == "parent" {
            Held::Checked
        } else {
            let Some(held) = holds_evidence(state, offer.repo, &tree, &kinds).await else {
                continue;
            };
            held
        };
        if recorded.contains(&commit) && !current.contains(&commit) {
            held = Held::RecordedCommit;
        }
        let (count, seen) = if held == Held::Checked {
            (&mut checked, &mut seen_trees)
        } else {
            (&mut only_recorded, &mut seen_recorded)
        };
        if *count == MAX_CACHED || !seen.insert(tree.clone()) {
            continue;
        }
        *count += 1;
        kept.push((commit, tree, relation, held));
        if checked == MAX_CACHED {
            break;
        }
    }
    let store = state.symbols.store(offer.repo).ok();
    let key_of = |store: &crate::symbols::store::Store, commit: &str| {
        let (instance, writes) = store.generation();
        format!(
            "{}\u{0}{commit}\u{0}{}\u{0}{instance}\u{0}{writes}",
            offer.repo, offer.commit
        )
    };
    let mut offered = Vec::with_capacity(kept.len());
    for (commit, tree, relation, held) in kept {
        // The facts are keyed by the store generation before they are
        // computed. A write while they compute (an inline extraction, a
        // pass ending) moves the store past that key, so no later judgment
        // reads them: a recompute, never facts from an older generation.
        let key = store.as_ref().map(|store| key_of(store, &commit));
        let hit = key
            .as_deref()
            .and_then(|key| state.policy.cached_selection(key));
        let mut cached = if let Some(cached) = hit {
            (*cached).clone()
        } else {
            let facts = facts(
                state,
                &handle,
                offer.repo,
                &commit,
                &tree,
                &judged,
                offer.tree,
                symbols_state,
            )
            .await;
            let cached = Cached {
                commit,
                tree: tree.clone(),
                relation: relation.to_owned(),
                ..facts
            };
            if let Some(key) = key {
                state.policy.cache_selection(key, Arc::new(cached.clone()));
            }
            cached
        };
        // The evidence is never cached: a new object on a tree is read the
        // next judgment of it.
        cached.evidence = super::read_evidence_filtered(
            state,
            offer.repo,
            EvidenceFilter {
                tree_id: Some(tree),
                kinds: kinds.clone(),
                ..EvidenceFilter::default()
            },
        )
        .await
        .map(|read| read.evidence)
        .unwrap_or_default();
        if held == Held::RecordedCommit {
            super::earlier::only_to_refuse(&mut cached.evidence);
        }
        cached.record_only = held != Held::Checked;
        offered.push(cached);
    }
    offered
}

/// How a candidate tree is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    /// By checked pairs, or as a commit of this repository.
    Checked,
    /// Its evidence is known only through the record.
    RecordedEvidence,
    /// The record alone names its commit.
    RecordedCommit,
}

/// Whether `tree` holds evidence of a kind some `unaffected` rule names, and how that is
/// known: after the parents, a tree with none is not offered.
async fn holds_evidence(
    state: &AppState,
    repo: RepoId,
    tree: &str,
    kinds: &[String],
) -> Option<Held> {
    let tree_git_ids = old_ids::tree_names(state, repo, tree)
        .await
        .unwrap_or_default();
    let mut filter = EvidenceFilter {
        tree_id: Some(tree.to_owned()),
        tree_git_ids,
        kinds: kinds.to_vec(),
        ..EvidenceFilter::default()
    };
    let found = |filter: &EvidenceFilter, limit| {
        state
            .db
            .list_evidence(repo, filter, None, limit)
            .unwrap_or_default()
    };
    if !found(&filter, 1).is_empty() {
        return Some(Held::Checked);
    }
    let names = match old_ids::names_of_tree(state, repo, tree).await {
        Ok(names) => names,
        Err(error) => {
            tracing::warn!(%repo, tree, %error, "cannot translate a tree's names");
            return None;
        }
    };
    if names.recorded().is_empty() {
        return None;
    }
    filter.tree_git_ids.extend(names.recorded().iter().cloned());
    found(&filter, RECORDED_READ)
        .iter()
        .any(|stored| stored.row.result != "pass")
        .then_some(Held::RecordedEvidence)
}

/// The facts of one candidate, without its evidence: how the two trees
/// differ and what the symbol index found calling what changed.
#[expect(
    clippy::too_many_arguments,
    reason = "the two commits, their trees, and the index state"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the two comparisons, the pairs, then the cross-check"
)]
async fn facts(
    state: &AppState,
    handle: &crate::repo::RepoHandle,
    repo: RepoId,
    commit: &str,
    tree: &str,
    judged: &CommitIdHex,
    judged_tree: &str,
    symbols_state: &str,
) -> Cached {
    state.policy.count_selection();
    let Ok(candidate) = commit.parse::<CommitIdHex>() else {
        return Cached {
            commit: commit.to_owned(),
            tree: tree.to_owned(),
            ..Cached::default()
        };
    };
    let (complete, changed, changed_total, pairs) = {
        let handle = handle.clone();
        let candidate = candidate.clone();
        let judged = judged.clone();
        let candidate_tree = tree.to_owned();
        let judged_tree = judged_tree.to_owned();
        let followed = symbols_state == "followed";
        handle
            .call_async(move |head| {
                async move {
                    let repo = head.repo.readonly();
                    let paths = land::tree_changes(&repo, &candidate_tree, &judged_tree).await;
                    let complete = matches!(paths, Ok(Some(_)));
                    let mut changed: Vec<String> = match paths {
                        Ok(Some(paths)) => paths.into_iter().collect(),
                        _ => Vec::new(),
                    };
                    changed.sort();
                    let changed_total = i64::try_from(changed.len()).unwrap_or(i64::MAX);
                    changed.truncate(MAX_CACHED_PATHS);
                    let pairs = if followed {
                        let page = reef_lib::jj::diff::diff_page(
                            &repo,
                            &DiffBase::Commit(candidate),
                            &judged,
                            &options(),
                            &|| false,
                        )
                        .await;
                        page.ok().and_then(|page| page.pairs)
                    } else {
                        None
                    };
                    Ok::<_, LandError>((complete, changed, changed_total, pairs))
                }
                .boxed_local()
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or((false, Vec::new(), 0, None))
    };
    let state_word = if symbols_state.is_empty() {
        "not_indexed"
    } else {
        symbols_state
    };
    if !complete {
        return Cached {
            commit: commit.to_owned(),
            tree: tree.to_owned(),
            complete: false,
            changed,
            changed_total,
            symbols: CachedSymbols {
                state: state_word.to_owned(),
                ..CachedSymbols::default()
            },
            ..Cached::default()
        };
    }
    let symbols = if symbols_state == "followed" {
        match reached(state, handle, repo, judged, pairs).await {
            Ok(reached) => CachedSymbols {
                state: reached.state.to_owned(),
                callers: reached.callers,
            },
            Err(error) => {
                tracing::warn!(
                    repo = %repo,
                    commit,
                    error = %error,
                    "the symbol cross-check failed; every target is asked for"
                );
                CachedSymbols {
                    state: "failed".to_owned(),
                    callers: Vec::new(),
                }
            }
        }
    } else {
        CachedSymbols {
            state: state_word.to_owned(),
            callers: Vec::new(),
        }
    };
    Cached {
        commit: commit.to_owned(),
        tree: tree.to_owned(),
        complete: true,
        changed,
        changed_total,
        symbols,
        ..Cached::default()
    }
}

/// The symbol cross-check over the judged tree, on the read pool.
async fn reached(
    state: &AppState,
    handle: &crate::repo::RepoHandle,
    repo: RepoId,
    judged: &CommitIdHex,
    pairs: Option<Vec<DiffPair>>,
) -> Result<Reached, SymbolError> {
    let index = Arc::clone(&state.symbols);
    let store = index.store(repo)?;
    let head = state.reads.current(handle).await?;
    let judged = judged.clone();
    state
        .reads
        .run(handle, move || async move {
            let tree = files::commit_tree(&head, &judged).await?;
            select::callers(&index, &store, &tree, pairs.as_deref())
        })
        .await?
}

/// The diff's options for the pairs the cross-check reads: paths and lines
/// do not matter, only that every differing file is listed.
fn options() -> DiffOptions {
    DiffOptions {
        format: DiffFormat::Summary,
        context: 3,
        max_lines: 1_000,
        max_hunk_bytes: 1 << 20,
        max_file_bytes: 16 << 20,
        paths: Vec::new(),
        after: None,
        limit: 0,
        pairs: true,
        sizes: false,
    }
}
