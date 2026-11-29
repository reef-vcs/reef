//! The `stack` policy input (R3.24): each change of a stack being judged,
//! bottom first, with its touched paths and who wrote it.

use std::sync::Arc;

use futures::FutureExt as _;
use reef_lib::jj::land::LandTarget;
use reef_lib::jj::revset::RevsetScope;

use crate::daemon::AppState;
use crate::model::RepoId;
use crate::service::policy as policy_input;

use super::LandingError;

/// The `stack` input's changes for `targets`, a stack bottom first (R3.24):
/// each one's touched paths and its provenance's authors. `None` for fewer
/// than two: the evaluator reads a stack of one.
pub(crate) async fn read(
    state: &AppState,
    repo: RepoId,
    targets: &[LandTarget],
) -> Result<Option<Arc<[reef_policy::input::StackChange]>>, LandingError> {
    if targets.len() < 2 {
        return Ok(None);
    }
    let handle = state.manager.handle(repo)?;
    let wanted = targets.to_vec();
    let changes = handle
        .call_async(move |head| {
            async move {
                let repo = head.refresh().await?;
                let scope = RevsetScope {
                    workspace: None,
                    user_email: head.settings.user_email(),
                    root: &head.root,
                };
                let mut changes = Vec::with_capacity(wanted.len());
                for target in &wanted {
                    let read = policy_input::read_change(&repo, &scope, &target.commit, &|| false)
                        .await
                        .map_err(|status| LandingError::Input(status.message().to_owned()))?;
                    changes.push(read.change);
                }
                Ok::<_, LandingError>(changes)
            }
            .boxed_local()
        })
        .await??;
    let mut entries = Vec::with_capacity(changes.len());
    for change in changes {
        let (provenance, ignored) = policy_input::read_provenance(state, repo, &change.id)
            .await
            .map_err(|status| LandingError::Input(status.message().to_owned()))?;
        entries.push(entry(&change, &provenance, ignored));
    }
    Ok(Some(entries.into()))
}

/// One member's entry, unrecorded when Reef did not read all its records
/// (R3.24). The records it skipped could name the author that would make it
/// independent, so like the judged change's `builtin:input` it fails closed:
/// the member shares an author with every change until a person signs off.
fn entry(
    change: &reef_policy::input::Change,
    provenance: &[reef_policy::input::Provenance],
    ignored: i64,
) -> reef_policy::input::StackChange {
    let mut entry = reef_policy::input::StackChange::of(change, provenance);
    if ignored > 0 {
        entry.records = 0;
        entry.sessions.clear();
        entry.client_sessions.clear();
        entry.agents.clear();
        entry.models.clear();
        entry.actors.clear();
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> reef_policy::input::Provenance {
        reef_policy::input::Provenance {
            session: "ses_1".to_owned(),
            client_session: "client-1".to_owned(),
            agent: "me@host".to_owned(),
            model: "model-1".to_owned(),
            key: reef_policy::input::Key {
                actor: "agent".to_owned(),
                ..reef_policy::input::Key::default()
            },
            ..reef_policy::input::Provenance::default()
        }
    }

    #[test]
    fn a_member_with_unread_records_is_unrecorded() {
        let change = reef_policy::input::Change {
            id: "c0ffee".to_owned(),
            ..reef_policy::input::Change::default()
        };
        let records = [record()];
        let read = entry(&change, &records, 0);
        assert_eq!(read.records, 1);
        assert_eq!(read.sessions, ["ses_1"]);
        assert_eq!(read.client_sessions, ["client-1"]);

        let unread = entry(&change, &records, 1);
        assert_eq!(unread.records, 0);
        assert_eq!(unread.sessions, Vec::<String>::new());
        assert_eq!(unread.client_sessions, Vec::<String>::new());
        assert_eq!(unread.agents, Vec::<String>::new());
        assert_eq!(unread.models, Vec::<String>::new());
        assert_eq!(unread.actors, Vec::<String>::new());
    }
}
