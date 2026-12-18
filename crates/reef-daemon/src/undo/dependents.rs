//! The derived `undone_operation` mark (R3.26): a change an undo rebased
//! because it was built on what the undo took back, while its record is
//! open and the change has a visible, mutable commit.
//!
//! Nothing is stored but the record and its dependent rows; the conflict is
//! derived on every read, as R3.11's `missing_dependency` is. The row closes
//! when its owner proposes the change again, the undo is undone, or the
//! change is abandoned; the conflict stops showing with it.

use std::collections::{HashMap, HashSet};

use reef_api::v1;
use reef_lib::error::ErrorChain;
use reef_lib::jj::ChangeIdHex;
use reef_lib::jj::assignment::{self, Visible};
use reef_lib::jj::conflict::ConflictError;
use reef_lib::jj::revset;

use crate::daemon::AppState;
use crate::db::{UndoDependentRow, UndoRecordRow};
use crate::model::RepoId;

/// An open dependent row with the record that wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    /// The undo.
    pub(crate) record: UndoRecordRow,
    /// The dependent.
    pub(crate) dependent: UndoDependentRow,
}

/// What [`try_held`] read.
#[derive(Debug, Default)]
pub(crate) struct UndoneRead {
    /// Each change's newest held row.
    pub(crate) held: HashMap<String, Held>,
    /// The changes with a visible commit.
    pub(crate) visible: HashSet<String>,
    /// The changes whose visible commit is immutable (landed).
    pub(crate) immutable: HashSet<String>,
}

/// A `undone_operation` conflict's id: `cfl_` and 32 hex digits of SHA-256
/// over the kind, the dependent and the undo's record, so a later undo of
/// the same change is a new conflict.
pub(crate) fn conflict_id(change: &str, undo_id: &str) -> String {
    let digest = reef_policy::sha256_hex(format!("undone\0{change}\0{undo_id}").as_bytes());
    format!("cfl_{}", &digest[..32])
}

/// The open rows of `repo` (of `only`'s changes, when given), newest first.
pub(crate) async fn held(state: &AppState, repo: RepoId, only: Option<&[String]>) -> Vec<Held> {
    try_held(state, repo, only, &[])
        .await
        .map(|read| read.held.into_values().collect())
        .unwrap_or_default()
}

/// [`held`], with each change's visibility, so the assignment follower
/// closes a row whose change is gone; `None` when the read fails, so it
/// closes nothing it could not read.
pub(crate) async fn try_held(
    state: &AppState,
    repo: RepoId,
    only: Option<&[String]>,
    also: &[String],
) -> Option<UndoneRead> {
    let rows = match state.db.open_undone(repo, only) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot read undone operations");
            return None;
        }
    };
    let mut changes: Vec<(String, ChangeIdHex)> = rows
        .iter()
        .filter_map(|(_, dependent)| {
            Some((
                dependent.change_id.clone(),
                dependent.change_id.parse().ok()?,
            ))
        })
        .collect();
    // The caller's own changes, when given: a read of an open assignment
    // whose record just closed still knows whether its change is visible.
    for change in also {
        if !changes.iter().any(|(known, _)| known == change)
            && let Ok(id) = change.parse()
        {
            changes.push((change.clone(), id));
        }
    }
    if changes.is_empty() {
        return Some(UndoneRead::default());
    }
    let destinations = match state.db.landing_destinations(repo) {
        Ok(destinations) => destinations,
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot read landing destinations");
            return None;
        }
    };
    let tip = state.events.tip(repo)?;
    let handle = state.manager.handle(repo).ok()?;
    let read = state
        .reads
        .run(&handle, move || async move {
            let mut visible = HashSet::new();
            let mut immutable = HashSet::new();
            for (change, id) in changes {
                let Visible { commit, .. } = match assignment::visible_commit(&tip, &id).await {
                    Ok(Some(found)) => found,
                    Ok(None) => continue,
                    Err(error) => return Err(error),
                };
                visible.insert(change.clone());
                match revset::immutable_head(&tip, &destinations, &commit).await {
                    Ok(Some(_)) => {
                        immutable.insert(change);
                    }
                    Ok(None) => {}
                    Err(error) => return Err(ConflictError::Revision(error)),
                }
            }
            Ok::<_, ConflictError>((visible, immutable))
        })
        .await;
    let (visible, immutable) = match read {
        Ok(Ok(found)) => found,
        Ok(Err(error)) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot read undone operations' changes");
            return None;
        }
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot read undone operations' changes");
            return None;
        }
    };
    let mut held = HashMap::new();
    for (record, dependent) in rows {
        // Newest first: a change's newest record is the one shown.
        if visible.contains(&dependent.change_id) && !immutable.contains(&dependent.change_id) {
            held.entry(dependent.change_id.clone())
                .or_insert(Held { record, dependent });
        }
    }
    Some(UndoneRead {
        held,
        visible,
        immutable,
    })
}

/// `held`'s row as the API's message.
pub(crate) fn undone_message(held: &Held) -> v1::UndoneOperation {
    v1::UndoneOperation {
        undo_id: held.record.id.clone(),
        operation_id: held.record.undone_operation_id.clone(),
        undo_operation_id: held.record.operation_id.clone().unwrap_or_default(),
        below_change_id: held.dependent.below_change_id.clone(),
        from_commit_id: held.dependent.from_commit_id.clone(),
        to_commit_id: held.dependent.to_commit_id.clone(),
        conflicted: held.dependent.conflicted,
        actor: crate::lifecycle::messages::actor_message(&held.record.actor).into(),
        agent: held.record.agent.clone().unwrap_or_default(),
        workspace_id: held.record.workspace_id.clone().unwrap_or_default(),
        web: held
            .record
            .web_session
            .as_deref()
            .is_some_and(|session| !session.is_empty()),
        remote_token_name: held.record.remote_token_name.clone().unwrap_or_default(),
        undone_at: Some(crate::service::convert::timestamp(held.record.created_at)),
    }
}

/// The instruction to the session that proposed `change`, which `held`
/// rebased: a fixed template over ids only (S-370).
pub(crate) fn instruction(held: &Held) -> String {
    use crate::landing::automatic::short;
    use crate::landing::instruct::safe_id;
    // Operation ids are not change ids: cut their own hex, never jj's
    // reverse hex.
    let operation = |id: &str| safe_id(id).chars().take(12).collect::<String>();
    let change = short(&held.dependent.change_id);
    let below = short(&held.dependent.below_change_id);
    format!(
        "Operation {} below change {change} was undone (operation {}), so {change} was rebased onto change {below} without what it did. Check that {change} still does what you meant, then propose it again (reef propose).",
        operation(&held.record.undone_operation_id),
        operation(held.record.operation_id.as_deref().unwrap_or_default()),
        below = safe_id(&below),
        change = safe_id(&change),
    )
}
