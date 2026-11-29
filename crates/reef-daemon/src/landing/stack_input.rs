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
        let (provenance, _) = policy_input::read_provenance(state, repo, &change.id)
            .await
            .map_err(|status| LandingError::Input(status.message().to_owned()))?;
        entries.push(reef_policy::input::StackChange::of(&change, &provenance));
    }
    Ok(Some(entries.into()))
}
