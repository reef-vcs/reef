//! The web listener's allowlist of writes (R3.43, ADR 0085; R3.31, ADR
//! 0086): beside every `ACCESS_READ` method, step 8 of the gate passes the
//! methods of [`TABLE`], and refuses every other WRITE and every ADMIN
//! method with `WEB_ACCESS_DENIED`. The gate sees only encoded bytes, so
//! each row's rule is the handler's to check, with the request's
//! [`super::Caller`]; the rows are what a browser holding a session may
//! change. A call a row's rule refuses is `WEB_ACCESS_DENIED` too, naming
//! the rule ([`denied`]).
//!
//! `IssueSessionKey` is not here: a browser gets a key only through an
//! approval, bound to one sign-off. Publishing, fetching, pushing and
//! creating workspaces, which run the user's git credentials or tools,
//! never are. R3.47 adds a person's undo and revert, each with a passkey
//! touch.

use reef_api::v1::{
    AssignConflictRequest, CommentKind, CreateCommentRequest, LandChangeRequest, LifecycleState,
    ReleaseConflictRequest, RevertChangeRequest, TransitionActor, TransitionChangeRequest,
    UndoOperationRequest, UpdateInstructionRequest,
};

/// A row's rule, checked by its handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rule {
    /// A person identity; empty is the default person
    /// (`crate::identity::passkeys`).
    PersonIdentity,
    /// The registration challenge this web UI session started; an
    /// assertion by one of the identity's passkeys when it has one.
    OwnChallenge,
    /// An assertion by one of the passkey's identity's live passkeys.
    PasskeyAssertion,
    /// A person identity, and a statement whose subject is the revision's
    /// tree (`crate::identity::approvals`).
    ApprovalRequest,
    /// Any pending approval, the CLI's or a browser's; an approve needs a
    /// valid assertion by a live passkey of the approval's identity.
    ApprovalResolution,
    /// Evidence signed by a `user_verified` key, for the statement and the
    /// change its passkey approved (`crate::service::evidence`).
    PresenceEvidence,
    /// A decline, at the commit the page showed ([`check_decline`]).
    Decline,
    /// An instruction's confirm or cancel, as the socket's rules allow
    /// them; never a claimer's release, start or finish
    /// ([`check_confirm`], `crate::comments::update`).
    Confirm,
    /// A person's note, instruction or answer, waiting for its confirm
    /// ([`check_comment`]).
    Comment,
    /// A landing a person asks for, at the commit the page showed
    /// ([`check_land`]), of a tree a sign-off is on that a passkey the
    /// destination pins approved, which the landing's gate checks once it
    /// knows the destination (`crate::landing`, `VERIFIED_SIGNOFF_REQUIRED`).
    Land,
    /// The default person's inbox marks, moved forward only and never past
    /// the newest transition (`crate::db::inbox`); the request has no other
    /// field (R3.33).
    Seen,
    /// A person's takeover, go-ahead (with attempts) or queueing, at the
    /// conflict the page showed, naming no workspace ([`check_assign`],
    /// R3.35); never an assignment to a workspace or a priority.
    Assign,
    /// A person giving back what they took, naming no workspace
    /// ([`check_give_back`]); that the caller took it is
    /// `crate::assign::release`'s check.
    GiveBack,
    /// A person's undo of one operation, naming no workspace, carrying a
    /// passkey touch over the repository and the operation
    /// ([`check_undo`]); that the touch is a live passkey's over that
    /// operation is `crate::identity::Identities::verify_undo`'s check
    /// (R3.47).
    Undo,
    /// A person's revert, proposed at once, at the destination head the
    /// page showed, carrying a passkey touch ([`check_revert`]); that the
    /// touch is a live passkey's over that revert is
    /// `crate::identity::Identities::verify_revert`'s check (R3.47).
    Revert,
    /// A person's one-use challenge for an undo or a revert, for this page
    /// (`crate::identity::touches`, #478).
    TouchStart,
    /// A paired device's pending passkey request, approved by an assertion
    /// of a live passkey of its identity at this page's RP ID, or confirmed
    /// with none when the identity has none there, or declined
    /// (`crate::identity::requests`, R3.40).
    PasskeyRequest,
    /// A paired device's own call, refused to every web session: the push
    /// subscription (R3.40).
    DeviceOnly,
}

impl Rule {
    /// The rule's name, in a refusal's metadata.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Rule::PersonIdentity => "person_identity",
            Rule::OwnChallenge => "own_challenge",
            Rule::PasskeyAssertion => "passkey_assertion",
            Rule::ApprovalRequest => "approval_request",
            Rule::ApprovalResolution => "approval_resolution",
            Rule::PresenceEvidence => "presence_evidence",
            Rule::Decline => "decline",
            Rule::Confirm => "confirm",
            Rule::Comment => "comment",
            Rule::Land => "land",
            Rule::Seen => "seen",
            Rule::Assign => "assign",
            Rule::GiveBack => "give_back",
            Rule::Undo => "undo",
            Rule::Revert => "revert",
            Rule::TouchStart => "touch_start",
            Rule::PasskeyRequest => "passkey_request",
            Rule::DeviceOnly => "device_only",
        }
    }
}

/// The writes the web listener passes, and their rules.
pub(crate) const TABLE: &[(&str, Rule)] = &[
    (
        "/reef.api.v1.IdentityService/ResolvePasskeyRequest",
        Rule::PasskeyRequest,
    ),
    (
        "/reef.api.v1.IdentityService/StartPasskeyRegistration",
        Rule::PersonIdentity,
    ),
    (
        "/reef.api.v1.IdentityService/RegisterPasskey",
        Rule::OwnChallenge,
    ),
    (
        "/reef.api.v1.IdentityService/RemovePasskey",
        Rule::PasskeyAssertion,
    ),
    (
        "/reef.api.v1.IdentityService/RequestApproval",
        Rule::ApprovalRequest,
    ),
    (
        "/reef.api.v1.IdentityService/ResolveApproval",
        Rule::ApprovalResolution,
    ),
    (
        "/reef.api.v1.EvidenceService/AddEvidence",
        Rule::PresenceEvidence,
    ),
    ("/reef.api.v1.ChangeService/TransitionChange", Rule::Decline),
    ("/reef.api.v1.CommentService/CreateComment", Rule::Comment),
    (
        "/reef.api.v1.CommentService/UpdateInstruction",
        Rule::Confirm,
    ),
    ("/reef.api.v1.LandingService/LandChange", Rule::Land),
    ("/reef.api.v1.InboxService/MarkInboxSeen", Rule::Seen),
    ("/reef.api.v1.ConflictService/AssignConflict", Rule::Assign),
    (
        "/reef.api.v1.ConflictService/ReleaseConflict",
        Rule::GiveBack,
    ),
    ("/reef.api.v1.OperationService/StartUndo", Rule::TouchStart),
    ("/reef.api.v1.OperationService/UndoOperation", Rule::Undo),
    ("/reef.api.v1.ChangeService/StartRevert", Rule::TouchStart),
    ("/reef.api.v1.ChangeService/RevertChange", Rule::Revert),
    ("/reef.api.v1.PushService/SubscribePush", Rule::DeviceOnly),
    ("/reef.api.v1.PushService/UnsubscribePush", Rule::DeviceOnly),
];

/// [`Rule::DeviceOnly`]: a paired device's own call, refused to a web
/// session.
pub(crate) fn check_device_only(web: bool, method: &str) -> Result<(), super::WebError> {
    refuse(web, true, method, Rule::DeviceOnly)
}

/// A web call `rule` refuses.
pub(crate) fn denied(method: &str, rule: Rule) -> super::WebError {
    super::WebError::RuleDenied {
        method: method.to_owned(),
        rule: rule.as_str(),
    }
}

/// Whether a web request's declared actor is a person's: `HUMAN`, or none,
/// which is a person's since a web call carries no agent name.
fn person(actor: TransitionActor) -> bool {
    matches!(actor, TransitionActor::Human | TransitionActor::Unspecified)
}

fn refuse(web: bool, refused: bool, method: &str, rule: Rule) -> Result<(), super::WebError> {
    if web && refused {
        return Err(denied(method, rule));
    }
    Ok(())
}

/// [`Rule::Decline`]: through the web listener, `TransitionChange` only
/// declines, by a person, at the commit the person saw, naming no
/// workspace, so a page cannot propose, withdraw or supersede for an
/// agent, decline a tree nobody looked at, or record a workspace's session
/// on a person's decline.
pub(crate) fn check_decline(
    web: bool,
    request: &TransitionChangeRequest,
) -> Result<(), super::WebError> {
    let refused = request.to() != LifecycleState::Declined
        || request.expected_commit_id.trim().is_empty()
        || !person(request.actor())
        || !request.workspace.is_empty();
    refuse(
        web,
        refused,
        "/reef.api.v1.ChangeService/TransitionChange",
        Rule::Decline,
    )
}

/// [`Rule::Comment`]: through the web listener, `CreateComment` writes a
/// person's note, instruction or answer. It never asks for help, which is
/// an agent's, never speaks as a workspace's or a client's session, and
/// never confirms an instruction in the same call: the page shows the
/// estimate first.
pub(crate) fn check_comment(
    web: bool,
    request: &CreateCommentRequest,
) -> Result<(), super::WebError> {
    let refused = !person(request.actor())
        || request.kind() == CommentKind::HelpRequest
        || request.confirm
        || !request.workspace.is_empty()
        || !request.client_session.is_empty();
    refuse(
        web,
        refused,
        "/reef.api.v1.CommentService/CreateComment",
        Rule::Comment,
    )
}

/// [`Rule::Confirm`]'s part a request shows: naming no workspace and
/// declaring a person's actor. That the move is a confirm or a cancel
/// needs the instruction's state, so `crate::comments::update` checks it.
pub(crate) fn check_confirm(
    web: bool,
    request: &UpdateInstructionRequest,
) -> Result<(), super::WebError> {
    refuse(
        web,
        !request.workspace.is_empty() || !person(request.actor()),
        "/reef.api.v1.CommentService/UpdateInstruction",
        Rule::Confirm,
    )
}

/// [`Rule::Land`]'s part a request shows: through the web listener,
/// `LandChange` lands what a person saw: by a person, at a named commit,
/// naming no workspace. That a person touched a pinned passkey for that
/// commit's tree needs its evidence and the destination's policy, so the
/// landing checks it.
pub(crate) fn check_land(web: bool, request: &LandChangeRequest) -> Result<(), super::WebError> {
    // A request naming no revision is the handler's to refuse; it still
    // names no workspace, whose refresh the handler would run first.
    let refused = !request.workspace.is_empty()
        || (!request.revision.trim().is_empty()
            && (request.expected_commit_id.trim().is_empty() || !person(request.actor())));
    refuse(
        web,
        refused,
        "/reef.api.v1.LandingService/LandChange",
        Rule::Land,
    )
}

/// [`Rule::Assign`]: through the web listener, `AssignConflict` takes a
/// conflict over, gives the go-ahead (with `attempts` only then), or queues
/// it, by a person, at a named conflict id, naming no workspace, with no
/// priority, so a page cannot hand a conflict to an agent's workspace,
/// reorder the queue, or act on a conflict nobody looked at (R3.35).
pub(crate) fn check_assign(
    web: bool,
    request: &AssignConflictRequest,
) -> Result<(), super::WebError> {
    use reef_api::v1::assign_conflict_request::Target;
    let target_ok = matches!(
        request.target,
        Some(Target::Take(true) | Target::Allow(true) | Target::Queue(true))
    );
    let attempts_ok =
        request.attempts.is_none() || matches!(request.target, Some(Target::Allow(true)));
    let refused = !target_ok
        || !attempts_ok
        || request.priority.is_some()
        || request.expected_conflict_id.trim().is_empty()
        || !request.caller_workspace.is_empty()
        || !person(request.actor());
    refuse(
        web,
        refused,
        "/reef.api.v1.ConflictService/AssignConflict",
        Rule::Assign,
    )
}

/// [`Rule::GiveBack`]: through the web listener, `ReleaseConflict` names no
/// workspace and declares a person's actor; that the caller took it is
/// `crate::assign::release`'s check.
pub(crate) fn check_give_back(
    web: bool,
    request: &ReleaseConflictRequest,
) -> Result<(), super::WebError> {
    refuse(
        web,
        !request.workspace.is_empty() || !person(request.actor()),
        "/reef.api.v1.ConflictService/ReleaseConflict",
        Rule::GiveBack,
    )
}

/// [`Rule::Undo`]: through the web listener, `UndoOperation` names no
/// workspace, whose session the undo would snapshot and check out, and
/// carries `presence` over the 32-byte `challenge` `StartUndo` issued this
/// page, so a page never undoes without a person's touch (R3.47, #478).
pub(crate) fn check_undo(web: bool, request: &UndoOperationRequest) -> Result<(), super::WebError> {
    refuse(
        web,
        !request.workspace.is_empty()
            || request.presence.is_none()
            || request.challenge.len() != 32,
        "/reef.api.v1.OperationService/UndoOperation",
        Rule::Undo,
    )
}

/// [`Rule::Revert`]: through the web listener, `RevertChange` is a
/// person's, proposes what it makes, names the destination head the page
/// showed, and carries a passkey touch over the 32-byte `challenge`
/// `StartRevert` issued this page (R3.47, #478).
pub(crate) fn check_revert(
    web: bool,
    request: &RevertChangeRequest,
) -> Result<(), super::WebError> {
    let refused = request.presence.is_none()
        || request.challenge.len() != 32
        || !request.propose
        || request.expected_destination_commit.trim().is_empty()
        || !person(request.actor());
    refuse(
        web,
        refused,
        "/reef.api.v1.ChangeService/RevertChange",
        Rule::Revert,
    )
}

/// The rule of the write at `path`, when the web listener passes it.
pub(crate) fn rule(path: &str) -> Option<Rule> {
    TABLE
        .iter()
        .find(|(method, _)| *method == path)
        .map(|(_, rule)| *rule)
}

#[cfg(test)]
mod tests {
    use reef_api::v1::Access;

    use super::*;

    /// The rule a refusal names.
    fn refused_rule(error: crate::web::WebError) -> &'static str {
        match error {
            crate::web::WebError::RuleDenied { rule, .. } => rule,
            other => panic!("expected a rule denial, got {other:?}"),
        }
    }

    #[test]
    fn rows_are_writes_and_not_issuance() {
        for (path, _) in TABLE {
            assert_eq!(reef_api::access(path), Some(Access::Write), "{path}");
        }
        assert_eq!(rule("/reef.api.v1.IdentityService/IssueSessionKey"), None);
    }

    #[test]
    fn web_transitions_only_decline_by_a_person_at_a_commit() {
        let decline = TransitionChangeRequest {
            to: LifecycleState::Declined.into(),
            expected_commit_id: "0123abcd".to_owned(),
            ..TransitionChangeRequest::default()
        };
        assert!(check_decline(true, &decline).is_ok());
        for refused in [
            TransitionChangeRequest {
                to: LifecycleState::Withdrawn.into(),
                ..decline.clone()
            },
            TransitionChangeRequest {
                expected_commit_id: " ".to_owned(),
                ..decline.clone()
            },
            TransitionChangeRequest {
                actor: TransitionActor::Agent.into(),
                ..decline.clone()
            },
            TransitionChangeRequest {
                workspace: "6ce393d29a64e06c".to_owned(),
                ..decline.clone()
            },
        ] {
            assert!(check_decline(true, &refused).is_err(), "{refused:?}");
            assert!(
                check_decline(false, &refused).is_ok(),
                "the socket is not the web"
            );
        }
    }

    #[test]
    fn web_landings_are_a_persons_at_a_commit() {
        let land = LandChangeRequest {
            revision: "0123abcd".to_owned(),
            expected_commit_id: "0123abcd".to_owned(),
            ..LandChangeRequest::default()
        };
        assert!(check_land(true, &land).is_ok());
        for refused in [
            LandChangeRequest {
                expected_commit_id: String::new(),
                ..land.clone()
            },
            LandChangeRequest {
                actor: TransitionActor::Agent.into(),
                ..land.clone()
            },
            LandChangeRequest {
                workspace: "6ce393d29a64e06c".to_owned(),
                ..land.clone()
            },
            LandChangeRequest {
                workspace: "6ce393d29a64e06c".to_owned(),
                ..LandChangeRequest::default()
            },
        ] {
            assert!(check_land(true, &refused).is_err(), "{refused:?}");
            assert!(
                check_land(false, &refused).is_ok(),
                "the socket is not the web"
            );
        }
        let confirm = UpdateInstructionRequest {
            workspace: "6ce393d29a64e06c".to_owned(),
            ..UpdateInstructionRequest::default()
        };
        assert!(check_confirm(true, &confirm).is_err());
        assert!(check_confirm(false, &confirm).is_ok());
        // A page cannot declare an agent's confirm or give-back (#459).
        let agent_confirm = UpdateInstructionRequest {
            actor: TransitionActor::Agent.into(),
            ..UpdateInstructionRequest::default()
        };
        let error = check_confirm(true, &agent_confirm).unwrap_err();
        assert_eq!(refused_rule(error), "confirm");
        assert!(check_confirm(false, &agent_confirm).is_ok());
    }

    #[test]
    fn web_comments_are_a_persons_and_unconfirmed() {
        let note = CreateCommentRequest {
            kind: CommentKind::Note.into(),
            text: "looks right".to_owned(),
            ..CreateCommentRequest::default()
        };
        assert!(check_comment(true, &note).is_ok());
        for refused in [
            CreateCommentRequest {
                actor: TransitionActor::Agent.into(),
                ..note.clone()
            },
            CreateCommentRequest {
                kind: CommentKind::HelpRequest.into(),
                ..note.clone()
            },
            CreateCommentRequest {
                confirm: true,
                ..note.clone()
            },
            CreateCommentRequest {
                workspace: "6ce393d29a64e06c".to_owned(),
                ..note.clone()
            },
            CreateCommentRequest {
                client_session: "s-1".to_owned(),
                ..note.clone()
            },
        ] {
            assert!(check_comment(true, &refused).is_err(), "{refused:?}");
            assert!(
                check_comment(false, &refused).is_ok(),
                "the socket is not the web"
            );
        }
    }

    // R3.35 test 1 (S-334): a web caller may take a conflict over, give the
    // go-ahead or queue it, as a person, at a named conflict; nothing else.
    #[test]
    fn web_assignments_are_a_persons_take_allow_or_queue_at_a_conflict() {
        use reef_api::v1::assign_conflict_request::Target;

        fn request(target: Option<Target>) -> AssignConflictRequest {
            AssignConflictRequest {
                expected_conflict_id: "cfl_1".to_owned(),
                target,
                ..AssignConflictRequest::default()
            }
        }

        for target in [Target::Take(true), Target::Allow(true), Target::Queue(true)] {
            let allowed = request(Some(target));
            assert!(check_assign(true, &allowed).is_ok(), "{allowed:?}");
        }
        let with_attempts = AssignConflictRequest {
            attempts: Some(2),
            ..request(Some(Target::Allow(true)))
        };
        assert!(check_assign(true, &with_attempts).is_ok());

        let refused = [
            request(None),
            request(Some(Target::Workspace("ws".to_owned()))),
            request(Some(Target::Take(false))),
            request(Some(Target::Allow(false))),
            request(Some(Target::Queue(false))),
            AssignConflictRequest {
                priority: Some(5),
                ..request(None)
            },
            AssignConflictRequest {
                priority: Some(5),
                ..request(Some(Target::Queue(true)))
            },
            AssignConflictRequest {
                attempts: Some(1),
                ..request(Some(Target::Take(true)))
            },
            AssignConflictRequest {
                expected_conflict_id: " ".to_owned(),
                ..request(Some(Target::Take(true)))
            },
            AssignConflictRequest {
                caller_workspace: "ws".to_owned(),
                ..request(Some(Target::Take(true)))
            },
            AssignConflictRequest {
                actor: TransitionActor::Agent.into(),
                ..request(Some(Target::Take(true)))
            },
        ];
        for refused in &refused {
            let error = check_assign(true, refused).unwrap_err();
            assert_eq!(refused_rule(error), "assign", "{refused:?}");
            assert!(
                check_assign(false, refused).is_ok(),
                "the socket is not the web: {refused:?}"
            );
        }
    }

    // R3.35 test 2: a web give-back names no workspace and declares a
    // person's actor; only the person's own takeover is given back, which
    // `assign::release` checks.
    #[test]
    fn web_give_backs_name_no_workspace() {
        let release = ReleaseConflictRequest {
            assignment: "asg_1".to_owned(),
            ..ReleaseConflictRequest::default()
        };
        assert!(check_give_back(true, &release).is_ok());
        for refused in [
            ReleaseConflictRequest {
                workspace: "ws".to_owned(),
                ..release.clone()
            },
            ReleaseConflictRequest {
                actor: TransitionActor::Agent.into(),
                ..release.clone()
            },
        ] {
            let error = check_give_back(true, &refused).unwrap_err();
            assert_eq!(refused_rule(error), "give_back");
            assert!(check_give_back(false, &refused).is_ok());
        }
    }

    // R3.47 test 1 (S-348): a web undo carries a touch and names no
    // workspace; the socket's undo is unchanged.
    #[test]
    fn web_undos_carry_a_touch_and_no_workspace() {
        let undo = UndoOperationRequest {
            operation_id: "ab".to_owned(),
            presence: Some(reef_api::v1::PasskeyAssertion::default()),
            challenge: vec![0; 32],
            ..UndoOperationRequest::default()
        };
        assert!(check_undo(true, &undo).is_ok());
        for refused in [
            UndoOperationRequest {
                presence: None,
                challenge: Vec::new(),
                ..undo.clone()
            },
            UndoOperationRequest {
                workspace: "ws".to_owned(),
                ..undo.clone()
            },
            UndoOperationRequest {
                challenge: Vec::new(),
                ..undo.clone()
            },
            UndoOperationRequest {
                challenge: vec![0; 31],
                ..undo.clone()
            },
        ] {
            let error = check_undo(true, &refused).unwrap_err();
            assert_eq!(refused_rule(error), "undo", "{refused:?}");
            assert!(
                check_undo(false, &refused).is_ok(),
                "the socket is not the web: {refused:?}"
            );
        }
        assert!(check_undo(false, &undo).is_ok());
    }

    // R3.47 test 42 (S-353): a web revert is a person's, proposed, at a
    // head, with a touch; the socket's revert is unchanged.
    #[test]
    fn web_reverts_are_a_persons_proposed_with_a_touch_at_a_head() {
        let revert = RevertChangeRequest {
            repo: "r".to_owned(),
            expected_destination_commit: "ab".repeat(20),
            commits: vec!["cd".repeat(20)],
            propose: true,
            actor: TransitionActor::Human.into(),
            presence: Some(reef_api::v1::PasskeyAssertion::default()),
            challenge: vec![0; 32],
            ..RevertChangeRequest::default()
        };
        assert!(check_revert(true, &revert).is_ok());
        for refused in [
            RevertChangeRequest {
                presence: None,
                challenge: Vec::new(),
                ..revert.clone()
            },
            RevertChangeRequest {
                propose: false,
                ..revert.clone()
            },
            RevertChangeRequest {
                expected_destination_commit: " ".to_owned(),
                ..revert.clone()
            },
            RevertChangeRequest {
                actor: TransitionActor::Agent.into(),
                ..revert.clone()
            },
            RevertChangeRequest {
                challenge: Vec::new(),
                ..revert.clone()
            },
        ] {
            let error = check_revert(true, &refused).unwrap_err();
            assert_eq!(refused_rule(error), "revert", "{refused:?}");
            assert!(
                check_revert(false, &refused).is_ok(),
                "the socket is not the web: {refused:?}"
            );
        }
    }
}
