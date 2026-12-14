//! What a remote caller with a `write` token may do with each WRITE
//! method (R2.08, ADR 0049), beyond what its scope allows. The gate sees
//! only encoded bytes, so handlers check these, through [`check_create`]
//! and [`check_owned`]. [`TABLE`] names every `ACCESS_WRITE` method, and a
//! test fails when one is missing, so a new WRITE RPC is classified before
//! it ships. Callers on the socket are not affected.

use tonic::Status;

use super::{Caller, RemoteError};
use crate::error::status;
use crate::model::WorkspaceRecord;

/// A WRITE method's rule for remote callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rule {
    /// `path` must be empty: the workspace goes under the daemon's root.
    /// The new row records the caller's token.
    NoPath,
    /// The workspace must have been created by the caller's token.
    OwnWorkspace,
    /// Nothing beyond the scope: a write token writes changes, snapshots,
    /// presence, symbol uploads, evidence and artifacts, and submits jobs,
    /// in every registered repository.
    None,
    /// Session keys (R3.03): only for the operator identity the caller's
    /// token is linked to, never `human`, and none for a token with no
    /// link. The handler resolves the identity from the token
    /// (`crate::identity::issue`).
    LinkedIdentity,
    /// Job cancellation (R3.05): only jobs the caller's token submitted.
    OwnJob,
    /// A claim (R3.05): only a token linked to an operator identity, which
    /// the job records.
    LinkedToken,
    /// A claim's updates and completion (R3.05): only through the token
    /// that claimed the job, even holding its claim token.
    OwnClaim,
    /// A lifecycle transition (R3.09), decided by the handler per target:
    /// any token proposes a draft; only the token that proposed a change
    /// proposes it again, withdraws or supersedes it; nobody declines
    /// (`crate::lifecycle::transition`).
    Lifecycle,
    /// An undo (R3.26): only operations the token recorded, or that were
    /// recorded for a workspace it created, naming only its own workspace;
    /// decided by the handler (`crate::undo::scope`).
    OwnOperation,
    /// Comments and instructions (R3.12), decided by the handler per call
    /// (`crate::comments`): any token writes a note; an instruction, and a
    /// claim that takes another session's, need a token linked to an
    /// operator identity; confirm and cancel need the token that wrote it,
    /// the later moves the token that claimed it, and a claim without
    /// taking the token that proposed the change. A help request (R3.32) is
    /// written by any token and withdrawn by the token that asked; an answer
    /// is an instruction, and is claimed without taking by the token that
    /// asked.
    Comment,
    /// Refused to every remote caller (#258): a publish runs the user's git
    /// credentials, which a remote token must never reach. The handler
    /// refuses with `REMOTE_PUBLISH_DENIED` (`REMOTE_FETCH_DENIED` for a
    /// fetch, #259).
    SocketOnly,
    /// A rebase (#259): allowed, but never with its fetch, which would run
    /// the user's git credentials (S-180). The handler skips the fetch and
    /// says so in a note.
    NoFetch,
    /// Refused to a `read` or `write` token (R3.43): passkeys and approvals
    /// work only at a page's origin, the web UI's or a paired device's
    /// (R3.40). The handler refuses with `PASSKEY_OVER_REMOTE`.
    WebOnly,
    /// Only a paired device's own call (R3.40); the handler refuses any
    /// other caller with `DEVICE_REQUIRED`.
    DeviceOnly,
    /// The inbox's marks (R3.33): only for the operator identity the
    /// caller's token is linked to; refused for a token with no link
    /// (`REMOTE_IDENTITY_REQUIRED`, `crate::service::inbox`).
    InboxMark,
    /// Refused to every token (R3.40): the gate passes it to a pairing code
    /// alone (`super::pairing`).
    PairingCode,
}

/// What a paired device may do with a write of the web UI's (R3.40): its
/// call is a page's, so it passes no write the web UI's page could not, and
/// the handler checks the web row's rule too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceRule {
    /// The token is enough.
    Token,
    /// The call carries its own passkey touch at the device's RP ID, which
    /// the handler checks.
    Assertion,
    /// A passkey touch verified the device within the last 10 minutes,
    /// else the gate refuses with `DEVICE_VERIFICATION_REQUIRED`.
    Verified,
    /// Refused at the gate with `REMOTE_ACCESS_DENIED`.
    Refused,
}

/// Each write of the web UI's allowlist (`crate::web::rules::TABLE`) and what
/// a device may do with it. Every other write is refused to a device.
pub(crate) const DEVICE: &[(&str, DeviceRule)] = &[
    ("/reef.api.v1.InboxService/MarkInboxSeen", DeviceRule::Token),
    // Nothing a device registers is stored until a person on the daemon's
    // machine approves it (`crate::identity::requests`).
    (
        "/reef.api.v1.IdentityService/StartPasskeyRegistration",
        DeviceRule::Token,
    ),
    (
        "/reef.api.v1.IdentityService/RegisterPasskey",
        DeviceRule::Token,
    ),
    // Only a passkey at the device's own RP ID.
    (
        "/reef.api.v1.IdentityService/RemovePasskey",
        DeviceRule::Assertion,
    ),
    // Asking approves nothing.
    (
        "/reef.api.v1.IdentityService/RequestApproval",
        DeviceRule::Token,
    ),
    // An approve is its own touch; a decline needs a verification, which the
    // handler checks.
    (
        "/reef.api.v1.IdentityService/ResolveApproval",
        DeviceRule::Assertion,
    ),
    // The `user_verified` key its own approval issued is the touch.
    (
        "/reef.api.v1.EvidenceService/AddEvidence",
        DeviceRule::Token,
    ),
    (
        "/reef.api.v1.ChangeService/TransitionChange",
        DeviceRule::Verified,
    ),
    (
        "/reef.api.v1.CommentService/CreateComment",
        DeviceRule::Verified,
    ),
    (
        "/reef.api.v1.CommentService/UpdateInstruction",
        DeviceRule::Verified,
    ),
    (
        "/reef.api.v1.LandingService/LandChange",
        DeviceRule::Verified,
    ),
    // R3.35: conflict writes stay a person's at a computer; a phone lets a
    // resolver go on only by answering its question (R3.29).
    (
        "/reef.api.v1.ConflictService/AssignConflict",
        DeviceRule::Refused,
    ),
    (
        "/reef.api.v1.ConflictService/ReleaseConflict",
        DeviceRule::Refused,
    ),
    // R3.47: undo and revert stay on the computer (ADR 0095 decision 13): the
    // activity and landed panes are not laid out for a phone, and an undo can
    // rebase other people's changes (R3.26). Their touches are one-use since
    // #478 (ADR 0118), so that reason is gone.
    (
        "/reef.api.v1.OperationService/StartUndo",
        DeviceRule::Refused,
    ),
    (
        "/reef.api.v1.OperationService/UndoOperation",
        DeviceRule::Refused,
    ),
    (
        "/reef.api.v1.ChangeService/StartRevert",
        DeviceRule::Refused,
    ),
    (
        "/reef.api.v1.ChangeService/RevertChange",
        DeviceRule::Refused,
    ),
    // A device's passkey is approved on the daemon's machine.
    (
        "/reef.api.v1.IdentityService/ResolvePasskeyRequest",
        DeviceRule::Refused,
    ),
    // A device's own, on no other listener.
    (
        "/reef.api.v1.IdentityService/StartDeviceVerification",
        DeviceRule::Token,
    ),
    (
        "/reef.api.v1.IdentityService/VerifyDevice",
        DeviceRule::Token,
    ),
    // Its push subscription (R3.40, ADR 0119).
    ("/reef.api.v1.PushService/SubscribePush", DeviceRule::Token),
    (
        "/reef.api.v1.PushService/UnsubscribePush",
        DeviceRule::Token,
    ),
];

/// The device's rule for the write at `path`: [`DeviceRule::Refused`] for
/// every write not in [`DEVICE`].
pub(crate) fn device_rule(path: &str) -> DeviceRule {
    DEVICE
        .iter()
        .find(|(method, _)| *method == path)
        .map_or(DeviceRule::Refused, |(_, rule)| *rule)
}

/// Whether a device verified as `verified` may call the write at `path`.
pub(crate) fn device_may(path: &str, verified: bool) -> bool {
    match device_rule(path) {
        DeviceRule::Token | DeviceRule::Assertion => true,
        DeviceRule::Verified => verified,
        DeviceRule::Refused => false,
    }
}

/// Every `ACCESS_WRITE` method and its rule.
pub(crate) const TABLE: &[(&str, Rule)] = &[
    (
        "/reef.api.v1.WorkspaceService/CreateWorkspace",
        Rule::NoPath,
    ),
    (
        "/reef.api.v1.WorkspaceService/ReleaseWorkspace",
        Rule::OwnWorkspace,
    ),
    (
        "/reef.api.v1.WorkspaceService/MoveWorkspace",
        Rule::OwnWorkspace,
    ),
    (
        "/reef.api.v1.WorkspaceService/RenewLease",
        Rule::OwnWorkspace,
    ),
    (
        "/reef.api.v1.WorkspaceService/SnapshotWorkspace",
        Rule::None,
    ),
    ("/reef.api.v1.ChangeService/DescribeChange", Rule::None),
    ("/reef.api.v1.ChangeService/AbandonChange", Rule::None),
    (
        "/reef.api.v1.ChangeService/TransitionChange",
        Rule::Lifecycle,
    ),
    (
        "/reef.api.v1.OperationService/UndoOperation",
        Rule::OwnOperation,
    ),
    // A web page's one-use challenge, which no token starts: the handler
    // refuses every other channel with PASSKEY_NEEDS_WEB (#478).
    ("/reef.api.v1.OperationService/StartUndo", Rule::WebOnly),
    ("/reef.api.v1.FileService/EditFiles", Rule::None),
    ("/reef.api.v1.PresenceService/ReportPresence", Rule::None),
    ("/reef.api.v1.PresenceService/ClearPresence", Rule::None),
    ("/reef.api.v1.SymbolService/UploadScipDocuments", Rule::None),
    ("/reef.api.v1.EvidenceService/AddEvidence", Rule::None),
    ("/reef.api.v1.ArtifactService/UploadArtifact", Rule::None),
    (
        "/reef.api.v1.IdentityService/IssueSessionKey",
        Rule::LinkedIdentity,
    ),
    // R3.42: the OIDC identity in the bundle decides, not the token.
    (
        "/reef.api.v1.IdentityService/RegisterSigstoreKey",
        Rule::None,
    ),
    (
        "/reef.api.v1.ProvenanceService/DeclareProvenance",
        Rule::OwnWorkspace,
    ),
    ("/reef.api.v1.ExecutorService/SubmitJob", Rule::None),
    // Proposing is the request to land; policy decides (R3.13).
    ("/reef.api.v1.LandingService/LandChange", Rule::None),
    ("/reef.api.v1.ExecutorService/CancelJob", Rule::OwnJob),
    ("/reef.api.v1.ExecutorService/ClaimJob", Rule::LinkedToken),
    ("/reef.api.v1.ExecutorService/UpdateJob", Rule::OwnClaim),
    ("/reef.api.v1.ExecutorService/CompleteJob", Rule::OwnClaim),
    ("/reef.api.v1.CommentService/CreateComment", Rule::Comment),
    (
        "/reef.api.v1.CommentService/UpdateInstruction",
        Rule::Comment,
    ),
    (
        "/reef.api.v1.CommentService/ClaimInstruction",
        Rule::Comment,
    ),
    (
        "/reef.api.v1.CommentService/WithdrawHelpRequest",
        Rule::Comment,
    ),
    // A claim and a release name a workspace the caller's token created
    // (R3.27).
    (
        "/reef.api.v1.ConflictService/ClaimConflict",
        Rule::OwnWorkspace,
    ),
    (
        "/reef.api.v1.ConflictService/ReleaseConflict",
        Rule::OwnWorkspace,
    ),
    // Any token reassigns or queues; the handler refuses `take` (R3.27).
    ("/reef.api.v1.ConflictService/AssignConflict", Rule::None),
    // A push uses the user's git credentials (#258, S-167).
    ("/reef.api.v1.GitService/PublishChange", Rule::SocketOnly),
    ("/reef.api.v1.GitService/FetchGitRemote", Rule::SocketOnly),
    // Pushing landed history now is a local lever; a remote caller's
    // landing still pushes, where the signed policy says (R3.17, S-200).
    ("/reef.api.v1.LandingService/PushLanded", Rule::SocketOnly),
    ("/reef.api.v1.ChangeService/RebaseChange", Rule::NoFetch),
    // A write token reverts as it rebases; the revert lands only through
    // the gate (R3.47).
    ("/reef.api.v1.ChangeService/RevertChange", Rule::None),
    // A web page's one-use challenge, as StartUndo's (#478).
    ("/reef.api.v1.ChangeService/StartRevert", Rule::WebOnly),
    (
        "/reef.api.v1.IdentityService/StartPasskeyRegistration",
        Rule::WebOnly,
    ),
    (
        "/reef.api.v1.IdentityService/RegisterPasskey",
        Rule::WebOnly,
    ),
    ("/reef.api.v1.IdentityService/RemovePasskey", Rule::WebOnly),
    ("/reef.api.v1.InboxService/MarkInboxSeen", Rule::InboxMark),
    (
        "/reef.api.v1.IdentityService/RequestApproval",
        Rule::WebOnly,
    ),
    (
        "/reef.api.v1.IdentityService/ResolveApproval",
        Rule::WebOnly,
    ),
    (super::pairing::REDEEM, Rule::PairingCode),
    (
        "/reef.api.v1.IdentityService/ResolvePasskeyRequest",
        Rule::WebOnly,
    ),
    (
        "/reef.api.v1.IdentityService/StartDeviceVerification",
        Rule::DeviceOnly,
    ),
    (
        "/reef.api.v1.IdentityService/VerifyDevice",
        Rule::DeviceOnly,
    ),
    ("/reef.api.v1.PushService/SubscribePush", Rule::DeviceOnly),
    ("/reef.api.v1.PushService/UnsubscribePush", Rule::DeviceOnly),
];

/// `CreateWorkspace`'s rule: a remote caller cannot name the directory.
pub(crate) fn check_create(caller: Option<&Caller>, path: &str) -> Result<(), Status> {
    match caller {
        Some(_) if !path.is_empty() => Err(status(RemoteError::FieldDenied {
            method: TABLE[0].0.to_owned(),
            field: "path",
        })),
        _ => Ok(()),
    }
}

/// The release, move and renew rule: a remote caller acts only on
/// workspaces its token created.
pub(crate) fn check_owned(caller: Option<&Caller>, record: &WorkspaceRecord) -> Result<(), Status> {
    match caller {
        Some(caller) if record.remote_token_id.as_deref() != Some(caller.token_id.as_str()) => {
            Err(status(RemoteError::WorkspaceNotOwned {
                workspace: record.id.as_hex(),
            }))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use reef_api::v1::Access;

    use super::*;

    // R2.08 test 8.
    #[test]
    fn write_rules_table_is_complete() {
        let writes: BTreeSet<&str> = reef_api::methods()
            .filter(|path| reef_api::access(path) == Some(Access::Write))
            .collect();
        let table: BTreeSet<&str> = TABLE.iter().map(|(path, _)| *path).collect();
        assert_eq!(table, writes, "classify every ACCESS_WRITE method in TABLE");
        assert_eq!(table.len(), TABLE.len());
    }

    // R3.40 test 50.
    #[test]
    fn device_table_is_the_web_allowlist() {
        let mut web: BTreeSet<&str> = crate::web::rules::TABLE
            .iter()
            .map(|(path, _)| *path)
            .collect();
        web.insert("/reef.api.v1.IdentityService/StartDeviceVerification");
        web.insert("/reef.api.v1.IdentityService/VerifyDevice");
        let device: BTreeSet<&str> = DEVICE.iter().map(|(path, _)| *path).collect();
        assert_eq!(
            device, web,
            "say in DEVICE what a paired device may do with each write of the web allowlist"
        );
        assert_eq!(device.len(), DEVICE.len());
        let unverified: Vec<&str> = DEVICE
            .iter()
            .filter(|(path, _)| device_may(path, false))
            .map(|(path, _)| *path)
            .collect();
        assert_eq!(
            unverified,
            [
                "/reef.api.v1.InboxService/MarkInboxSeen",
                "/reef.api.v1.IdentityService/StartPasskeyRegistration",
                "/reef.api.v1.IdentityService/RegisterPasskey",
                "/reef.api.v1.IdentityService/RemovePasskey",
                "/reef.api.v1.IdentityService/RequestApproval",
                "/reef.api.v1.IdentityService/ResolveApproval",
                "/reef.api.v1.EvidenceService/AddEvidence",
                "/reef.api.v1.IdentityService/StartDeviceVerification",
                "/reef.api.v1.IdentityService/VerifyDevice",
                "/reef.api.v1.PushService/SubscribePush",
                "/reef.api.v1.PushService/UnsubscribePush",
            ]
        );
        let verified: BTreeSet<&str> = DEVICE
            .iter()
            .filter(|(path, _)| device_may(path, true))
            .map(|(path, _)| *path)
            .collect();
        for refused in [
            "/reef.api.v1.FileService/EditFiles",
            "/reef.api.v1.OperationService/StartUndo",
            "/reef.api.v1.OperationService/UndoOperation",
            "/reef.api.v1.ChangeService/StartRevert",
            "/reef.api.v1.ChangeService/RevertChange",
            "/reef.api.v1.ConflictService/AssignConflict",
            "/reef.api.v1.ConflictService/ReleaseConflict",
            "/reef.api.v1.IdentityService/ResolvePasskeyRequest",
            "/reef.api.v1.IdentityService/IssueSessionKey",
        ] {
            assert!(!device_may(refused, true), "{refused}");
            assert!(!verified.contains(refused), "{refused}");
        }
        for needs_verification in [
            "/reef.api.v1.ChangeService/TransitionChange",
            "/reef.api.v1.CommentService/CreateComment",
            "/reef.api.v1.CommentService/UpdateInstruction",
            "/reef.api.v1.LandingService/LandChange",
        ] {
            assert!(
                !device_may(needs_verification, false),
                "{needs_verification}"
            );
            assert!(device_may(needs_verification, true), "{needs_verification}");
        }
    }
}
