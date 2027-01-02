use std::collections::{BTreeSet, HashSet};

use futures::FutureExt as _;
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::git_check::checked_commit;
use reef_lib::jj::land::{self, VersionDiff};
use reef_lib::jj::lifecycle::{LifecycleState, TransitionCause};
use reef_lib::jj::old_ids::Translated;
use reef_policy::input::{Earlier, Evidence};
use tonic::Status;

use crate::daemon::AppState;
use crate::db::{EvidenceFilter, LifecycleRow, TransitionRow};
use crate::error::status;
use crate::model::RepoId;
use crate::old_ids;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) commit: String,
    pub(crate) carried: bool,
    /// When it was the change's proposed commit toward the destination: a
    /// check's pass stored then counts through it.
    pub(crate) proposed: Vec<Period>,
    /// When the window opened, in the daemon's milliseconds: a sign-off
    /// stored before it was given before the change was proposed, or
    /// before the round's last decline, and counts through no version.
    pub(crate) since: i64,
}

/// From a transition's record until the next one's (`None`: still), in
/// the daemon's milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Period {
    from: i64,
    until: Option<i64>,
}

impl Period {
    /// Whether an object the daemon stored at `at` was given while this
    /// period's version was the proposed one. An object stored in the same
    /// millisecond as a record is after it.
    fn holds(self, at: i64) -> bool {
        at >= self.from && self.until.is_none_or(|until| at < until)
    }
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
fn since_last_end<'a>(transitions: &'a [&'a TransitionRow]) -> &'a [&'a TransitionRow] {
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
    let recorded = |t: &TransitionRow| t.recorded_at.unwrap_or(t.created_at).0;
    // In the order the change moved: a transition the next start committed
    // keeps its operation's end as `recorded_at` but takes the next `seq`.
    let mut ordered: Vec<&TransitionRow> = transitions.iter().collect();
    ordered.sort_by_key(|t| (recorded(t), t.seq));
    let window = since_last_end(&ordered);
    let since = window.first().map_or(i64::MAX, |first| recorded(first));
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
    let named = |t: &TransitionRow| {
        open.iter().any(|state| t.to_state == state.as_str())
            && t.destination.as_deref().or(toward) == toward
            && t.commit_id != commit
    };
    let mut found: Vec<Version> = Vec::new();
    for (at, t) in window.iter().enumerate().rev() {
        if !named(t) || found.iter().any(|version| version.commit == t.commit_id) {
            continue;
        }
        let carried = moves
            .iter()
            .filter(|moved| moved.at > at)
            .all(|moved| moved.carry);
        found.push(Version {
            commit: t.commit_id.clone(),
            carried,
            proposed: Vec::new(),
            since,
        });
        if found.len() == reef_policy::MAX_EARLIER {
            break;
        }
    }
    for (at, t) in window.iter().enumerate().filter(|(_, t)| named(t)) {
        if let Some(version) = found.iter_mut().find(|v| v.commit == t.commit_id) {
            version.proposed.push(Period {
                from: recorded(t),
                until: window.get(at + 1).map(|next| recorded(next)),
            });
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
    let mut transitions = state
        .db
        .round_transitions(repo, change, row.round)
        .map_err(status)?;
    under_checked_names(state, repo, &mut transitions).await?;
    let recorded = under_recorded_names(state, repo, &mut transitions).await?;
    let versions = versions(Some(&row), &transitions, commit, destination);
    if versions.is_empty() {
        return Ok(Vec::new());
    }
    let compared = compare(state, repo, &versions, commit, policy.earlier_watches_any()).await;
    let signoffs = policy.signoff_kinds();
    let mut offered = Vec::with_capacity(versions.len());
    for (version, diff) in versions.into_iter().zip(compared) {
        let mut earlier = Earlier {
            commit: version.commit.clone(),
            carried: version.carried,
            ..Earlier::default()
        };
        match diff {
            Ok(Some(diff)) => {
                if Some(diff.tree.as_str()) == tree {
                    continue;
                }
                let ((edited, edited_total), (moved, mut moved_total)) =
                    policy.earlier_offer(diff.edited, diff.differing);
                if diff.differing_cut {
                    // Past the cap, any rule with `unchanged` is stopped.
                    moved_total = i64::MAX;
                }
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
                    given_on(
                        state,
                        repo,
                        change,
                        &version,
                        &signoffs,
                        &mut earlier.evidence,
                    )?;
                    if recorded.contains(&version.commit) {
                        only_to_refuse(&mut earlier.evidence);
                    }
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

/// `transitions` with each commit recorded under a git id named as it is now, where the
/// pair is checked. They are history and keep their git ids in the database, while the
/// sign-off links beside them were rewritten (ADR 0128 decision 16).
pub(super) async fn under_checked_names(
    state: &AppState,
    repo: RepoId,
    transitions: &mut [TransitionRow],
) -> Result<(), Status> {
    let commits = transitions.iter_mut().map(|t| &mut t.commit_id).collect();
    old_ids::translate(state, repo, checked_commit, commits).await
}

/// `transitions` with each commit that only the record names under the id it names, and
/// those ids. A version at one of them can stop a carry and never gives one: see
/// [`only_to_refuse`].
pub(super) async fn under_recorded_names(
    state: &AppState,
    repo: RepoId,
    transitions: &mut [TransitionRow],
) -> Result<HashSet<String>, Status> {
    let mut recorded = HashSet::new();
    let Some(old) = old_ids::of(state, repo).await? else {
        return Ok(recorded);
    };
    for transition in transitions {
        let found = old.commit(&transition.commit_id).map_err(old_ids::failed)?;
        if let Some(Translated::Recorded(id)) = found {
            recorded.insert(id.clone());
            transition.commit_id = id;
        }
    }
    Ok(recorded)
}

/// What a commit known only through the record offers: no pass, and results that only block.
pub(super) fn only_to_refuse(evidence: &mut Vec<Evidence>) {
    evidence.retain(|e| e.result != "pass");
    for e in evidence {
        e.record_only = true;
    }
}

/// Keeps of an earlier version's `evidence` what it offers, since another
/// version at the same tree may have had another diff. A person's pass
/// counts only through the commit they signed, as the add that first
/// stored it linked it to `change`: a commit pins its parent, so its own
/// diff is the one they read. It must also be stored after the window
/// opened, so a pass given before the round's last decline stays behind
/// it. A check's pass describes the tree, so it counts through the version
/// proposed when it was stored. Every other verdict stays, since it can
/// only stop a carry.
fn given_on(
    state: &AppState,
    repo: RepoId,
    change: &str,
    version: &Version,
    signoffs: &BTreeSet<&str>,
    evidence: &mut Vec<Evidence>,
) -> Result<(), Status> {
    let signed: Vec<&str> = evidence
        .iter()
        .filter(|e| e.result == "pass" && signoffs.contains(e.kind.as_str()))
        .map(|e| e.id.as_str())
        .collect();
    let linked = state
        .db
        .first_add_links(repo, change, &signed)
        .map_err(status)?;
    evidence.retain(|e| {
        if e.result != "pass" {
            true
        } else if signoffs.contains(e.kind.as_str()) {
            e.added_at >= version.since
                && linked
                    .get(&e.id)
                    .is_some_and(|link| link.commit_id == version.commit)
        } else {
            version
                .proposed
                .iter()
                .any(|period| period.holds(e.added_at))
        }
    });
    Ok(())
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

    #[test]
    fn a_version_was_proposed_from_its_record_until_the_next() {
        let at = |to: &str, commit: &str, ms: i64| {
            let mut t = moved(to, commit, "request");
            t.recorded_at = Some(Timestamp(ms));
            t
        };
        let mut elsewhere = at("proposed", "a", 500);
        elsewhere.destination = Some("release".to_owned());
        let window = [
            at("proposed", "a", 100),
            at("proposed", "b", 200),
            at("queued", "b", 250),
            at("proposed", "a", 300),
            at("proposed", "c", 400),
            elsewhere,
            at("proposed", "a", 600),
        ];
        let found = versions(Some(&row("proposed", 1, "main")), &window, "d", None);
        let periods = |commit: &str| -> Vec<(i64, Option<i64>)> {
            found
                .iter()
                .find(|version| version.commit == commit)
                .unwrap()
                .proposed
                .iter()
                .map(|period| (period.from, period.until))
                .collect()
        };
        assert_eq!(
            periods("a"),
            [(100, Some(200)), (300, Some(400)), (600, None)]
        );
        assert_eq!(periods("b"), [(200, Some(250)), (250, Some(300))]);
        assert_eq!(periods("c"), [(400, Some(500))]);

        let given = |ms: i64| -> Vec<&str> {
            found
                .iter()
                .filter(|version| version.proposed.iter().any(|p| p.holds(ms)))
                .map(|version| version.commit.as_str())
                .collect()
        };
        assert_eq!(given(99), Vec::<&str>::new());
        assert_eq!(given(100), ["a"]);
        assert_eq!(given(199), ["a"]);
        assert_eq!(given(200), ["b"]);
        assert_eq!(given(450), ["c"]);
        assert_eq!(given(550), Vec::<&str>::new());
        assert_eq!(given(10_000), ["a"]);
    }

    #[test]
    fn the_window_opens_after_the_rounds_last_end() {
        let at = |to: &str, commit: &str, cause: &str, ms: i64| {
            let mut t = moved(to, commit, cause);
            t.recorded_at = Some(Timestamp(ms));
            t
        };
        let since = |window: &[TransitionRow]| -> Vec<i64> {
            versions(Some(&row("proposed", 1, "main")), window, "c", None)
                .iter()
                .map(|version| version.since)
                .collect()
        };
        let undone = [
            at("proposed", "a", "request", 100),
            at("declined", "a", "request", 200),
            at("proposed", "a", "undo", 300),
            at("proposed", "b", "request", 400),
        ];
        assert_eq!(since(&undone), [300, 300]);
        let first = [
            at("proposed", "a", "request", 100),
            at("proposed", "b", "request", 400),
        ];
        assert_eq!(since(&first), [100, 100]);
    }

    #[test]
    fn a_transition_committed_late_takes_its_place_by_time() {
        let at = |commit: &str, seq: i64, ms: i64| {
            let mut t = moved("proposed", commit, "request");
            t.seq = Some(seq);
            t.recorded_at = Some(Timestamp(ms));
            t
        };
        // `c`'s operation ended at 200, but the daemon stopped before it
        // committed the row, and the next start committed it after `b`.
        let window = [at("a", 1, 100), at("b", 2, 300), at("c", 3, 200)];
        let found = versions(Some(&row("proposed", 1, "main")), &window, "d", None);
        assert_eq!(of(&found), [("b", false), ("c", false), ("a", false)]);
        let periods = |version: &Version| -> Vec<(i64, Option<i64>)> {
            version
                .proposed
                .iter()
                .map(|period| (period.from, period.until))
                .collect()
        };
        assert_eq!(
            found.iter().map(periods).collect::<Vec<_>>(),
            [
                vec![(300, None)],
                vec![(200, Some(300))],
                vec![(100, Some(200))]
            ]
        );
    }
}
