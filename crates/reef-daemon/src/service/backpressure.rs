//! Backpressure on conflicts (R3.30, ADR 0098): refuse to put a change on a
//! base that would leave it resting on more unresolved conflicts than the
//! policy at `trunk()` allows (`[conflicts] ancestors`).
//!
//! The count is jj's, through [`reef_lib::jj::conflict::list`] with
//! `introduced_only`: a commit counts when it introduces a stored conflict,
//! so a change that only inherits one counts nothing. The change the
//! operation names is never counted; a branch-mode rebase also counts its
//! own stack below the change.
//!
//! The check is a pre-check on a read of the current head, as
//! `CHANGE_QUEUED` is (a conflict made between the check and the write is
//! S-306). Nothing in `workspace/`, `reef-lib` or jj's transaction changes.

use std::sync::Arc;
use std::time::Instant;

use reef_api::error;
use reef_api::v1;
use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::conflict;
use reef_lib::jj::rebase::{Action, RebaseMode, RebasePlan};
use reef_lib::jj::revset::{self, RevsetScope};
use reef_lib::jj::{ChangeIdHex, CommitIdHex, ReadonlyRepo};
use tonic::Status;

use super::policy::PolicyFile;
use super::reading::{Target, snapshot_first, uses_working_copy};
use crate::daemon::AppState;
use crate::error::{Advice, Advise, status};
use crate::policy::{Loaded, Policies};

/// The most unresolved conflicts one check counts; past it the count is
/// reported as `at least`.
const MAX_FOUND: usize = 33;

/// The most change ids a refusal lists singly.
const MAX_LISTED: usize = 5;

/// The letters of a change id a hint spells.
const SHORT_CHANGE: usize = 12;

/// The RPC that put a change on a base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    /// `CreateWorkspace`.
    Create,
    /// `MoveWorkspace`.
    Move,
    /// `EditFiles`.
    Edit,
    /// `RebaseChange`.
    Rebase,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Move => "move",
            Self::Edit => "edit",
            Self::Rebase => "rebase",
        }
    }
}

/// Where the limit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicySource {
    /// The `reef-policy.toml` at `trunk()`.
    File,
    /// No policy, or no `trunk()`: the default.
    Default,
    /// A policy whose bytes could not be read, or that does not load.
    Invalid,
}

impl PolicySource {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Default => "default",
            Self::Invalid => "invalid",
        }
    }
}

/// How many unresolved conflicts a change may rest on, and why.
#[derive(Clone, Debug)]
pub(crate) struct Limit {
    value: u32,
    source: PolicySource,
    /// `trunk()`'s commit; empty when it did not resolve.
    commit: String,
    /// Why an [`PolicySource::Invalid`] policy gave no limit.
    problem: Option<String>,
}

/// The limit `policy` gives: `trunk()`'s commit and its policy file, as
/// [`crate::service::policy::policy_at`] reads them; `None` when `trunk()`
/// did not resolve. Fails closed to 0 (R3.07's rule, as R3.28's `ask`).
/// Compiles through the cache, so it blocks.
pub(crate) fn limit_of(cache: &Policies, policy: Option<&(String, Option<PolicyFile>)>) -> Limit {
    match policy {
        None => Limit {
            value: reef_policy::DEFAULT_ANCESTORS,
            source: PolicySource::Default,
            commit: String::new(),
            problem: None,
        },
        Some((commit, None)) => Limit {
            value: reef_policy::DEFAULT_ANCESTORS,
            source: PolicySource::Default,
            commit: commit.clone(),
            problem: None,
        },
        Some((commit, Some(file))) => match &file.bytes {
            Err(problem) => Limit {
                value: 0,
                source: PolicySource::Invalid,
                commit: commit.clone(),
                problem: Some(problem.clone()),
            },
            Ok(bytes) => match &*cache.load(bytes) {
                Loaded::Invalid(diagnostics) => Limit {
                    value: 0,
                    source: PolicySource::Invalid,
                    commit: commit.clone(),
                    problem: diagnostics
                        .first()
                        .map(|diagnostic| diagnostic.message.clone()),
                },
                Loaded::Policy(policy) => Limit {
                    value: policy.conflict_ancestors(),
                    source: PolicySource::File,
                    commit: commit.clone(),
                    problem: None,
                },
            },
        },
    }
}

/// Whether `from_base` conflicts below a change make `total` more than
/// `limit`.
pub(crate) fn refused(from_base: usize, total: usize, limit: u32) -> bool {
    from_base > 0 && total > limit as usize
}

/// What one check counted.
struct Counted {
    /// The base the operation names.
    base: CommitIdHex,
    /// The revset `total` was counted over.
    revset: String,
    /// The unresolved conflicts counted, newest first, at most
    /// [`MAX_FOUND`], each with its commit.
    found: Vec<(ChangeIdHex, CommitIdHex)>,
    /// The unresolved conflicts in `::base & mutable()`.
    from_base: usize,
    /// The walk stopped at 10,000 commits before the cap.
    incomplete: bool,
    /// `trunk()`'s commit and policy; read only when `from_base > 0`
    /// (outer `None`: not read; inner `None`: `trunk()` did not resolve).
    #[expect(
        clippy::option_option,
        reason = "not read, and read from a trunk() that did not resolve, are different"
    )]
    policy: Option<Option<(String, Option<PolicyFile>)>>,
}

/// Counts the unresolved conflicts of `base_revset`, and of `total_revset`
/// when given. On the read thread.
async fn count(
    head: &ReadonlyRepo,
    scope: &RevsetScope<'_>,
    base: CommitIdHex,
    base_revset: String,
    total_revset: Option<String>,
) -> Result<Counted, Status> {
    let parsed = revset::parse(head, &base_revset, scope).map_err(status)?;
    let page = conflict::list(head, &parsed, 0, MAX_FOUND, 0, true, &|| false)
        .await
        .map_err(status)?;
    if page.conflicts.is_empty() {
        return Ok(Counted {
            base,
            revset: base_revset,
            found: Vec::new(),
            from_base: 0,
            incomplete: false,
            policy: None,
        });
    }
    let from_base = page.conflicts.len();
    let (listed, revset, incomplete) = match &total_revset {
        None => {
            let incomplete = page.more && page.conflicts.len() < MAX_FOUND;
            (page.conflicts, base_revset, incomplete)
        }
        Some(total_revset) => {
            let parsed = revset::parse(head, total_revset, scope).map_err(status)?;
            let page = conflict::list(head, &parsed, 0, MAX_FOUND, 0, true, &|| false)
                .await
                .map_err(status)?;
            let incomplete = page.more && page.conflicts.len() < MAX_FOUND;
            (page.conflicts, total_revset.clone(), incomplete)
        }
    };
    let mut found = Vec::with_capacity(listed.len());
    for item in listed {
        let change = reef_lib::jj::land::visible_change(head, &item.commit_id)
            .await
            .map_err(status)?;
        if let Some(change) = change {
            found.push((change, item.commit_id));
        }
    }
    let policy = match crate::service::policy::policy_at(head, scope, "trunk()").await {
        Ok(found) => Some(Some(found)),
        Err(error) => {
            tracing::warn!(%error, "could not read the policy at trunk(); using the default");
            Some(None)
        }
    };
    Ok(Counted {
        base,
        revset,
        found,
        from_base,
        incomplete,
        policy,
    })
}

/// Judges `counted` against the limit and refuses past it.
async fn judge(state: &AppState, counted: Counted, operation: Operation) -> Result<(), Status> {
    let Counted {
        base,
        revset,
        found,
        from_base,
        incomplete,
        policy,
    } = counted;
    let cache = Arc::clone(&state.policy);
    let limit =
        crate::work::blocking(move || limit_of(&cache, policy.as_ref().and_then(Option::as_ref)))
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
    let total = found.len();
    let over = refused(from_base, total, limit.value);
    if incomplete {
        if over {
            tracing::warn!(%base, "the conflict count stopped at 10,000 commits and is incomplete");
        } else {
            tracing::warn!(
                %base,
                "the conflict count stopped at 10,000 commits; within the limit, so allowed"
            );
        }
    }
    if !over {
        return Ok(());
    }
    let at_least = total >= MAX_FOUND;
    let changes = found.into_iter().map(|(change, _)| change).collect();
    Err(status(Refusal {
        operation,
        base,
        revset,
        count: total,
        at_least,
        limit,
        changes,
    }))
}

/// Refuses `new_on` a revision when the new change would rest on more
/// unresolved conflicts than the policy allows.
pub(super) async fn new_on(
    state: &AppState,
    target: &Target,
    revision: &str,
    operation: Operation,
    arrived: Instant,
    agent: Option<String>,
    slot: Option<crate::remote::tokens::Use>,
) -> Result<Option<v1::Operation>, Status> {
    // A workspace that was named and is not active cannot move or be
    // edited; the write path refuses it with its own reason, which is the
    // one callers know. `EditFiles` in repository scope names none, and its
    // write succeeds, so it is checked.
    if operation != Operation::Create && target.workspace.is_some() && target.active().is_none() {
        return Ok(None);
    }
    let needed = uses_working_copy(state, target, vec![revision.to_owned()]).await?;
    let snapshot = snapshot_first(state, target, needed, arrived, agent, slot).await?;
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let read_target = target.clone();
    let revision = revision.to_owned();
    let counted = state
        .reads
        .run(&target.handle, move || async move {
            let scope = read_target.scope();
            // A revision that does not resolve here (a colocated repository
            // imports its refs inside the write) is the write's to refuse.
            let resolved = match revset::resolve_revision(&head, &revision, &scope).await {
                Ok(resolved) => resolved,
                Err(error) => {
                    tracing::debug!(%error, revision, "backpressure skipped: the revision does not resolve yet");
                    return Ok(None);
                }
            };
            let revset = format!("::{} & mutable()", resolved.commit_id);
            count(&head, &scope, resolved.commit_id, revset, None)
                .await
                .map(Some)
        })
        .await
        .map_err(status)??;
    let Some(counted) = counted else {
        return Ok(snapshot.operation);
    };
    judge(state, counted, operation).await?;
    Ok(snapshot.operation)
}

/// Refuses a rebase onto a destination that brings unresolved conflicts,
/// past the limit.
pub(super) async fn rebase(
    state: &AppState,
    target: &Target,
    plan: &RebasePlan,
    mode: RebaseMode,
) -> Result<(), Status> {
    let destination = &plan.destination.commit_id;
    let (base_revset, total_revset) = match &plan.action {
        Action::UpToDate => return Ok(()),
        Action::StartOn { .. } => (format!("::{destination} & mutable()"), None),
        Action::Move { .. } => match mode {
            RebaseMode::Source => (format!("::{destination} & mutable()"), None),
            RebaseMode::Branch | RebaseMode::Children => {
                let rev = &plan.commit_id;
                (
                    format!("::{destination} & mutable()"),
                    Some(format!(
                        "(::{destination} | ({destination}..{rev})) & mutable() ~ {rev}"
                    )),
                )
            }
        },
    };
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let read_target = target.clone();
    let base = destination.clone();
    let counted = state
        .reads
        .run(&target.handle, move || async move {
            let scope = read_target.scope();
            count(&head, &scope, base, base_revset, total_revset).await
        })
        .await
        .map_err(status)??;
    judge(state, counted, Operation::Rebase).await
}

/// A change that would rest on more unresolved conflicts than the policy
/// allows (R3.30).
#[derive(Debug)]
pub(crate) struct Refusal {
    operation: Operation,
    /// The base the operation names, in full.
    base: CommitIdHex,
    /// The revset `count` counted, so `next` lists exactly it.
    revset: String,
    count: usize,
    /// The count stopped at [`MAX_FOUND`].
    at_least: bool,
    limit: Limit,
    /// The conflicts found, newest first.
    changes: Vec<ChangeIdHex>,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = if self.at_least {
            format!("at least {}", self.count)
        } else {
            self.count.to_string()
        };
        match self.limit.problem.as_deref() {
            Some(problem) => write!(
                f,
                "a change on {} would rest on {count} unresolved conflicts, more than the {} allowed while the policy at trunk() does not load: {problem}",
                self.base.short(),
                self.limit.value
            ),
            None => write!(
                f,
                "a change on {} would rest on {count} unresolved conflicts, more than the {} the policy at trunk() allows ([conflicts] ancestors)",
                self.base.short(),
                self.limit.value
            ),
        }
    }
}

impl std::error::Error for Refusal {}

impl Classify for Refusal {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Conflict
    }
}

impl Advise for Refusal {
    fn advice(&self) -> Option<Advice> {
        let oldest = self
            .changes
            .last()
            .map(|change| {
                change
                    .reverse_hex()
                    .chars()
                    .take(SHORT_CHANGE)
                    .collect::<String>()
            })
            .unwrap_or_default();
        let owners = match self.limit.source {
            PolicySource::Invalid => "The policy at trunk() does not load; fix it to allow any.",
            PolicySource::File | PolicySource::Default => {
                "The owners of reef-policy.toml at trunk() set how many a change may rest on, with [conflicts] ancestors."
            }
        };
        Some(Advice::run(
            format!(
                "Resolve the conflicts under it first, the oldest first: reef ws create --change {oldest} edits that change. Or start on a revision with fewer unresolved conflicts below it, such as main. {owners}"
            ),
            [
                "reef",
                "conflict",
                "list",
                "--introduced",
                "-r",
                self.revset.as_str(),
            ],
        ))
    }
}

impl Refusal {
    /// Its reason and metadata, as `crate::error` reports them.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the shape of every error type's reason(), which crate::error chains"
    )]
    pub(crate) fn reason(&self) -> Option<(&'static str, Vec<(&'static str, String)>)> {
        let oldest = self
            .changes
            .last()
            .map(ChangeIdHex::reverse_hex)
            .unwrap_or_default();
        let listed = self
            .changes
            .iter()
            .take(MAX_LISTED)
            .map(ChangeIdHex::reverse_hex)
            .collect::<Vec<_>>()
            .join(",");
        Some((
            error::CONFLICT_ANCESTORS,
            vec![
                ("operation", self.operation.as_str().to_owned()),
                ("commit_id", self.base.to_string()),
                ("count", self.count.to_string()),
                ("limit", self.limit.value.to_string()),
                ("oldest_change_id", oldest),
                ("change_ids", listed),
                ("policy", self.limit.source.as_str().to_owned()),
                ("policy_commit", self.limit.commit.clone()),
            ],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_table() {
        assert!(!refused(0, 0, 1));
        assert!(!refused(0, 5, 1));
        assert!(!refused(1, 1, 1));
        assert!(refused(2, 2, 1));
        assert!(refused(1, 2, 1));
        assert!(refused(1, 1, 0));
        assert!(!refused(0, 0, 0));
        assert!(!refused(32, 32, 32));
        assert!(refused(33, 33, 32));
    }

    /// A policy that loads, with no `[conflicts]` key.
    const LOADS: &str = "version = 1\n[owners]\nidentities = [\"alice\"]\n";

    fn file(text: &str) -> (String, Option<PolicyFile>) {
        (
            "c0ffee".to_owned(),
            Some(PolicyFile {
                blob_id: String::new(),
                bytes: Ok(text.as_bytes().to_vec()),
            }),
        )
    }

    #[test]
    fn limit_table() {
        let cache = Policies::default();
        let none = limit_of(&cache, None);
        assert_eq!((none.value, none.source), (1, PolicySource::Default));
        let absent = ("c0ffee".to_owned(), None);
        let absent = limit_of(&cache, Some(&absent));
        assert_eq!((absent.value, absent.source), (1, PolicySource::Default));
        let unreadable = (
            "c0ffee".to_owned(),
            Some(PolicyFile {
                blob_id: String::new(),
                bytes: Err("the tree could not be read".to_owned()),
            }),
        );
        let unreadable = limit_of(&cache, Some(&unreadable));
        assert_eq!(
            (unreadable.value, unreadable.source),
            (0, PolicySource::Invalid)
        );
        assert_eq!(
            unreadable.problem.as_deref(),
            Some("the tree could not be read")
        );
        let broken = file(&format!("{LOADS}[conflicts]\nancestors = 33\n"));
        let broken = limit_of(&cache, Some(&broken));
        assert_eq!((broken.value, broken.source), (0, PolicySource::Invalid));
        assert!(
            broken
                .problem
                .as_deref()
                .is_some_and(|problem| problem.contains("is not from 0 to 32")),
            "{:?}",
            broken.problem
        );
        let three = file(&format!("{LOADS}[conflicts]\nancestors = 3\n"));
        let three = limit_of(&cache, Some(&three));
        assert_eq!((three.value, three.source), (3, PolicySource::File));
        let unset = file(LOADS);
        let unset = limit_of(&cache, Some(&unset));
        assert_eq!((unset.value, unset.source), (1, PolicySource::File));
    }

    fn change(hex: &str) -> ChangeIdHex {
        hex.parse().expect("a change id")
    }

    fn refusal_for(
        count: usize,
        at_least: bool,
        limit: Limit,
        changes: Vec<ChangeIdHex>,
    ) -> Refusal {
        Refusal {
            operation: Operation::Create,
            base: "1a2b3c4d5e6f00112233445566778899aabbccdd"
                .parse()
                .expect("a commit id"),
            revset: "::1a2b3c4d5e6f00112233445566778899aabbccdd & mutable()".to_owned(),
            count,
            at_least,
            limit,
            changes,
        }
    }

    fn file_limit() -> Limit {
        Limit {
            value: 1,
            source: PolicySource::File,
            commit: "c0ffee".to_owned(),
            problem: None,
        }
    }

    #[test]
    fn refusal_advice() {
        let newest = change("aa11bb22cc33dd44ee55ff66");
        let oldest = change("ffeeddccbbaa998877665544");
        let refusal = refusal_for(2, false, file_limit(), vec![newest.clone(), oldest.clone()]);
        assert_eq!(
            refusal.reason().map(|(reason, _)| reason),
            Some(error::CONFLICT_ANCESTORS)
        );
        let (_, pairs) = refusal.reason().expect("a reason");
        let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
        assert_eq!(
            keys,
            [
                "operation",
                "commit_id",
                "count",
                "limit",
                "oldest_change_id",
                "change_ids",
                "policy",
                "policy_commit",
            ]
        );
        assert_eq!(
            pairs.iter().find(|(key, _)| *key == "oldest_change_id"),
            Some(&("oldest_change_id", oldest.reverse_hex()))
        );
        let advice = refusal.advice().expect("a hint and a next");
        let short: String = oldest.reverse_hex().chars().take(12).collect();
        assert!(advice.hint.contains(&short), "{}", advice.hint);
        assert_eq!(
            advice.next,
            [
                "reef",
                "conflict",
                "list",
                "--introduced",
                "-r",
                "::1a2b3c4d5e6f00112233445566778899aabbccdd & mutable()",
            ]
        );
        assert!(
            refusal
                .to_string()
                .contains("more than the 1 the policy at trunk() allows"),
            "{refusal}"
        );
        let at_least = refusal_for(33, true, file_limit(), vec![newest]);
        assert!(at_least.to_string().contains("at least 33"), "{at_least}");
        let invalid = refusal_for(
            1,
            false,
            Limit {
                value: 0,
                source: PolicySource::Invalid,
                commit: "c0ffee".to_owned(),
                problem: Some("33 is not from 0 to 32".to_owned()),
            },
            Vec::new(),
        );
        let advice = invalid.advice().expect("a hint and a next");
        assert!(advice.hint.contains("does not load"), "{}", advice.hint);
    }
}
