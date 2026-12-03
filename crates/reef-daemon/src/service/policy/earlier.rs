use futures::FutureExt as _;
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::land::{self, VersionDiff};
use reef_lib::jj::lifecycle::{LifecycleState, TransitionCause};
use reef_policy::input::Earlier;
use tonic::Status;

use crate::daemon::AppState;
use crate::db::{EvidenceFilter, LifecycleRow, TransitionRow};
use crate::error::status;
use crate::model::RepoId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) commit: String,
    pub(crate) carried: bool,
}

/// A move of the change to another commit within its round: the window's
/// index of the transition that recorded it (the window's length for the
/// judged commit, when the round did not record it), and whether it was an
/// R3.11 carry.
struct Move {
    at: usize,
    carry: bool,
}

/// The transitions after the round's last decline, withdrawal, supersede or
/// return to draft: a person's "no" is never carried past, even when an
/// undo brought the change back.
fn since_last_end(transitions: &[TransitionRow]) -> &[TransitionRow] {
    let ended = [
        LifecycleState::Declined,
        LifecycleState::Withdrawn,
        LifecycleState::Superseded,
        LifecycleState::Draft,
    ];
    let start = transitions
        .iter()
        .rposition(|t| ended.iter().any(|state| t.to_state == state.as_str()))
        .map_or(0, |at| at + 1);
    &transitions[start..]
}

pub(crate) fn versions(
    row: Option<&LifecycleRow>,
    transitions: &[TransitionRow],
    commit: &str,
    destination: Option<&str>,
) -> Vec<Version> {
    let Some(row) = row else {
        return Vec::new();
    };
    let open = [LifecycleState::Proposed, LifecycleState::Queued];
    if !open.iter().any(|state| row.state == state.as_str()) {
        return Vec::new();
    }
    let toward = row.destination.as_deref();
    if destination.is_some_and(|asked| toward != Some(asked)) {
        return Vec::new();
    }
    let window = since_last_end(transitions);
    let mut moves: Vec<Move> = Vec::new();
    for (at, pair) in window.windows(2).enumerate() {
        if pair[1].commit_id != pair[0].commit_id {
            moves.push(Move {
                at: at + 1,
                carry: pair[1].cause == TransitionCause::Dependency.as_str(),
            });
        }
    }
    if window.last().is_some_and(|last| last.commit_id != commit) {
        moves.push(Move {
            at: window.len(),
            carry: false,
        });
    }
    let mut found: Vec<Version> = Vec::new();
    for (at, t) in window.iter().enumerate().rev() {
        let named = open.iter().any(|state| t.to_state == state.as_str())
            && t.destination.as_deref().or(toward) == toward
            && t.commit_id != commit;
        if !named || found.iter().any(|version| version.commit == t.commit_id) {
            continue;
        }
        let carried = moves
            .iter()
            .filter(|moved| moved.at > at)
            .all(|moved| moved.carry);
        found.push(Version {
            commit: t.commit_id.clone(),
            carried,
        });
        if found.len() == reef_policy::MAX_EARLIER {
            break;
        }
    }
    found
}

pub(crate) async fn offer(
    state: &AppState,
    repo: RepoId,
    policy: Option<&[u8]>,
    change: &str,
    commit: &str,
    tree: Option<&str>,
    destination: Option<&str>,
) -> Result<Vec<Earlier>, Status> {
    let Some(bytes) = policy else {
        return Ok(Vec::new());
    };
    let Some(policy) = super::targets::loaded(&state.policy, bytes).await else {
        return Ok(Vec::new());
    };
    if !policy.has_earlier() {
        return Ok(Vec::new());
    }
    let Some(row) = state.db.lifecycle_row(repo, change).map_err(status)? else {
        return Ok(Vec::new());
    };
    let transitions = state
        .db
        .round_transitions(repo, change, row.round)
        .map_err(status)?;
    let versions = versions(Some(&row), &transitions, commit, destination);
    if versions.is_empty() {
        return Ok(Vec::new());
    }
    let compared = compare(state, repo, &versions, commit, policy.earlier_watches_any()).await;
    let mut offered = Vec::with_capacity(versions.len());
    for (version, diff) in versions.into_iter().zip(compared) {
        let mut earlier = Earlier {
            commit: version.commit,
            carried: version.carried,
            ..Earlier::default()
        };
        match diff {
            Ok(Some(diff)) => {
                if Some(diff.tree.as_str()) == tree {
                    continue;
                }
                let ((edited, edited_total), (moved, moved_total)) =
                    policy.earlier_offer(diff.edited, diff.differing);
                earlier = Earlier {
                    tree: diff.tree,
                    complete: true,
                    edited,
                    edited_total,
                    moved,
                    moved_total,
                    ..earlier
                };
                // Only the kinds of the rules this version's paths allow.
                let kinds = policy.earlier_kinds_for(&earlier);
                if !kinds.is_empty() {
                    earlier.evidence = super::read_evidence_filtered(
                        state,
                        repo,
                        EvidenceFilter {
                            tree_id: Some(earlier.tree.clone()),
                            kinds,
                            ..EvidenceFilter::default()
                        },
                    )
                    .await?
                    .evidence;
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    repo = %repo,
                    change,
                    commit = %earlier.commit,
                    error,
                    "cannot compare an earlier version; nothing carries from it"
                );
            }
        }
        offered.push(earlier);
    }
    Ok(offered)
}

async fn compare(
    state: &AppState,
    repo: RepoId,
    versions: &[Version],
    commit: &str,
    differing: bool,
) -> Vec<Result<Option<VersionDiff>, String>> {
    let fail = |error: String| versions.iter().map(|_| Err(error.clone())).collect();
    let handle = match state.manager.handle(repo) {
        Ok(handle) => handle,
        Err(error) => return fail(error.to_string()),
    };
    let commits: Vec<String> = versions.iter().map(|v| v.commit.clone()).collect();
    let current = commit.to_owned();
    let result = handle
        .call_async(move |head| {
            async move {
                let repo = head.refresh().await.map_err(|error| error.to_string())?;
                let current: CommitIdHex = current
                    .parse()
                    .map_err(|_| format!("bad commit id {current}"))?;
                let mut diffs = Vec::with_capacity(commits.len());
                for earlier in &commits {
                    let diff = match earlier.parse::<CommitIdHex>() {
                        Ok(earlier) => land::version_diff(&repo, &earlier, &current, differing)
                            .await
                            .map_err(|error| reef_lib::error::ErrorChain(&error).to_string()),
                        Err(_) => Err(format!("bad commit id {earlier}")),
                    };
                    diffs.push(diff);
                }
                Ok::<_, String>(diffs)
            }
            .boxed_local()
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|inner| inner);
    result.unwrap_or_else(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Timestamp;

    const CHANGE: &str = "abababababababababababababababab";

    fn row(state: &str, round: u32, destination: &str) -> LifecycleRow {
        LifecycleRow {
            repo_id: RepoId::generate(),
            change_id: CHANGE.to_owned(),
            state: state.to_owned(),
            round,
            commit_id: String::new(),
            destination: Some(destination.to_owned()),
            superseded_by: None,
            transition_id: String::new(),
            proposed_by_agent: None,
            proposed_by_token: None,
            updated_at: Timestamp(0),
        }
    }

    fn moved(to: &str, commit: &str, cause: &str) -> TransitionRow {
        TransitionRow {
            repo_id: RepoId::generate(),
            id: String::new(),
            seq: Some(1),
            committed: true,
            change_id: CHANGE.to_owned(),
            commit_id: commit.to_owned(),
            from_state: String::new(),
            to_state: to.to_owned(),
            cause: cause.to_owned(),
            round: 1,
            reason: None,
            superseded_by: None,
            destination: Some("main".to_owned()),
            undoes_operation_id: None,
            undoes_transition_id: None,
            operation_id: None,
            operation_collected: false,
            agent: None,
            actor: "agent".to_owned(),
            identity_id: None,
            identity_name: None,
            session_id: None,
            remote_token: None,
            remote_token_name: None,
            created_at: Timestamp(0),
            recorded_at: None,
            dependency_change_id: None,
            dependency_event: None,
            web_session: None,
        }
    }

    fn of(versions: &[Version]) -> Vec<(&str, bool)> {
        versions
            .iter()
            .map(|version| (version.commit.as_str(), version.carried))
            .collect()
    }

    #[test]
    fn versions_are_the_rounds_recorded_commits() {
        let proposed = row("proposed", 1, "main");
        let queued = row("queued", 1, "main");
        let three = [
            moved("proposed", "a", "request"),
            moved("proposed", "b", "request"),
            moved("queued", "c", "request"),
        ];
        assert_eq!(
            of(&versions(Some(&queued), &three, "c", Some("main"))),
            [("b", false), ("a", false)]
        );
        assert_eq!(
            of(&versions(Some(&queued), &three, "c", None)),
            [("b", false), ("a", false)]
        );

        let carried = [
            moved("proposed", "a", "request"),
            moved("proposed", "b", "dependency"),
            moved("proposed", "c", "dependency"),
        ];
        assert_eq!(
            of(&versions(Some(&proposed), &carried, "c", None)),
            [("b", true), ("a", true)]
        );
        let mixed = [
            moved("proposed", "a", "request"),
            moved("proposed", "b", "request"),
            moved("queued", "b", "request"),
            moved("proposed", "c", "dependency"),
        ];
        assert_eq!(
            of(&versions(Some(&proposed), &mixed, "c", None)),
            [("b", true), ("a", false)]
        );
        assert_eq!(
            of(&versions(Some(&proposed), &carried, "d", None)),
            [("c", false), ("b", false), ("a", false)]
        );

        let mut elsewhere = moved("proposed", "x", "request");
        elsewhere.destination = Some("release".to_owned());
        let mut unnamed = moved("proposed", "y", "request");
        unnamed.destination = None;
        assert_eq!(
            of(&versions(
                Some(&proposed),
                &[elsewhere, unnamed, moved("proposed", "c", "request")],
                "c",
                None
            )),
            [("y", false)]
        );

        let undone = [
            moved("proposed", "a", "request"),
            moved("declined", "a", "request"),
            moved("proposed", "a", "undo"),
            moved("proposed", "b", "request"),
        ];
        assert_eq!(
            of(&versions(Some(&proposed), &undone, "c", None)),
            [("b", false), ("a", false)]
        );
        let declined_then = [
            moved("proposed", "a", "request"),
            moved("declined", "a", "request"),
            moved("proposed", "b", "undo"),
        ];
        assert_eq!(
            of(&versions(Some(&proposed), &declined_then, "c", None)),
            [("b", false)]
        );

        for state in ["draft", "landed", "declined"] {
            assert_eq!(
                of(&versions(Some(&row(state, 1, "main")), &three, "d", None)),
                []
            );
        }
        assert_eq!(
            of(&versions(Some(&queued), &three, "d", Some("release"))),
            []
        );
        assert_eq!(of(&versions(None, &three, "d", None)), []);

        let nine: Vec<TransitionRow> = (0..9)
            .map(|n| moved("proposed", &format!("c{n}"), "request"))
            .collect();
        let found = versions(Some(&proposed), &nine, "judged", None);
        assert_eq!(found.len(), reef_policy::MAX_EARLIER);
        assert_eq!(found[0].commit, "c8");
    }
}
