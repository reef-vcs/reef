//! Who an operation belongs to, and who may undo it (R3.26, ADR 0110).
//!
//! [`OpOwner::of`] reads an operation's owner from its attributes; [`check`]
//! is the whole rule, pure over the owner, the caller, and two session
//! facts; [`facts`] loads those facts from the database. The module docs of
//! [`crate::undo`] say what the rule is.

use std::fmt;

use reef_api::error as reason;
use reef_error::Advice;
use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::oplog::{self, OpEntry};

use crate::daemon::AppState;
use crate::db::DbError;
use crate::landing::instruct::safe_id;
use crate::model::{RepoId, WorkspaceId};

/// Who an operation belongs to, read from its attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpOwner {
    /// A person: the web UI's session recorded it.
    Person,
    /// The remote token that recorded it, and the Reef workspace it named.
    Token {
        /// The token's id, `reef.remote-token`.
        id: String,
        /// The workspace it named, if one is recorded.
        workspace: Option<WorkspaceId>,
    },
    /// The Reef workspace it was recorded for.
    Workspace(WorkspaceId),
    /// Nobody Reef knows: another jj client, the daemon's own bookkeeping,
    /// or a write that named no workspace, before R2.03 or since.
    Unowned,
}

impl OpOwner {
    /// The owner of `entry`: a web session's, a remote token's, a Reef
    /// workspace's, or nobody's, in that order (R3.26 decision 3).
    pub fn of(entry: &OpEntry) -> OpOwner {
        if entry
            .attributes
            .get(oplog::ATTR_WEB_SESSION)
            .is_some_and(|session| !session.is_empty())
        {
            return OpOwner::Person;
        }
        let workspace = workspace_of(entry);
        if let Some(id) = entry
            .attributes
            .get(oplog::ATTR_REMOTE_TOKEN)
            .filter(|id| !id.is_empty())
        {
            return OpOwner::Token {
                id: id.clone(),
                workspace,
            };
        }
        workspace.map_or(OpOwner::Unowned, OpOwner::Workspace)
    }

    /// What the refusal's metadata calls it: `person`, `token`, `workspace`
    /// or `unowned`.
    pub fn as_str(&self) -> &'static str {
        match self {
            OpOwner::Person => "person",
            OpOwner::Token { .. } => "token",
            OpOwner::Workspace(_) => "workspace",
            OpOwner::Unowned => "unowned",
        }
    }
}

/// The Reef workspace an operation was recorded for, from
/// [`oplog::classify`] (its attribute, jj's workspace name, or Reef's
/// description).
fn workspace_of(entry: &OpEntry) -> Option<WorkspaceId> {
    let id = oplog::classify(entry).workspace_id?;
    match id.parse::<WorkspaceId>() {
        Ok(workspace) => Some(workspace),
        Err(error) => {
            tracing::debug!(workspace = %id, %error, "an operation names no Reef workspace");
            None
        }
    }
}

/// Who asks to undo an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoCaller {
    /// A person: through the web UI, or a socket call that declares HUMAN or
    /// declares nothing with no agent name (R3.21).
    Person,
    /// An agent: any other socket call, with the workspace it named.
    Agent {
        /// The workspace it named, if any.
        workspace: Option<WorkspaceId>,
    },
    /// A remote listener's token, with the workspace it named.
    Token {
        /// The token's id.
        id: String,
        /// The workspace it named, if any.
        workspace: Option<WorkspaceId>,
    },
}

impl UndoCaller {
    /// What the refusal's metadata calls it: `agent` or `token`.
    pub fn as_str(&self) -> &'static str {
        match self {
            UndoCaller::Person => "person",
            UndoCaller::Agent { .. } => "agent",
            UndoCaller::Token { .. } => "token",
        }
    }
}

/// What the rule compares across two sessions: the identity and the
/// declared client session. A missing identity is no session at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFacts {
    /// The caller's workspace's live session, if it has one.
    pub caller: Option<(String, String)>,
    /// The owner's workspace's newest session, if it has one.
    pub owner: Option<(String, String)>,
    /// `workspace.remote_token_id` of the owner's workspace: who created
    /// it, for a token's undo of what its watcher recorded.
    pub owner_token: Option<String>,
}

/// On whose authority an undo runs: its own operation, or a person's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The caller's own operation.
    Own,
    /// A person's undo of any operation.
    Person,
}

impl Scope {
    /// The `reef.undo` attribute's value.
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Own => "own",
            Scope::Person => "person",
        }
    }
}

/// The rule: `caller` may undo `operation`, owned by `owner`, with
/// `facts`; [`Scope`] when it may, [`UndoScopeError`] when it may not.
///
/// An agent naming no workspace is refused with the hint to name one, for
/// an operation of any owner. A person is allowed everything. See the
/// module docs of [`crate::undo`] for the table.
pub fn check(
    operation: &str,
    owner: &OpOwner,
    caller: &UndoCaller,
    facts: &SessionFacts,
) -> Result<Scope, UndoScopeError> {
    let refuse = || UndoScopeError {
        operation: operation.to_owned(),
        owner: owner.clone(),
        caller: caller.clone(),
        repo: None,
    };
    match caller {
        UndoCaller::Person => Ok(Scope::Person),
        UndoCaller::Agent { workspace: None } => Err(refuse()),
        UndoCaller::Agent {
            workspace: Some(caller),
        } => match owner {
            OpOwner::Workspace(recorded) if recorded == caller => Ok(Scope::Own),
            OpOwner::Workspace(_) if same_agent(facts.caller.as_ref(), facts.owner.as_ref()) => {
                Ok(Scope::Own)
            }
            _ => Err(refuse()),
        },
        UndoCaller::Token { id, .. } => {
            let is_owner = match owner {
                OpOwner::Token { id: recorded, .. } => recorded == id,
                OpOwner::Workspace(_) => facts.owner_token.as_deref() == Some(id.as_str()),
                OpOwner::Person | OpOwner::Unowned => false,
            };
            if is_owner {
                Ok(Scope::Own)
            } else {
                Err(refuse())
            }
        }
    }
}

/// Whether two sessions are the same agent: the same identity and the same
/// non-empty declared client session (R3.27's following).
fn same_agent(caller: Option<&(String, String)>, owner: Option<&(String, String)>) -> bool {
    match (caller, owner) {
        (Some((caller_id, caller_session)), Some((owner_id, owner_session))) => {
            caller_id == owner_id && !caller_session.is_empty() && caller_session == owner_session
        }
        _ => false,
    }
}

/// The session facts [`check`] needs, read from the database. Blocking.
pub fn facts(
    state: &AppState,
    owner: &OpOwner,
    caller: &UndoCaller,
) -> Result<SessionFacts, DbError> {
    let mut facts = SessionFacts::default();
    if let UndoCaller::Agent {
        workspace: Some(caller),
    } = caller
    {
        facts.caller = session_pair(state.db.live_provenance_session(&caller.as_hex())?.as_ref());
    }
    if let OpOwner::Workspace(owner) = owner {
        facts.owner = session_pair(
            state
                .db
                .newest_provenance_session(&owner.as_hex())?
                .as_ref(),
        );
        facts.owner_token = match state.db.workspace(*owner) {
            Ok(record) => record.remote_token_id,
            // The workspace is gone and its operation remains; no token
            // owns what no row does.
            Err(DbError::NotFound { .. }) => None,
            Err(error) => return Err(error),
        };
    }
    Ok(facts)
}

/// `row`'s identity and declared client session, when it has an identity.
fn session_pair(row: Option<&crate::db::ProvenanceSessionRow>) -> Option<(String, String)> {
    let row = row?;
    row.identity_id.clone().map(|identity| {
        (
            identity,
            row.declared.client_session.clone().unwrap_or_default(),
        )
    })
}

/// An undo the caller may not make (R3.26): `PERMISSION_DENIED`, reason
/// `OPERATION_NOT_OWNED`, with the hint and the `next` for the case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoScopeError {
    /// The operation's full id.
    operation: String,
    /// Its owner.
    owner: OpOwner,
    /// The caller.
    caller: UndoCaller,
    /// The repository, for `reef op show --repo`; set by the handler.
    repo: Option<RepoId>,
}

impl UndoScopeError {
    /// With the repository the operation is in, which the handler knows.
    #[must_use]
    pub fn in_repo(mut self, repo: RepoId) -> UndoScopeError {
        self.repo = Some(repo);
        self
    }

    /// The operation's full id.
    pub fn operation(&self) -> &str {
        &self.operation
    }

    /// What the owner is, for the metadata: `person`, `token`, `workspace`
    /// or `unowned`.
    pub fn owner(&self) -> &'static str {
        self.owner.as_str()
    }

    /// The `ErrorDetail.reason` and its metadata.
    pub fn reason(&self) -> (&'static str, Vec<(&'static str, String)>) {
        let mut metadata = vec![
            ("operation_id", self.operation.clone()),
            ("owner", self.owner.as_str().to_owned()),
            ("caller", self.caller.as_str().to_owned()),
        ];
        if let OpOwner::Workspace(workspace) = &self.owner {
            metadata.push(("workspace_id", workspace.as_hex()));
        }
        (reason::OPERATION_NOT_OWNED, metadata)
    }

    /// The hint and the command that follows it.
    pub fn advice(&self) -> Advice {
        if matches!(self.caller, UndoCaller::Agent { workspace: None }) {
            let mut next = vec![
                "reef".to_owned(),
                "op".to_owned(),
                "show".to_owned(),
                safe_id(&self.operation),
            ];
            if let Some(repo) = self.repo {
                next.push("--repo".to_owned());
                next.push(safe_id(&repo.as_hex()));
            }
            return Advice::run(
                "Name your workspace (run it in the workspace, or --workspace): an agent undoes \
                 only operations recorded for its own workspace.",
                next,
            );
        }
        if let UndoCaller::Token { .. } = &self.caller {
            // The brief's sentence for a token, whichever owner it met.
            return self.ask(
                "Through the remote listener, a token undoes only the operations it recorded or \
                 that were recorded for a workspace it created. A person undoes others from the \
                 web UI."
                    .to_owned(),
            );
        }
        self.ask(self.agent_hint())
    }

    /// The hint a refused agent reads, by the operation's owner.
    fn agent_hint(&self) -> String {
        let short: String = self.operation.chars().take(12).collect();
        match &self.owner {
            OpOwner::Workspace(workspace) => format!(
                "Operation {short} was recorded for workspace {workspace}, not yours: an agent \
                 undoes only its own operations. Ask a person to undo it: from the web UI's \
                 Activity tab with a passkey touch, or with `reef undo` at a terminal."
            ),
            OpOwner::Unowned => format!(
                "Operation {short} was made by no workspace: another jj client, the daemon, or a \
                 write that named none, so only a person undoes it."
            ),
            OpOwner::Person => {
                format!("Operation {short} was made by a person, so only a person undoes it.")
            }
            OpOwner::Token { .. } => format!(
                "Operation {short} was made through a remote token, so only a person undoes it."
            ),
        }
    }

    /// The `reef ask` a refused caller runs, with `hint`: a help request to a
    /// person, what it tried, and its question.
    fn ask(&self, hint: String) -> Advice {
        let short: String = self.operation.chars().take(12).collect();
        let message = match &self.owner {
            OpOwner::Workspace(_) => format!(
                "Operation {short} was recorded for another workspace, so only a person can \
                 undo it."
            ),
            OpOwner::Person => {
                format!("Operation {short} was made by a person, so only a person can undo it.")
            }
            OpOwner::Token { .. } => format!(
                "Operation {short} was made through another remote token, so only a person can \
                 undo it."
            ),
            OpOwner::Unowned => {
                format!("Operation {short} was made by no workspace, so only a person can undo it.")
            }
        };
        Advice::run(
            hint,
            [
                "reef",
                "ask",
                "--reason",
                "decision",
                "-m",
                &message,
                "--tried",
                &format!("reef undo {}", safe_id(&self.operation)),
                "--question",
                &format!("Will you undo operation {short}? (reef ui, Activity)"),
            ],
        )
    }
}

impl fmt::Display for UndoScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "operation {} was not {}'s to undo",
            self.operation,
            self.caller.as_str()
        )
    }
}

impl std::error::Error for UndoScopeError {}

impl Classify for UndoScopeError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::PermissionDenied
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use reef_lib::jj::oplog::{ATTR_AGENT, ATTR_REMOTE_TOKEN, ATTR_WEB_SESSION, ATTR_WORKSPACE};

    use super::*;

    fn workspace(text: &str) -> WorkspaceId {
        text.parse().unwrap()
    }

    fn entry(attributes: &[(&str, &str)]) -> OpEntry {
        OpEntry {
            id: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
            parents: Vec::new(),
            description: "test".to_owned(),
            start: std::time::UNIX_EPOCH,
            end: std::time::UNIX_EPOCH,
            hostname: String::new(),
            username: String::new(),
            is_snapshot: false,
            workspace: None,
            attributes: attributes
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn check(
        owner: &OpOwner,
        caller: &UndoCaller,
        facts: &SessionFacts,
    ) -> Result<Scope, UndoScopeError> {
        super::check(
            "0123456789abcdef0123456789abcdef01234567",
            owner,
            caller,
            facts,
        )
    }

    fn agent(id: Option<&str>) -> UndoCaller {
        UndoCaller::Agent {
            workspace: id.map(workspace),
        }
    }

    // 1
    #[test]
    fn owner_table_an_agent_undoes_its_own() {
        assert_eq!(
            check(
                &OpOwner::Workspace(workspace("aaaa000000000001")),
                &agent(Some("aaaa000000000001")),
                &SessionFacts::default()
            ),
            Ok(Scope::Own)
        );
    }

    // 2
    #[test]
    fn owner_table_another_workspace_is_refused() {
        let error = check(
            &OpOwner::Workspace(workspace("aaaa000000000002")),
            &agent(Some("aaaa000000000001")),
            &SessionFacts::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(error.owner(), "workspace");
        let (_, metadata) = error.reason();
        assert_eq!(
            metadata[0],
            (
                "operation_id",
                "0123456789abcdef0123456789abcdef01234567".to_owned()
            )
        );
        assert!(error.advice().hint.contains("workspace aaaa000000000002"));
        assert_eq!(
            error.advice().next[..4],
            [
                "reef".to_owned(),
                "ask".to_owned(),
                "--reason".to_owned(),
                "decision".to_owned()
            ]
        );
    }

    // 3
    #[test]
    fn owner_table_follows_the_same_client_session() {
        let owner = OpOwner::Workspace(workspace("aaaa000000000002"));
        let caller = agent(Some("aaaa000000000001"));
        let facts = |caller_identity: &str,
                     caller_session: &str,
                     owner_identity: &str,
                     owner_session: &str| SessionFacts {
            caller: Some((caller_identity.to_owned(), caller_session.to_owned())),
            owner: Some((owner_identity.to_owned(), owner_session.to_owned())),
            owner_token: None,
        };
        assert_eq!(
            check(&owner, &caller, &facts("id-1", "s1", "id-1", "s1")),
            Ok(Scope::Own)
        );
        assert!(check(&owner, &caller, &facts("id-1", "", "id-1", "s1")).is_err());
        assert!(check(&owner, &caller, &facts("id-1", "s1", "id-1", "")).is_err());
        assert!(check(&owner, &caller, &facts("id-2", "s1", "id-1", "s1")).is_err());
    }

    // 4
    #[test]
    fn owner_table_an_agent_naming_no_workspace() {
        for owner in [
            OpOwner::Workspace(workspace("aaaa000000000001")),
            OpOwner::Person,
            OpOwner::Token {
                id: "tok".to_owned(),
                workspace: None,
            },
            OpOwner::Unowned,
        ] {
            let error = check(&owner, &agent(None), &SessionFacts::default()).unwrap_err();
            assert_eq!(error.owner(), owner.as_str());
            assert!(error.advice().hint.contains("Name your workspace"));
            assert_eq!(
                error.advice().next[..3],
                ["reef".to_owned(), "op".to_owned(), "show".to_owned()]
            );
        }
    }

    // 5
    #[test]
    fn owner_table_nobody_owns_an_outsiders_operation() {
        let entry = entry(&[(ATTR_AGENT, "reef-lifecycle")]);
        assert_eq!(OpOwner::of(&entry), OpOwner::Unowned);
        let error = check(
            &OpOwner::Unowned,
            &agent(Some("aaaa000000000001")),
            &SessionFacts::default(),
        )
        .unwrap_err();
        assert_eq!(error.owner(), "unowned");
        assert_eq!(
            check(
                &OpOwner::Unowned,
                &UndoCaller::Person,
                &SessionFacts::default()
            ),
            Ok(Scope::Person)
        );
    }

    // 6
    #[test]
    fn owner_table_a_web_session_is_a_persons() {
        let entry = entry(&[(ATTR_WEB_SESSION, "fedcba9876543210")]);
        assert_eq!(OpOwner::of(&entry), OpOwner::Person);
        let error = check(
            &OpOwner::Person,
            &agent(Some("aaaa000000000001")),
            &SessionFacts::default(),
        )
        .unwrap_err();
        assert_eq!(error.owner(), "person");
        assert!(error.advice().hint.contains("made by a person"));
    }

    // 7
    #[test]
    fn owner_table_tokens_undo_their_own() {
        let own = OpOwner::Token {
            id: "tok-t".to_owned(),
            workspace: None,
        };
        let recorded = entry(&[
            (ATTR_REMOTE_TOKEN, "tok-t"),
            (ATTR_WORKSPACE, "aaaa000000000001"),
        ]);
        assert_eq!(
            OpOwner::of(&recorded),
            OpOwner::Token {
                id: "tok-t".to_owned(),
                workspace: Some(workspace("aaaa000000000001")),
            }
        );
        let caller = |id: &str| UndoCaller::Token {
            id: id.to_owned(),
            workspace: None,
        };
        assert_eq!(
            check(&own, &caller("tok-t"), &SessionFacts::default()),
            Ok(Scope::Own)
        );
        let error = check(&own, &caller("tok-u"), &SessionFacts::default()).unwrap_err();
        assert_eq!(error.owner(), "token");
        assert_eq!(error.reason().1[2], ("caller", "token".to_owned()));
        // A workspace row's token owns what its watcher recorded, with no
        // token attribute.
        assert_eq!(OpOwner::of(&entry(&[])), OpOwner::Unowned);
        let facts = SessionFacts {
            owner_token: Some("tok-t".to_owned()),
            ..SessionFacts::default()
        };
        assert_eq!(
            check(
                &OpOwner::Workspace(workspace("aaaa000000000001")),
                &caller("tok-t"),
                &facts
            ),
            Ok(Scope::Own)
        );
        // A socket workspace is nobody's token.
        assert!(
            check(
                &OpOwner::Workspace(workspace("aaaa000000000001")),
                &caller("tok-t"),
                &SessionFacts::default()
            )
            .is_err()
        );
        assert!(check(&OpOwner::Person, &caller("tok-t"), &SessionFacts::default()).is_err());
    }

    // 8
    #[test]
    fn owner_table_a_person_undoes_anything() {
        let owners = [
            OpOwner::Workspace(workspace("aaaa000000000001")),
            OpOwner::Person,
            OpOwner::Token {
                id: "tok".to_owned(),
                workspace: None,
            },
            OpOwner::Unowned,
        ];
        for owner in owners {
            assert_eq!(
                check(&owner, &UndoCaller::Person, &SessionFacts::default()),
                Ok(Scope::Person)
            );
        }
    }

    // 9
    #[test]
    fn owner_table_reads_jjs_workspace_name() {
        let mut entry = entry(&[]);
        entry.workspace = Some("reef-aaaa000000000001".to_owned());
        entry.description = "snapshot working copy".to_owned();
        assert_eq!(
            OpOwner::of(&entry),
            OpOwner::Workspace(workspace("aaaa000000000001"))
        );
    }

    // 10
    #[test]
    fn person_caller_reads_the_socket_rule() {
        use crate::lifecycle::{Actor, person_caller};
        assert!(person_caller(Some(Actor::Human), Some("claude"), false));
        assert!(!person_caller(Some(Actor::Agent), Some("claude"), false));
        assert!(!person_caller(None, Some("claude"), false));
        assert!(person_caller(None, None, false));
        assert!(person_caller(None, None, true));
        // DAEMON is read as UNSPECIFIED: actor_of maps it to None.
        assert!(person_caller(None, None, false));
        assert!(person_caller(Some(Actor::Human), None, false));
    }

    #[test]
    fn the_refusal_names_the_operation_and_the_caller() {
        let error = check(
            &OpOwner::Token {
                id: "tok".to_owned(),
                workspace: None,
            },
            &agent(Some("aaaa000000000001")),
            &SessionFacts::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.operation(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        let (reason, metadata) = error.reason();
        assert_eq!(reason, "OPERATION_NOT_OWNED");
        assert_eq!(metadata[0].0, "operation_id");
        assert_eq!(metadata[1], ("owner", "token".to_owned()));
        assert_eq!(metadata[2], ("caller", "agent".to_owned()));
    }
}
