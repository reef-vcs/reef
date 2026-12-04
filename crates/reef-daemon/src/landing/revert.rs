//! A revert's landing (R3.47, ADR 0107; review of #475): a change that
//! `RevertChange` made lands only when a person asks, and only with their
//! touch on its own commit. That is a passing sign-off by a person's key,
//! approved by a live passkey the destination's policy pins, at the origin
//! it pins it at ([`super::touch`]), that the add which first stored it
//! linked to this change at this commit (R3.48's link). A revert of the
//! newest landing has the tree the destination had before that landing,
//! with its checks and its sign-off: the checks count, as any change's
//! do, but no sign-off made before the revert existed is on its commit.
//! The automatic service never lands a revert ([`super::automatic`]).
//!
//! A revert is known by its change id (`Db::is_revert`), which a rewrite
//! keeps, which an undo cannot reuse, and which is recorded before the
//! revert's operation.

use reef_policy::input::Evidence;

use super::LandingError;
use super::touch::{Missing, Unpinned, pinned, pinning, touched};
use crate::daemon::AppState;
use crate::model::RepoId;
use crate::service::policy as policy_input;

/// Why `change` at `commit`, with `tree`, may not land under `policy` (the
/// destination's `reef-policy.toml`): `None` when it is no revert, or when
/// a person's pinned touch is on its own commit.
pub(super) async fn unaccepted(
    state: &AppState,
    repo: RepoId,
    (change, commit, tree): (&str, &str, Option<&str>),
    policy: Option<&[u8]>,
) -> Result<Option<Missing>, LandingError> {
    if !state.db.is_revert(repo, change)? {
        return Ok(None);
    }
    let Some(bytes) = policy else {
        return Ok(Some(Missing::Pin(Unpinned::NoPolicy)));
    };
    let loaded = state.policy.load(bytes);
    let policy = match pinning(&loaded) {
        Ok(policy) => policy,
        Err(missing) => return Ok(Some(missing)),
    };
    let found = match tree {
        Some(tree) => {
            policy_input::read_evidence(state, repo, tree)
                .await
                .map_err(|status| LandingError::Input(status.message().to_owned()))?
                .evidence
        }
        None => Vec::new(),
    };
    let touches: Vec<&Evidence> = found.iter().filter(|evidence| touched(evidence)).collect();
    let ids: Vec<&str> = touches
        .iter()
        .map(|evidence| evidence.id.as_str())
        .collect();
    let links = state.db.first_add_links(repo, change, &ids)?;
    let own = touches.into_iter().filter(|evidence| {
        links
            .get(&evidence.id)
            .is_some_and(|linked| linked == commit)
    });
    Ok(pinned(state, policy, own)?.err())
}

/// The refusal's message: the revert at `commit` lacks what `missing`
/// says, on `destination`.
pub(super) fn message(commit: &str, destination: &str, missing: &Missing) -> String {
    let lacks = match missing {
        Missing::Pin(Unpinned::NoPolicy) => format!("{destination} has no reef-policy.toml"),
        Missing::Pin(Unpinned::InvalidPolicy) => {
            format!("{destination}'s reef-policy.toml does not load")
        }
        Missing::Pin(Unpinned::NoPins) => format!("{destination}'s reef-policy.toml pins none"),
        Missing::Touch => {
            "it has none: a sign-off on its tree from before the revert does not count".to_owned()
        }
        Missing::PinnedTouch => {
            "its sign-offs were approved with passkeys that policy does not pin, or that were removed"
                .to_owned()
        }
        Missing::PinnedOrigin { touched, pinned } => format!(
            "its sign-off was approved at {touched}, where that policy does not count the passkey: it pins it at {}",
            pinned.join(" and ")
        ),
    };
    let short: String = commit.chars().take(12).collect();
    format!(
        "it reverts landed work, so it lands only when a person asks, with a sign-off on its own commit {short} approved by a passkey {destination}'s reef-policy.toml pins, even when its tree passed before; {lacks}. Accept it in the web UI, or sign it off with `reef evidence add --kind signoff --result pass --actor human --verified -r {short}` and land it again"
    )
}
