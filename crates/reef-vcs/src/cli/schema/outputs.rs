//! What every leaf command prints, in each form ([`OUTPUTS`]): with `-o
//! json`, with `-o brief`, and on a pipe without `-o` (ADR 0045). The
//! schemas come from the types that print, so they cannot drift; a test
//! runs the commands and checks their output against them.
//!
//! Every PR that adds a command adds its row here; a test fails until it
//! does.

use reef_client::backup::Manifest;
use reef_client::brief;
use reef_client::json::{self, Proposal, ProposalHistory, Transitioned};
use reef_client::json::{
    Abandoned, Artifact, ArtifactUploaded, BuiltStore, ChangeSummary, Created, CreatedRemoteToken,
    Described, Diff, Evidence, EvidenceAdded, EvidenceKey, Fetched, FileEntry, FileRead, GcReport,
    History, Inspected, LogEntry, MigrationCheck, Moved, Operation, Presence, PresenceEvent,
    Published, Rebased, Registration, Released, RemoteListener, RemoteToken, RepoStatus,
    Repository, RepositoryExport, Restored, Reverted, Snapshotted, Status, Store, SymbolOccurrence,
    SymbolStatus, SymbolUpload, Undone, WebSession, Workspace,
};
use reef_client::json::{Authority, AuthorityRotated, Identity, SessionKey, SessionKeyIssued};
use reef_client::json::{Job, JobSubmitted, ProvenanceDeclared, ProvenanceRecord};
use reef_client::json::{OidcMatch, OidcMatchRevoked, Passkey, PasskeyRequest, PasskeysReset};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde_json::{Value, json};

use crate::cli::{
    ask, comment, conflict, conflict_assign, explain, guide, here, inbox, init, land, policy,
    presence, provider, remote, ws, ws_run,
};

/// A schema of what a command prints, built in the document's generator
/// so each type is defined once.
pub(crate) type Shape = fn(&mut SchemaGenerator) -> Schema;

/// What the brief form prints.
#[derive(Clone, Copy)]
pub(crate) enum Brief {
    /// The full JSON, compact.
    Same,
    /// A view of it (`reef_client::brief`).
    View(Shape),
}

/// What a pipe gets without `-o`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piped {
    /// The brief form.
    Brief,
    /// The text form: prose, or another program's output.
    Text,
}

/// One leaf command's output.
pub(crate) struct OutputRow {
    pub(crate) command: &'static [&'static str],
    /// What `-o json` prints; `None` when stdout is never JSON.
    pub(crate) json: Option<Shape>,
    /// What `-o brief` prints.
    pub(crate) brief: Brief,
    /// What a pipe gets without `-o`.
    pub(crate) piped: Piped,
    /// One value per line, as each happens (`op watch`).
    pub(crate) lines: bool,
    /// The value ends stdout, after another program's output (`ws
    /// run`).
    pub(crate) last_value: bool,
    /// It exits non-zero and still prints its result: with another
    /// program's code (`ws run`, a failed `store build`), or when part of
    /// the work failed (`ws gc`); its other failures print the error
    /// document.
    pub(crate) result_on_failure: bool,
    /// Arguments (ids) that make a pipe get text unless `-o` asks for
    /// JSON (`init --print`).
    pub(crate) text_with: &'static [&'static str],
    /// Arguments (ids) that make stdout bytes whatever `-o` says (`schema
    /// --descriptor-set`).
    pub(crate) bytes_with: &'static [&'static str],
    /// What stdout carries when `json` is `None`, or a note on the output.
    pub(crate) note: Option<&'static str>,
}

/// One `T`.
fn object<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    generator.subschema_for::<T>()
}

/// An array of `T`.
fn list<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    let items = generator.subschema_for::<T>();
    json_schema!({ "type": "array", "items": items })
}

/// `reef here`: inside a workspace or not, told apart by `in_workspace`.
fn here(generator: &mut SchemaGenerator) -> Schema {
    let inside = generator.subschema_for::<here::Inside>();
    let outside = generator.subschema_for::<here::Outside>();
    json_schema!({ "oneOf": [inside, outside] })
}

/// `reef here`'s brief form: the view of `Inside`, or `Outside` whole.
fn here_brief(generator: &mut SchemaGenerator) -> Schema {
    let inside = generator.subschema_for::<here::BriefInside<'static>>();
    let outside = generator.subschema_for::<here::Outside>();
    json_schema!({ "oneOf": [inside, outside] })
}

/// `reef init`: what it wrote, or with `--print` the section it would.
fn init(generator: &mut SchemaGenerator) -> Schema {
    let wrote = generator.subschema_for::<init::InitJson>();
    let print = generator.subschema_for::<init::PrintJson>();
    json_schema!({ "anyOf": [wrote, print] })
}

fn removed(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "properties": { "removed": { "type": "string", "description": "The profile's name." } },
        "required": ["removed"],
    })
}

fn stopped(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "properties": {
            "stopped": { "const": true },
            "pid": { "type": "integer", "minimum": 0, "description": "The daemon's process id." },
        },
        "required": ["stopped", "pid"],
    })
}

fn any_object(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "object" })
}

/// A row whose brief form is its JSON, compact, and the pipe's default.
const fn row(command: &'static [&'static str], json: Shape) -> OutputRow {
    OutputRow {
        command,
        json: Some(json),
        brief: Brief::Same,
        piped: Piped::Brief,
        lines: false,
        last_value: false,
        result_on_failure: false,
        text_with: &[],
        bytes_with: &[],
        note: None,
    }
}

/// A row whose stdout is never JSON.
const fn none(command: &'static [&'static str], note: &'static str) -> OutputRow {
    OutputRow {
        command,
        json: None,
        brief: Brief::Same,
        piped: Piped::Text,
        lines: false,
        last_value: false,
        result_on_failure: false,
        text_with: &[],
        bytes_with: &[],
        note: Some(note),
    }
}

/// A row whose brief form is a view.
const fn view(command: &'static [&'static str], json: Shape, brief: Shape) -> OutputRow {
    OutputRow {
        brief: Brief::View(brief),
        ..row(command, json)
    }
}

/// A row that prints text on a pipe unless `-o` asks for JSON.
const fn text(command: &'static [&'static str], json: Shape, note: &'static str) -> OutputRow {
    OutputRow {
        piped: Piped::Text,
        note: Some(note),
        ..row(command, json)
    }
}

/// A stream: one value per line as each happens.
const fn lines(command: &'static [&'static str], json: Shape) -> OutputRow {
    OutputRow {
        lines: true,
        ..row(command, json)
    }
}

/// Every leaf command, in `--help`'s order.
pub(crate) const OUTPUTS: &[OutputRow] = &[
    row(&["ws", "create"], object::<Created>),
    view(
        &["ws", "list"],
        list::<Workspace>,
        list::<brief::Workspace<'static>>,
    ),
    view(
        &["ws", "map"],
        object::<json::WorkspaceMap>,
        object::<brief::WorkspaceMap<'static>>,
    ),
    row(&["ws", "inspect"], object::<Inspected>),
    row(&["ws", "snapshot"], object::<Snapshotted>),
    OutputRow {
        note: Some(
            "with --follow, nothing: it renews until the lease ends, the --while-pid process exits, or a signal",
        ),
        ..row(&["ws", "renew"], object::<ws::Renewed>)
    },
    row(&["ws", "release"], object::<Released>),
    row(&["ws", "move"], object::<Moved>),
    OutputRow {
        last_value: true,
        result_on_failure: true,
        ..text(
            &["ws", "run"],
            object::<ws_run::Report>,
            "stdout is the command's own; with -o json or -o brief the report follows it, ending stdout",
        )
    },
    OutputRow {
        note: Some("-o text prints the workspace's path alone"),
        ..row(&["ws", "provider", "create"], object::<provider::Provided>)
    },
    OutputRow {
        note: Some("-o text prints the workspace's path alone"),
        ..row(&["ws", "provider", "attach"], object::<provider::Provided>)
    },
    OutputRow {
        note: Some("-o text prints nothing on stdout and `released <id>` on stderr"),
        ..row(
            &["ws", "provider", "release"],
            object::<provider::ProviderReleased>,
        )
    },
    OutputRow {
        note: Some("-o text prints `export NAME='value'` lines, for eval"),
        ..row(&["ws", "env"], object::<ws::BuildEnv>)
    },
    OutputRow {
        note: Some(
            "exits 8 (io), with the reports, when the jj step or the evidence and artifacts step of a repository's GC failed",
        ),
        result_on_failure: true,
        ..row(&["ws", "gc"], list::<GcReport>)
    },
    view(&["here"], here, here_brief),
    view(
        &["status"],
        object::<RepoStatus>,
        object::<brief::RepoStatus<'static>>,
    ),
    row(&["log"], list::<LogEntry>),
    row(&["show"], object::<ChangeSummary>),
    view(&["diff"], object::<Diff>, object::<brief::Diff<'static>>),
    row(&["describe"], object::<Described>),
    row(&["abandon"], object::<Abandoned>),
    view(
        &["publish"],
        object::<Published>,
        object::<brief::Published<'static>>,
    ),
    view(
        &["rebase"],
        object::<Rebased>,
        object::<brief::Rebased<'static>>,
    ),
    row(&["fetch"], object::<Fetched>),
    view(
        &["propose"],
        object::<Transitioned>,
        object::<brief::Transitioned<'static>>,
    ),
    view(
        &["proposal", "list"],
        list::<Proposal>,
        list::<brief::Proposal<'static>>,
    ),
    view(
        &["proposal", "show"],
        object::<ProposalHistory>,
        object::<brief::ProposalHistory<'static>>,
    ),
    view(
        &["proposal", "withdraw"],
        object::<Transitioned>,
        object::<brief::Transitioned<'static>>,
    ),
    view(
        &["proposal", "decline"],
        object::<Transitioned>,
        object::<brief::Transitioned<'static>>,
    ),
    view(
        &["proposal", "supersede"],
        object::<Transitioned>,
        object::<brief::Transitioned<'static>>,
    ),
    OutputRow {
        note: Some(
            "a blocked or dequeued landing exits 5 (reason LANDING_BLOCKED or LANDING_DEQUEUED, what to do in `hint`), and one still queued when --wait ends exits 6 (LANDING_PENDING): in JSON the error document alone; in text, the landing too",
        ),
        ..view(
            &["land"],
            object::<land::Landing>,
            object::<land::BriefLanding<'static>>,
        )
    },
    view(
        &["landing", "list"],
        list::<land::Landing>,
        list::<land::BriefLanding<'static>>,
    ),
    view(
        &["landing", "show"],
        object::<land::Landing>,
        object::<land::BriefLanding<'static>>,
    ),
    view(
        &["comment", "add"],
        object::<comment::Written>,
        object::<comment::BriefComment<'static>>,
    ),
    OutputRow {
        note: Some("pages until --limit comments, oldest first"),
        ..view(
            &["comment", "list"],
            list::<comment::Comment>,
            list::<comment::BriefComment<'static>>,
        )
    },
    view(
        &["comment", "show"],
        object::<comment::Thread>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "confirm"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "cancel"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "start"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "done"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "fail"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "release"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "answer"],
        object::<comment::Written>,
        object::<comment::BriefComment<'static>>,
    ),
    view(
        &["comment", "withdraw"],
        object::<comment::Comment>,
        object::<comment::BriefComment<'static>>,
    ),
    OutputRow {
        note: Some(
            "with --wait, `answer` and `frame` are the answer taken for this session; null without --wait or when none came in time",
        ),
        ..view(
            &["ask"],
            object::<ask::Asked>,
            object::<ask::BriefAsked<'static>>,
        )
    },
    row(&["inbox"], object::<inbox::Inbox>),
    lines(&["inbox", "watch"], object::<inbox::Change>),
    OutputRow {
        note: Some(
            "`comment` and `frame` are null when there was none to take; with --hook (a harness's hook), the framed instruction as text or a decision object, or nothing, and always exit 0",
        ),
        bytes_with: &["hook"],
        ..view(
            &["comment", "next"],
            object::<comment::Next>,
            object::<comment::BriefNext<'static>>,
        )
    },
    view(
        &["landing", "batches"],
        list::<land::LandingBatch>,
        list::<land::BriefBatch<'static>>,
    ),
    view(
        &["landing", "batch"],
        object::<land::LandingBatch>,
        object::<land::BriefBatch<'static>>,
    ),
    view(
        &["landing", "pushes"],
        list::<land::DestinationPush>,
        list::<land::BriefPush<'static>>,
    ),
    OutputRow {
        note: Some(
            "exit 0 when pushed or up to date (and with --no-wait while pending); 6 while pending or retrying; 5 when diverged, refused or disabled, with the state's reason, hint and next",
        ),
        ..view(
            &["landing", "push"],
            object::<land::DestinationPush>,
            object::<land::BriefPush<'static>>,
        )
    },
    row(&["undo"], object::<Undone>),
    row(&["revert"], object::<Reverted>),
    row(&["op", "log"], list::<Operation>),
    row(&["op", "show"], object::<Operation>),
    lines(&["op", "watch"], object::<Operation>),
    row(&["history"], object::<History>),
    view(
        &["explain"],
        object::<explain::Explained>,
        object::<explain::BriefExplained<'static>>,
    ),
    lines(&["presence", "watch"], object::<PresenceEvent>),
    row(&["presence", "report"], object::<Presence>),
    row(&["presence", "clear"], object::<presence::Cleared>),
    none(
        &["presence", "hook", "edit"],
        "nothing; reads a harness's hook event on stdin",
    ),
    none(
        &["presence", "hook", "end"],
        "nothing; reads a harness's hook event on stdin",
    ),
    row(&["ui"], object::<WebSession>),
    row(&["remote", "add"], object::<remote::Added>),
    row(&["remote", "list"], list::<remote::Listed>),
    row(&["remote", "remove"], removed),
    row(&["remote", "show"], object::<RemoteListener>),
    row(&["remote", "pair"], object::<remote::PairingCode>),
    row(&["remote", "token", "create"], object::<CreatedRemoteToken>),
    row(&["remote", "token", "list"], list::<RemoteToken>),
    row(&["remote", "token", "rotate"], object::<CreatedRemoteToken>),
    row(&["remote", "token", "revoke"], object::<RemoteToken>),
    text(
        &["file", "read"],
        object::<FileRead>,
        "the file's bytes unless -o json or -o brief",
    ),
    row(&["file", "list"], list::<FileEntry>),
    OutputRow {
        note: Some(
            "with -o json or -o brief, only once the index is complete; otherwise the error",
        ),
        ..row(&["symbols", "index"], object::<SymbolStatus>)
    },
    row(&["symbols", "upload"], object::<SymbolUpload>),
    row(&["symbols", "list"], list::<SymbolOccurrence>),
    row(&["symbols", "search"], list::<SymbolOccurrence>),
    OutputRow {
        note: Some(
            "with --verified, waits for a passkey's approval in the browser first, saying so on stderr; a decline, expiry or --timeout (2m by default) exits 5 with the error document",
        ),
        ..row(&["evidence", "add"], object::<EvidenceAdded>)
    },
    view(
        &["evidence", "list"],
        list::<Evidence>,
        list::<brief::Evidence<'static>>,
    ),
    OutputRow {
        note: Some("`--envelope` prints the canonical envelope's bytes, whose SHA-256 is the id"),
        bytes_with: &["envelope"],
        ..row(&["evidence", "show"], object::<Evidence>)
    },
    row(&["evidence", "key", "generate"], object::<EvidenceKey>),
    view(
        &["identity", "create"],
        object::<Identity>,
        object::<brief::Identity<'static>>,
    ),
    view(
        &["identity", "list"],
        list::<Identity>,
        list::<brief::Identity<'static>>,
    ),
    view(
        &["identity", "show"],
        object::<Identity>,
        object::<brief::Identity<'static>>,
    ),
    view(
        &["identity", "revoke"],
        object::<Identity>,
        object::<brief::Identity<'static>>,
    ),
    OutputRow {
        note: Some(
            "the private key, a credential, only as JSON (-o json, -o brief, or a pipe); with -o text it is refused before a key is issued",
        ),
        ..row(
            &["identity", "session", "issue"],
            object::<SessionKeyIssued>,
        )
    },
    view(
        &["identity", "session", "list"],
        list::<SessionKey>,
        list::<brief::SessionKey<'static>>,
    ),
    view(
        &["identity", "session", "show"],
        object::<SessionKey>,
        object::<brief::SessionKey<'static>>,
    ),
    view(
        &["identity", "session", "revoke"],
        list::<SessionKey>,
        list::<brief::SessionKey<'static>>,
    ),
    row(&["identity", "authority", "show"], list::<Authority>),
    row(&["identity", "authority", "revoke"], object::<Authority>),
    row(
        &["identity", "authority", "rotate"],
        object::<AuthorityRotated>,
    ),
    row(&["identity", "oidc", "add"], object::<OidcMatch>),
    row(&["identity", "oidc", "revoke"], object::<OidcMatchRevoked>),
    OutputRow {
        note: Some(
            "in text, the table, then the `[passkeys]` lines that pin every live passkey listed",
        ),
        ..row(&["identity", "passkey", "list"], list::<Passkey>)
    },
    OutputRow {
        note: Some("`session_url`, a credential, only with --print-url or when no browser opened"),
        ..row(&["identity", "passkey", "add"], object::<WebSession>)
    },
    row(
        &["identity", "passkey", "approve"],
        object::<PasskeyRequest>,
    ),
    row(&["identity", "passkey", "reset"], object::<PasskeysReset>),
    OutputRow {
        note: Some(
            "`latest_of` is set when the commit has no record of its own and this is its change's newest; `statement` and `envelope` only with --envelope",
        ),
        ..view(
            &["provenance", "show"],
            object::<ProvenanceRecord>,
            object::<brief::ProvenanceRecord<'static>>,
        )
    },
    view(
        &["provenance", "list"],
        list::<ProvenanceRecord>,
        list::<brief::ProvenanceRecord<'static>>,
    ),
    OutputRow {
        note: Some(
            "with --hook, nothing: a harness's hook runs it, and it exits 0 whatever happens (R3.44)",
        ),
        bytes_with: &["hook"],
        ..row(&["provenance", "declare"], object::<ProvenanceDeclared>)
    },
    OutputRow {
        note: Some(
            "with --wait, `job` is the job as it finished, with its coverage; the states it passed through go to stderr",
        ),
        ..view(
            &["job", "submit"],
            object::<JobSubmitted>,
            object::<brief::Job<'static>>,
        )
    },
    view(
        &["job", "show"],
        object::<Job>,
        object::<brief::Job<'static>>,
    ),
    view(&["job", "list"], list::<Job>, list::<brief::Job<'static>>),
    view(
        &["job", "cancel"],
        object::<Job>,
        object::<brief::Job<'static>>,
    ),
    OutputRow {
        note: Some(
            "one line per job as it finishes; in text, a line per job on stderr and nothing on stdout",
        ),
        ..lines(
            &["executor", "run"],
            object::<reef_executor::report::JobReport>,
        )
    },
    OutputRow {
        note: Some(
            "printed before an exit for a sandbox that cannot be applied (6) or a probe that escaped (6)",
        ),
        ..row(
            &["executor", "check"],
            object::<reef_executor::report::CheckReport>,
        )
    },
    OutputRow {
        note: Some(
            "with --input, `evaluation` (or `conflict` for a conflict input); a file that does not load is an error (2) listing every problem in `hint`",
        ),
        ..row(&["policy", "check"], object::<policy::PolicyCheck>)
    },
    OutputRow {
        note: Some(
            "--require-allow exits 5 for any decision but allow: the error document (reason POLICY_BLOCKED, the first blocking rule in `hint`); in text, the evaluation too",
        ),
        ..view(
            &["policy", "eval"],
            object::<policy::PolicyEvaluated>,
            object::<policy::BriefEvaluation<'static>>,
        )
    },
    OutputRow {
        note: Some(
            "pages until --limit landings; a proposed policy that does not load (or a revision without one) is an error (2) listing every problem in `hint`; exits 0 whatever it reports",
        ),
        ..view(
            &["policy", "simulate"],
            object::<policy::PolicySimulation>,
            object::<policy::BriefSimulation<'static>>,
        )
    },
    OutputRow {
        note: Some("with --stdout, the starter file's text and nothing else"),
        bytes_with: &["stdout"],
        ..row(&["policy", "init"], object::<policy::PolicyInit>)
    },
    OutputRow {
        note: Some(
            "pages until --limit conflicts; each with its terms, sources and provenance, and its first 20 paths without per-term values",
        ),
        ..view(
            &["conflict", "list"],
            list::<conflict::Conflict>,
            list::<conflict::BriefConflict<'static>>,
        )
    },
    OutputRow {
        note: Some(
            "every page of files; hunks with --hunks; with --policy-input, `{\"conflict\": ConflictInput}` for `reef policy check --input` instead, in every form; a revision without a conflict is an error (3, reason NOT_CONFLICTED)",
        ),
        bytes_with: &["policy_input"],
        ..view(
            &["conflict", "show"],
            object::<conflict::Conflict>,
            object::<conflict::BriefConflict<'static>>,
        )
    },
    OutputRow {
        note: Some("the resolver queue in order, until --limit; each with its queue position"),
        ..view(
            &["conflict", "queue"],
            list::<json::ConflictAssignment>,
            list::<conflict_assign::BriefAssignment<'static>>,
        )
    },
    OutputRow {
        note: Some("open assignments (or --state's) until --limit, the queue first in its order"),
        ..view(
            &["conflict", "assignments"],
            list::<json::ConflictAssignment>,
            list::<conflict_assign::BriefAssignment<'static>>,
        )
    },
    OutputRow {
        note: Some("the assignment and every page of its events, oldest first"),
        ..view(
            &["conflict", "assignment"],
            object::<conflict_assign::AssignmentShown>,
            object::<conflict_assign::BriefAssignment<'static>>,
        )
    },
    OutputRow {
        note: Some(
            "outside a workspace, `workspace` is the one it created on the change; an assignment another session holds is an error (5, reason ASSIGNMENT_HELD)",
        ),
        ..view(
            &["conflict", "claim"],
            object::<conflict_assign::AssignmentChanged>,
            object::<conflict_assign::BriefAssignment<'static>>,
        )
    },
    view(
        &["conflict", "release"],
        object::<conflict_assign::AssignmentChanged>,
        object::<conflict_assign::BriefAssignment<'static>>,
    ),
    view(
        &["conflict", "assign"],
        object::<conflict_assign::AssignmentChanged>,
        object::<conflict_assign::BriefAssignment<'static>>,
    ),
    view(
        &["conflict", "take"],
        object::<conflict_assign::AssignmentChanged>,
        object::<conflict_assign::BriefAssignment<'static>>,
    ),
    OutputRow {
        note: Some(
            "a person only: from an agent it is an error (7, reason ALLOW_NEEDS_PERSON), and so through the remote listener (reason REMOTE_HUMAN_REQUIRED)",
        ),
        ..view(
            &["conflict", "allow"],
            object::<conflict_assign::AssignmentChanged>,
            object::<conflict_assign::BriefAssignment<'static>>,
        )
    },
    row(
        &["evidence", "artifact", "upload"],
        list::<ArtifactUploaded>,
    ),
    view(
        &["evidence", "artifact", "show"],
        object::<Artifact>,
        object::<brief::Artifact<'static>>,
    ),
    OutputRow {
        brief: Brief::View(object::<brief::Artifact<'static>>),
        ..text(
            &["evidence", "artifact", "read"],
            object::<Artifact>,
            "the artifact's bytes unless -o json or -o brief; a whole read whose bytes no longer match the digest fails after them, and stderr says to discard them",
        )
    },
    text(
        &["guide"],
        object::<guide::GuideJson>,
        "the guide as Markdown unless -o json or -o brief",
    ),
    OutputRow {
        note: Some("`--print` prints the section as text unless -o json or -o brief"),
        text_with: &["print"],
        ..row(&["init"], init)
    },
    none(&["mcp"], "the MCP protocol (JSON-RPC over stdio)"),
    OutputRow {
        note: Some(
            "a repository registered already answers too, with `already_registered` and exit 0",
        ),
        ..row(&["repo", "register"], object::<Registration>)
    },
    row(&["repo", "list"], list::<Repository>),
    row(&["repo", "forget"], object::<Repository>),
    OutputRow {
        note: Some(
            "experimental until R4.16; progress goes to stderr; exits 0 whether or not the repository is ready, and `ready` says which",
        ),
        ..row(&["repo", "migrate"], object::<MigrationCheck>)
    },
    OutputRow {
        note: Some(
            "progress goes to stderr; a git-backed repository is refused with how to push it",
        ),
        ..row(&["repo", "export"], object::<RepositoryExport>)
    },
    OutputRow {
        note: Some(
            "the build's own output goes to stderr with -o json or -o brief; a failed build prints its result and exits with the build's code",
        ),
        result_on_failure: true,
        ..row(&["store", "build"], object::<BuiltStore>)
    },
    row(&["store", "list"], list::<Store>),
    none(
        &["daemon", "run"],
        "nothing; the daemon replaces this process and logs to stderr",
    ),
    row(&["daemon", "start"], object::<Status>),
    row(&["daemon", "stop"], stopped),
    row(&["daemon", "status"], object::<Status>),
    text(
        &["config", "show"],
        any_object,
        "TOML unless -o json or -o brief; the JSON is the daemon's configuration as `reef-daemon config show --json` prints it",
    ),
    OutputRow {
        note: Some(
            "a partial backup prints its manifest, with what it left out in `missing`, and exits 8",
        ),
        result_on_failure: true,
        ..row(&["backup"], object::<Manifest>)
    },
    row(&["restore"], object::<Restored>),
    none(&["completions"], "a shell completion script"),
    OutputRow {
        note: Some(
            "this document; `--descriptor-set` prints the API's protobuf descriptor set instead",
        ),
        bytes_with: &["descriptor_set"],
        ..row(&["schema"], any_object)
    },
];

/// The row of the command at `words`.
pub(crate) fn row_of(words: &[String]) -> Option<&'static OutputRow> {
    OUTPUTS
        .iter()
        .find(|row| row.command.iter().eq(words.iter()))
}

/// A row as the document gives it: `{json, brief, piped, lines,
/// last_value, result_on_failure, text_with, bytes_with, note?}`,
/// each schema a reference into the document's definitions.
pub(crate) fn describe(row: &OutputRow, generator: &mut SchemaGenerator) -> Value {
    let json_schema = row.json.map(|shape| Value::from(shape(generator)));
    let brief = match (row.brief, &json_schema) {
        (Brief::View(shape), _) => Some(Value::from(shape(generator))),
        (Brief::Same, json_schema) => json_schema.clone(),
    };
    let mut entry = json!({
        "json": json_schema,
        "brief": brief,
        "piped": match row.piped {
            Piped::Brief => "brief",
            Piped::Text => "text",
        },
        "lines": row.lines,
        "last_value": row.last_value,
        "result_on_failure": row.result_on_failure,
        "text_with": row.text_with,
        "bytes_with": row.bytes_with,
    });
    if let Some(note) = row.note {
        entry["note"] = json!(note);
    }
    entry
}
