//! The target sets of a policy's `[targets]` kinds on one tree (R3.19):
//! read once per repository, tree and policy, on the repository's thread,
//! and cached in [`crate::policy::Policies`].
//!
//! A set never fails an evaluation. A tree that cannot be read gives every
//! kind a `cut` set, which makes the evaluator require the whole check.

use std::collections::BTreeSet;
use std::sync::Arc;

use futures::FutureExt as _;
use reef_lib::jj::land::{self, TreeFilter};
use reef_policy::{Policy, TargetSet};

use crate::daemon::AppState;
use crate::model::RepoId;
use crate::policy::{Loaded, Policies};

/// The most files matching a `[targets]` pattern the daemon reads on one
/// tree for one policy (R3.19); past it every kind's set is `cut`.
pub(crate) const MAX_TARGET_FILES: usize = 10_000;

/// `bytes` as a loaded policy, through the cache, off the async runtime;
/// `None` when it does not load.
pub(crate) async fn loaded(policies: &Arc<Policies>, bytes: &[u8]) -> Option<Arc<Policy>> {
    let policies = Arc::clone(policies);
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || match &*policies.load(&bytes) {
        Loaded::Policy(policy) => Some(Arc::clone(policy)),
        Loaded::Invalid(_) => None,
    })
    .await
    .ok()
    .flatten()
}

/// The targets of `tree` under `bytes`, a policy file: one policy's sets,
/// and none without both. The one entry point for a judgment that carries
/// one policy.
pub(crate) async fn targets_of(
    state: &AppState,
    repo: RepoId,
    tree: Option<&str>,
    bytes: Option<&[u8]>,
) -> Vec<TargetSet> {
    let (Some(tree), Some(bytes)) = (tree, bytes) else {
        return Vec::new();
    };
    match loaded(&state.policy, bytes).await {
        Some(policy) => read_targets(state, repo, tree, &[policy]).await,
        None => Vec::new(),
    }
}

/// The target sets each of `policies`' `[targets]` tables defines on
/// `tree` (R3.19), one per kind, in order: from the cache, or read on the
/// repository's thread. Never an error: a tree that cannot be read gives
/// each kind a `cut` set, so the evaluator requires the whole check.
pub(crate) async fn read_targets(
    state: &AppState,
    repo: RepoId,
    tree: &str,
    policies: &[Arc<Policy>],
) -> Vec<TargetSet> {
    let mut all = Vec::new();
    for policy in policies.iter().filter(|policy| policy.has_targets()) {
        let key = format!("{repo}\u{0}{tree}\u{0}{}", policy.sha256());
        if let Some(cached) = state.policy.cached_targets(&key) {
            all.extend(cached.iter().cloned());
            continue;
        }
        let Ok(handle) = state.manager.handle(repo) else {
            tracing::warn!(
                repo = %repo,
                tree,
                "cannot reach a tree's repository; the whole check is required"
            );
            all.extend(cut_sets(policy));
            continue;
        };
        let dirs = policy.target_dirs();
        let walker = Arc::clone(policy);
        let wanted = tree.to_owned();
        state.policy.count_target_walk();
        let result = handle
            .call_async(move |head| {
                async move {
                    let repo = head.refresh().await.map_err(|error| error.to_string())?;
                    let keep = |path: &str| !walker.target_kinds_of(path).is_empty();
                    land::tree_files(
                        &repo,
                        &wanted,
                        &TreeFilter {
                            dirs: &dirs,
                            keep: &keep,
                        },
                        MAX_TARGET_FILES,
                    )
                    .await
                    .map_err(|error| error.to_string())
                }
                .boxed_local()
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|inner| inner);
        let (sets, cache) = match result {
            Ok(Some(files)) => (sets_from(policy, &files), true),
            Ok(None) => (cut_sets(policy), true),
            Err(error) => {
                tracing::warn!(
                    repo = %repo,
                    tree,
                    error = %error,
                    "cannot read a tree's targets; the whole check is required"
                );
                (cut_sets(policy), false)
            }
        };
        if cache {
            state.policy.cache_targets(key, Arc::from(sets.clone()));
        }
        all.extend(sets);
    }
    all
}

/// Every kind's set for a policy with no targets: the whole check.
fn cut_sets(policy: &Policy) -> Vec<TargetSet> {
    policy
        .target_patterns()
        .map(|(kind, patterns)| TargetSet {
            kind: kind.to_owned(),
            patterns: patterns.to_vec(),
            targets: Vec::new(),
            cut: true,
        })
        .collect()
}

/// The sets `policy` defines over the files a matching pattern names, in
/// kind order: one pass over `files`, each file's directory added to every
/// kind whose patterns match it.
fn sets_from(policy: &Policy, files: &[String]) -> Vec<TargetSet> {
    let rules: Vec<(&str, &[String])> = policy.target_patterns().collect();
    let mut targets: Vec<BTreeSet<String>> = rules.iter().map(|_| BTreeSet::new()).collect();
    for file in files {
        let dir = reef_policy::target_dir(file).to_owned();
        for kind in policy.target_kinds_of(file) {
            if let Some(at) = rules.iter().position(|(name, _)| *name == kind) {
                targets[at].insert(dir.clone());
            }
        }
    }
    rules
        .into_iter()
        .zip(targets)
        .map(|((kind, patterns), targets)| TargetSet {
            kind: kind.to_owned(),
            patterns: patterns.to_vec(),
            cut: targets.len() > reef_policy::MAX_TARGETS
                || targets
                    .iter()
                    .any(|target| reef_evidence::verify::target_problem(target).is_some()),
            targets: targets.into_iter().take(reef_policy::MAX_TARGETS).collect(),
        })
        .collect()
}
