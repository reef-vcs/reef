//! Which columns of `reef.sqlite3` hold a git or jj id, and what migrating a
//! repository to the Reef backend does with each (ADR 0128 decision 16).
//!
//! Every column is in [`ID_COLUMNS`] or [`NON_ID_COLUMNS`], so a schema
//! migration that adds one fails `every_column_is_classified` until somebody
//! decides which. A column holds an id when its value, or something inside
//! it, names a commit, tree, blob, operation or conflict. An id quoted in
//! free text (a comment, an error message, a command to run) does not count.
//!
//! Only the tests read this until the migration's database step does.

use AtMigration::{Keep, Map, MapCheckedPairs};
use IdKind::{Blob, Commit, ConflictId, Operation, Tree};
use Shape::{BlobKey, Joined, Json, List, One};

/// What an id names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdKind {
    Commit,
    Tree,
    Blob,
    Operation,
    /// A conflict's `cfl_` id. A tree conflict's hashes the ids of the files
    /// in it, so it has no pair to look up: it is computed again. The other
    /// kinds, `dependency` and `undone`, hash no git or jj id and are left
    /// as they are.
    ConflictId,
}

/// How a column holds its ids.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// The value is one id.
    One(IdKind),
    /// Ids separated by spaces.
    List(IdKind),
    /// A tree key: one id, or the ids of a conflicted tree's terms joined
    /// with `+` in jj's order. Each is mapped and the order kept.
    Joined(IdKind),
    /// `blob:` and a blob id, or a SHA-256 of a file's bytes, which names
    /// nothing. The id is empty where there was no blob to name, and that
    /// value is left as it is.
    BlobKey,
    /// JSON, or a signed envelope, with ids of these kinds inside.
    Json(&'static [IdKind]),
}

impl Shape {
    fn kinds(&self) -> &[IdKind] {
        match self {
            One(kind) | List(kind) | Joined(kind) => std::slice::from_ref(kind),
            BlobKey => &[Blob],
            Json(kinds) => kinds,
        }
    }
}

/// What migration does with a column's ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtMigration {
    /// A current pointer, rewritten to the new id: through the operation
    /// rewrite list, the migrator's own record of what each commit and tree
    /// became (conflicted commits included), `git_map` for a blob, or by
    /// computing the conflict again.
    Map,
    /// [`Map`](Self::Map), but only through checked pairs (`git_map`), never
    /// a claim. A person's sign-off counts when the commit or the base tree
    /// its `evidence_links` row holds is the judged one (ADR 0112), which the
    /// alias rule for signed rows does not reach. Without this every
    /// sign-off given before the migration stops counting.
    MapCheckedPairs,
    /// Left byte for byte: signed, or a record of what happened under git
    /// ids. A read that compares one with a current id translates it, as
    /// R4.03 PR 9d says; [`IdColumn::read_with_current`] names those reads.
    Keep,
    /// The row is deleted: a cache, or a record that does not outlive the
    /// migration.
    Drop,
}

/// A column that holds an id.
struct IdColumn {
    table: &'static str,
    column: &'static str,
    shape: Shape,
    at_migration: AtMigration,
    /// The functions that compare or join a `Keep` column's value with a
    /// current id, as (file under `src/`, function). Untranslated, each
    /// stops matching what was recorded before the migration.
    read_with_current: &'static [(&'static str, &'static str)],
}

impl IdColumn {
    const fn read_by(self, read_with_current: &'static [(&'static str, &'static str)]) -> Self {
        Self {
            read_with_current,
            ..self
        }
    }
}

const fn column(
    table: &'static str,
    column: &'static str,
    shape: Shape,
    at_migration: AtMigration,
) -> IdColumn {
    IdColumn {
        table,
        column,
        shape,
        at_migration,
        read_with_current: &[],
    }
}

const CACHED_OFFER: (&str, &str) = ("service/policy/cached.rs", "offer");
const EARLIER_OFFER: (&str, &str) = ("service/policy/earlier.rs", "offer");
const TRIAL_COMMIT_FOR: (&str, &str) = ("db/batches.rs", "trial_commit_for");
const READ_PROVENANCE: (&str, &str) = ("service/policy.rs", "read_provenance");

const ID_COLUMNS: &[IdColumn] = &[
    // Rebuilt from the converted trees. The path ends in the tree id.
    column("base_cache", "tree_id", Joined(Tree), AtMigration::Drop),
    column("base_cache", "path", Joined(Tree), AtMigration::Drop),
    column("comment_events", "operation_id", One(Operation), Map),
    // A comment's anchor, usually hidden by a later amend. Every converted
    // one is mapped: `comments::outdated` reads the file at it, and takes a
    // commit it cannot read for one without the file.
    column("comments", "commit_id", One(Commit), Map),
    column("comments", "operation_id", One(Operation), Map),
    // A help request, open or answered, says its conflict moved when this is
    // not the change's current one.
    column("comments", "help_conflict_id", One(ConflictId), Map),
    column(
        "conflict_assignment_events",
        "conflict_id",
        One(ConflictId),
        Keep,
    ),
    // `commit_id` and `closed_commit_id` are rewritten in every row: a closed
    // one still returns both for people to open, and a conflicted commit's
    // old id does not resolve. The other `Map` columns are rewritten in open rows, or an open
    // assignment would close and be handed out again; `conflict_id` also in
    // tree rows closed within `REOPEN_WINDOW`, which `reopenable_assignment`
    // finds by it.
    column("conflict_assignments", "commit_id", One(Commit), Map),
    column("conflict_assignments", "conflict_id", One(ConflictId), Map),
    column(
        "conflict_assignments",
        "first_conflict_id",
        One(ConflictId),
        Keep,
    ),
    column("conflict_assignments", "closed_commit_id", One(Commit), Map),
    // Compared with `conflict_id` to decide whether to read the tier again.
    column(
        "conflict_assignments",
        "tier_conflict_id",
        One(ConflictId),
        Map,
    ),
    column(
        "conflict_assignments",
        "tier_policy_commit",
        One(Commit),
        Keep,
    ),
    // A policy file that cannot be read is keyed by its blob, and the key is
    // compared with the current one to decide whether to read the tier again.
    column("conflict_assignments", "tier_policy_sha256", BlobKey, Map),
    column("destination_pushes", "local_commit", One(Commit), Keep),
    // The remote's commits, not this repository's.
    column("destination_pushes", "remote_commit", One(Commit), Keep),
    column("destination_pushes", "remote_head", Json(&[Commit]), Keep),
    column("destination_pushes", "operation_id", One(Operation), Map),
    // A push not yet recorded: it does not outlive the migration.
    column("push_attempts", "commit_id", One(Commit), AtMigration::Drop),
    column(
        "push_attempts",
        "record",
        Json(&[Commit]),
        AtMigration::Drop,
    ),
    // Signed rows must equal their payloads (ADR 0055 decision 7, ADR 0058
    // decision 8). Evidence about a git tree counts through the alias rule.
    // A behavioral diff's `baseTree` is compared with the current base
    // tree, which the alias rule does not reach.
    column("evidence", "envelope", Json(&[Tree]), Keep)
        .read_by(&[("service/policy.rs", "input_behavior")]),
    // Retention deletes what no live tree pins.
    column("evidence", "tree_id", One(Tree), Keep).read_by(&[
        ("service/policy.rs", "read_evidence"),
        CACHED_OFFER,
        ("service/policy/cached.rs", "holds_evidence"),
        EARLIER_OFFER,
        ("landing/automatic/mod.rs", "key"),
        ("db/evidence.rs", "list_evidence"),
        ("db/evidence.rs", "git_tree_ids"),
        ("db/store_attestations.rs", "attestation_ids_of"),
        ("db/store_attestations.rs", "evidence_tree"),
        ("db/evidence.rs", "doom_evidence"),
        ("db/evidence.rs", "delete_doomed_evidence"),
        ("db/artifacts.rs", "plan_artifacts"),
    ]),
    column("evidence_links", "commit_id", One(Commit), MapCheckedPairs),
    column("evidence_links", "base_tree_id", One(Tree), MapCheckedPairs),
    // The commit of a ledger row. Left alone, every proposal and conflict
    // would be announced again.
    column("inbox_raises", "cause", One(Commit), Map),
    // Migration refuses an open job, so these are all finished ones.
    column("jobs", "tree_id", One(Tree), Keep).read_by(&[
        ("db/automatic.rs", "jobs_on_tree"),
        ("db/comments.rs", "job_usage_on_tree"),
        ("db/jobs.rs", "list_jobs"),
    ]),
    column("jobs", "commit_id", One(Commit), Keep).read_by(&[
        ("db/store_attestations.rs", "named_commits"),
        ("db/store_attestations.rs", "evidence_job_commits"),
    ]),
    column("jobs", "base_tree_id", One(Tree), Keep)
        .read_by(&[("landing/automatic/judge.rs", "lacks")]),
    column("jobs", "base_commit_id", One(Commit), Keep),
    column("landing_batch_members", "queued_commit", One(Commit), Keep),
    column("landing_batch_members", "planned_tree", One(Tree), Keep),
    column("landing_batch_trials", "tree", One(Tree), Keep).read_by(&[TRIAL_COMMIT_FOR]),
    column("landing_batch_trials", "commit_id", One(Commit), Keep).read_by(&[
        TRIAL_COMMIT_FOR,
        ("db/batches.rs", "interrupted_trial_commits"),
    ]),
    column("landing_batch_trials", "operation_id", One(Operation), Map),
    column("landing_batches", "base_commit", One(Commit), Keep).read_by(&[TRIAL_COMMIT_FOR]),
    column("landing_batches", "policy_commit", One(Commit), Keep),
    column("landing_batches", "operation_id", One(Operation), Map),
    column("landing_changes", "queued_commit", One(Commit), Keep)
        .read_by(&[("landing/mod.rs", "blocked")]),
    column("landing_changes", "queued_tree", One(Tree), Keep),
    column("landing_changes", "landed_commit", One(Commit), Keep).read_by(&[
        ("db/landings.rs", "landed_landing_of"),
        ("service/revert.rs", "read"),
        ("service/explain.rs", "explain"),
    ]),
    column("landing_changes", "landed_tree", One(Tree), Keep),
    column("landing_changes", "tested_commit", One(Commit), Keep),
    column("landing_changes", "tested_tree", One(Tree), Keep),
    column("landing_changes", "evaluation", Json(&[Commit, Tree]), Keep),
    column(
        "landing_changes",
        "tested_evaluation",
        Json(&[Commit, Tree]),
        Keep,
    ),
    // Kept 24 hours, and migration needs an empty landing queue. `revision`
    // is what the caller gave, which may be a commit id.
    column(
        "landing_requests",
        "revision",
        One(Commit),
        AtMigration::Drop,
    ),
    column(
        "landing_requests",
        "commit_id",
        One(Commit),
        AtMigration::Drop,
    ),
    column("landings", "destination_before", One(Commit), Keep),
    // `undo_landings` skips a head the index does not hold: untranslated,
    // an undo can take a landing back.
    column("landings", "destination_after", One(Commit), Keep).read_by(&[
        ("db/landings.rs", "undo_landings"),
        CACHED_OFFER,
        ("db/landing_pushes.rs", "unpushed_landings"),
    ]),
    column("landings", "policy_commit", One(Commit), Keep),
    column("landings", "policy_blob", One(Blob), Keep),
    column("landings", "enqueue_operation_id", One(Operation), Map),
    column("landings", "operation_id", One(Operation), Map),
    column("landings", "push_operation_id", One(Operation), Map),
    column("lifecycle", "commit_id", One(Commit), Map),
    // `plan_rows` copies one into `lifecycle.commit_id`, a `Map` column.
    column("lifecycle_transitions", "commit_id", One(Commit), Keep).read_by(&[
        ("service/policy/earlier.rs", "versions"),
        ("service/policy/earlier.rs", "given_on"),
        ("service/policy/earlier.rs", "compare"),
        EARLIER_OFFER,
        CACHED_OFFER,
        ("lifecycle/messages.rs", "lookup"),
        ("lifecycle/mod.rs", "plan_rows"),
    ]),
    column("lifecycle_transitions", "operation_id", One(Operation), Map),
    column(
        "lifecycle_transitions",
        "undoes_operation_id",
        One(Operation),
        Map,
    ),
    column("provenance", "envelope", Json(&[Commit, Tree]), Keep),
    // Compaction deletes a record whose commit is not visible.
    column("provenance", "commit_id", One(Commit), Keep).read_by(&[
        ("db/provenance.rs", "provenance_by_commit"),
        ("db/provenance.rs", "provenance_to_compact"),
        ("db/store_attestations.rs", "attestation_ids_of"),
        ("db/store_attestations.rs", "named_commits"),
        READ_PROVENANCE,
    ]),
    column("provenance", "tree_id", One(Tree), Keep).read_by(&[READ_PROVENANCE]),
    column("reclaims", "final_op_id", One(Operation), Map),
    // The commits as the revert's request named them.
    column("reverts", "commits", List(Commit), Keep),
    // The commit a publish matches to mark the snapshot as sent.
    column("snapshots", "commit_id", One(Commit), Map),
    column("snapshots", "op_id", One(Operation), Map),
    column("undo_dependents", "from_commit_id", One(Commit), Keep),
    // An open row's is copied into its change's assignment.
    column("undo_dependents", "to_commit_id", One(Commit), Map),
    column("undo_records", "undone_operation_id", One(Operation), Map),
    column("undo_records", "operation_id", One(Operation), Map),
    // A challenge for one undo or revert, gone an hour after it expires.
    column(
        "web_touches",
        "approves",
        Json(&[Operation, Commit]),
        AtMigration::Drop,
    ),
    column("workspace_base_moves", "operation_id", One(Operation), Map),
    column("workspace_base_moves", "from_commit_id", One(Commit), Keep),
    column("workspace_base_moves", "to_commit_id", One(Commit), Keep),
    column("workspaces", "commit_id", One(Commit), Map),
    column("workspaces", "base_tree_id", Joined(Tree), Map),
    column("workspaces", "last_snapshot_op", One(Operation), Map),
];

/// Every other column, by table.
const NON_ID_COLUMNS: &[(&str, &[&str])] = &[
    (
        "artifacts",
        &[
            "repo_id",
            "sha256",
            "size",
            "stored_at",
            "used_at",
            "collected_at",
            "added_by_agent",
            "remote_token_id",
        ],
    ),
    (
        "attestation_witnesses",
        &[
            "repo_id",
            "attestation_id",
            "key_id",
            "witnessed_on",
            "envelope",
            "public_key",
        ],
    ),
    (
        "base_cache",
        &["repo_id", "bytes", "files", "created_at", "last_used_at"],
    ),
    (
        "comment_events",
        &[
            "repo_id",
            "id",
            "seq",
            "status",
            "comment_id",
            "change_id",
            "event",
            "from_state",
            "to_state",
            "cause",
            "transition_id",
            "agent",
            "actor",
            "identity_id",
            "remote_token",
            "summary",
            "claimed_client_session",
            "claimed_workspace_id",
            "claimed_agent",
            "claimed_token",
            "channel",
            "taken",
            "operation_collected",
            "created_at",
            "recorded_at",
            "help_from",
            "help_to",
            "help_answer_id",
            "web_session",
        ],
    ),
    (
        "comments",
        &[
            "repo_id",
            "id",
            "status",
            "change_id",
            "round",
            "path",
            "side",
            "start_line",
            "end_line",
            "reply_to",
            "kind",
            "text",
            "text_sha256",
            "agent",
            "actor",
            "identity_id",
            "identity_name",
            "session_id",
            "remote_token",
            "remote_token_name",
            "created_at",
            "operation_collected",
            "recorded_at",
            "state",
            "cause",
            "estimate",
            "estimate_digest",
            "target_source",
            "target_session_id",
            "target_client_session",
            "target_harness",
            "target_agent",
            "target_workspace_id",
            "claimed_client_session",
            "claimed_workspace_id",
            "claimed_agent",
            "claimed_token",
            "channel",
            "taken",
            "summary",
            "confirmed_at",
            "delivered_at",
            "started_at",
            "finished_at",
            "updated_at",
            "help_state",
            "help_reason",
            "help_tried",
            "help_question",
            "help_client_session",
            "help_assignment_id",
            "help_answer_id",
            "help_cause",
            "help_answered_at",
            "help_closed_at",
            "help_assignment_seq",
            "web_session",
        ],
    ),
    (
        "compute_charges",
        &["repo_id", "job_id", "change_id", "round", "agent"],
    ),
    (
        "conflict_assignment_events",
        &[
            "repo_id",
            "id",
            "seq",
            "assignment_id",
            "change_id",
            "from_state",
            "to_state",
            "reason",
            "owner_session_id",
            "owner_workspace_id",
            "owner_workspace_owner",
            "owner_identity_id",
            "owner_actor",
            "owner_agent",
            "owner_client_session",
            "owner_ended_at",
            "from_workspace_id",
            "priority",
            "note",
            "by_actor",
            "by_agent",
            "by_identity_id",
            "by_session_id",
            "by_remote_token",
            "at",
            "by_web_session",
        ],
    ),
    (
        "conflict_assignments",
        &[
            "repo_id",
            "id",
            "change_id",
            "kind",
            "introduced",
            "files_total",
            "state",
            "reason",
            "owner_session_id",
            "owner_workspace_id",
            "owner_workspace_owner",
            "owner_identity_id",
            "owner_actor",
            "owner_agent",
            "owner_client_session",
            "owner_ended_at",
            "priority",
            "queued_at",
            "claims",
            "events",
            "opened_at",
            "updated_at",
            "conflict_changed_at",
            "closed_at",
            "resolved_session_id",
            "tier",
            "attempt_cap",
            "tier_rule",
            "tier_error",
            "tier_at",
            "attempts",
            "granted",
            "go_ahead_identity_id",
            "go_ahead_at",
            "approval",
            "intent_at",
            "intent_session_id",
            "intent_agent",
            "intent_comment_id",
            "intent_answer_id",
            "escalations",
        ],
    ),
    (
        "destination_pushes",
        &[
            "repo_id",
            "destination",
            "git_remote",
            "branch",
            "state",
            "unpushed_count",
            "reason",
            "message",
            "git_stderr",
            "hint",
            "next",
            "attempts",
            "next_attempt_at",
            "failing_since",
            "pushed_at",
            "operation_collected",
            "updated_at",
        ],
    ),
    (
        "push_attempts",
        &["repo_id", "git_remote", "branch", "started_at"],
    ),
    (
        "evidence",
        &[
            "repo_id",
            "id",
            "format",
            "kind",
            "result",
            "target",
            "key_id",
            "started_at",
            "finished_at",
            "added_at",
            "added_by_agent",
            "remote_token_id",
            "web_session",
            "digest",
        ],
    ),
    ("evidence_artifacts", &["repo_id", "evidence_id", "sha256"]),
    (
        "evidence_keys",
        &["id", "algorithm", "public_key", "first_seen_at"],
    ),
    (
        "evidence_links",
        &["repo_id", "change_id", "evidence_id", "linked_at"],
    ),
    (
        "identities",
        &[
            "id",
            "name",
            "kind",
            "display_name",
            "email",
            "created_at",
            "revoked_at",
            "invalid_from",
            "revoke_reason",
        ],
    ),
    (
        "identity_authorities",
        &[
            "id",
            "algorithm",
            "public_key",
            "host",
            "created_at",
            "retired_at",
            "revoked_at",
            "invalid_from",
            "revoke_reason",
            "kind",
        ],
    ),
    (
        "identity_oidc",
        &[
            "id",
            "identity_id",
            "issuer",
            "subject",
            "created_at",
            "revoked_at",
            "invalid_from",
            "revoke_reason",
        ],
    ),
    (
        "inbox_marks",
        &["identity_id", "repo_id", "seq", "seen_at", "web_session"],
    ),
    ("inbox_raises", &["seq", "repo_id", "key", "reason"]),
    (
        "job_evidence",
        &[
            "repo_id",
            "job_id",
            "evidence_id",
            "seq",
            "attempt",
            "kind",
            "target",
            "created",
            "fresh",
            "accepted_at",
        ],
    ),
    (
        "jobs",
        &[
            "repo_id",
            "id",
            "protocol",
            "change_id",
            "kinds",
            "targets",
            "requirements",
            "spec_digest",
            "wall_time_ms",
            "cpu_time_ms",
            "priority",
            "state",
            "outcome",
            "end_reason",
            "message",
            "attempt",
            "max_attempts",
            "submitted_at",
            "queue_expires_at",
            "requested_by_agent",
            "requested_by_token",
            "claim_digest",
            "claimed_at",
            "lease_ms",
            "lease_expires_at",
            "deadline_at",
            "executor_name",
            "executor_version",
            "executor_labels",
            "executor_kinds",
            "executor_protocol",
            "executor_agent",
            "executor_token",
            "executor_identity_id",
            "progress",
            "usage_wall_ms",
            "usage_cpu_ms",
            "elapsed_ms",
            "finished_at",
            "cancelled_by_agent",
            "cancel_reason",
        ],
    ),
    (
        "landing_batch_members",
        &[
            "repo_id",
            "batch_id",
            "position",
            "landing_id",
            "change_id",
            "result",
        ],
    ),
    (
        "landing_batch_trials",
        &[
            "repo_id",
            "batch_id",
            "seq",
            "prefix",
            "operation_collected",
            "result",
            "job_ids",
            "needs",
            "attempts",
            "created_at",
            "finished_at",
        ],
    ),
    (
        "landing_batches",
        &[
            "repo_id",
            "id",
            "destination",
            "state",
            "outcome",
            "size",
            "culprit_position",
            "landed_count",
            "checks",
            "policy_sha256",
            "operation_collected",
            "message",
            "created_at",
            "finished_at",
            "history",
        ],
    ),
    (
        // `overlap` and `conflicts` are `{"paths": [...], "total": n}`.
        "landing_changes",
        &[
            "repo_id",
            "landing_id",
            "position",
            "change_id",
            "rebased",
            "overlap",
            "conflicts",
            "decision",
            "evaluation_sha256",
            "batch_position",
            "summarized",
        ],
    ),
    (
        "landing_evidence",
        &["repo_id", "landing_id", "change_id", "evidence_id"],
    ),
    (
        "landing_policies",
        &["repo_id", "sha256", "bytes", "first_used_at"],
    ),
    (
        "landing_requests",
        &[
            "request_caller",
            "request_id",
            "repo_id",
            "workspace",
            "landing_id",
            "created_at",
        ],
    ),
    (
        "landings",
        &[
            "repo_id",
            "id",
            "destination",
            "outcome",
            "reason",
            "message",
            "policy_sha256",
            "attempts",
            "operation_collected",
            "agent",
            "actor",
            "identity_name",
            "remote_token",
            "remote_token_name",
            "created_at",
            "finished_at",
            "batch_id",
            "history",
            "pushed_at",
            "stack",
            "stack_position",
            "automatic_key",
            "web_session",
            "priority_add",
            "priority_human",
            "waiting",
            "priority_rules",
        ],
    ),
    (
        "leases",
        &[
            "id",
            "repo_id",
            "workspace_id",
            "owner",
            "issued_at",
            "expires_at",
            "last_heartbeat_at",
            "length_ms",
            "grace_ms",
            "ended_at",
            "end_reason",
        ],
    ),
    (
        "lifecycle",
        &[
            "repo_id",
            "change_id",
            "state",
            "round",
            "destination",
            "superseded_by",
            "transition_id",
            "proposed_by_agent",
            "proposed_by_token",
            "updated_at",
        ],
    ),
    (
        "lifecycle_transitions",
        &[
            "repo_id",
            "id",
            "seq",
            "status",
            "change_id",
            "from_state",
            "to_state",
            "cause",
            "round",
            "reason",
            "superseded_by",
            "destination",
            "undoes_transition_id",
            "operation_collected",
            "agent",
            "actor",
            "identity_id",
            "identity_name",
            "session_id",
            "remote_token",
            "remote_token_name",
            "created_at",
            "recorded_at",
            "dependency_change_id",
            "dependency_event",
            "web_session",
        ],
    ),
    ("meta", &["key", "value"]),
    (
        "passkeys",
        &[
            "id",
            "identity_id",
            "credential_id",
            "public_key",
            "algorithm",
            "fingerprint",
            "rp_id",
            "label",
            "aaguid",
            "sign_count",
            "created_at",
            "created_web_session",
            "last_used_at",
            "removed_at",
            "removed_reason",
            "removed_web_session",
            "origin",
            "created_remote_token",
            "removed_remote_token",
        ],
    ),
    (
        "provenance",
        &[
            "repo_id",
            "id",
            "format",
            "change_id",
            "workspace_id",
            "session_id",
            "sequence",
            "kind",
            "key_id",
            "agent",
            "model",
            "harness",
            "task",
            "instruction_sha256",
            "client_session",
            "context_digest",
            "recorded_at",
        ],
    ),
    (
        "provenance_sessions",
        &[
            "session_id",
            "repo_id",
            "workspace_id",
            "identity_id",
            "actor",
            "agent",
            "channel",
            "model",
            "harness",
            "task",
            "instruction_sha256",
            "client_session",
            "declared_at",
            "declared_by_agent",
            "next_sequence",
            "missing_records",
            "problem",
            "started_at",
            "ended_at",
        ],
    ),
    (
        "push_subscriptions",
        &[
            "id",
            "token_id",
            "endpoint",
            "p256dh",
            "auth",
            "vapid_key",
            "raise_epoch",
            "raised_through",
            "created_at",
            "last_sent_at",
            "last_status",
            "last_error",
            "failing_since",
        ],
    ),
    (
        "reclaims",
        &[
            "id",
            "repo_id",
            "workspace_id",
            "reason",
            "snapshot_taken",
            "freed_bytes",
            "at",
            "detail",
        ],
    ),
    (
        "remote_tokens",
        &[
            "id",
            "name",
            "scope",
            "digest",
            "previous_digest",
            "previous_until",
            "created_at",
            "expires_at",
            "rotated_at",
            "revoked_at",
            "last_used_at",
            "last_used_from",
            "identity_id",
            "device_origin",
        ],
    ),
    (
        "repositories",
        &[
            "id",
            "root",
            "jj_repo_path",
            "colocated",
            "registered_at",
            "tracked_files",
        ],
    ),
    (
        "reverts",
        &["repo_id", "change_id", "destination", "created_at"],
    ),
    (
        "session_keys",
        &[
            "key_id",
            "session_id",
            "identity_id",
            "authority_id",
            "actor",
            "presence",
            "custody",
            "certificate",
            "not_before",
            "not_after",
            "issued_at",
            "issued_by_agent",
            "remote_token_id",
            "revoked_at",
            "invalid_from",
            "revoke_reason",
            "issuer_kind",
            "oidc_id",
            "passkey_id",
            "approval_id",
            "web_session",
            "spent_repo_id",
            "spent_evidence_id",
        ],
    ),
    (
        "sessions",
        &[
            "id",
            "identity_id",
            "actor",
            "agent",
            "created_at",
            "channel",
            "revoked_at",
            "invalid_from",
            "revoke_reason",
        ],
    ),
    (
        "snapshots",
        &[
            "repo_id",
            "workspace_id",
            "change_id",
            "kind",
            "local",
            "taken_at",
        ],
    ),
    (
        "store_remotes",
        &[
            "repo_id",
            "name",
            "store_repository_id",
            "epoch",
            "seen_sequence",
            "applied_sequence",
            "attestation_sequence",
            "stopped",
        ],
    ),
    (
        "stores",
        &[
            "repo_id",
            "name",
            "lockfile_hash",
            "path",
            "built_at",
            "sealed",
        ],
    ),
    (
        "undo_dependents",
        &[
            "repo_id",
            "undo_id",
            "change_id",
            "below_change_id",
            "conflicted",
            "closed_at",
            "close_reason",
            "close_transition_id",
        ],
    ),
    (
        "undo_records",
        &[
            "repo_id",
            "id",
            "status",
            "actor",
            "scope",
            "agent",
            "workspace_id",
            "session_id",
            "identity_id",
            "client_session",
            "remote_token_id",
            "remote_token_name",
            "web_session",
            "operation_collected",
            "created_at",
        ],
    ),
    (
        "web_touches",
        &[
            "digest",
            "repo_id",
            "starter",
            "origin",
            "rp_id",
            "identity_id",
            "issued_at",
            "expires_at",
            "spent_at",
        ],
    ),
    (
        "webhook_deliveries",
        &[
            "id",
            "repo_id",
            "comment_id",
            "endpoint",
            "state",
            "attempts",
            "next_attempt_at",
            "created_at",
            "last_attempt_at",
            "last_status",
            "last_error",
            "sent_at",
        ],
    ),
    (
        "workspace_base_moves",
        &[
            "repo_id",
            "workspace_id",
            "by_workspace_id",
            "by_owner",
            "kind",
            "below_change_id",
            "moves",
            "first_at",
            "last_at",
        ],
    ),
    (
        "workspace_disk",
        &[
            "repo_id",
            "workspace_id",
            "tracked_bytes",
            "build_bytes",
            "unshared_bytes",
            "files",
            "largest",
            "missing_dependencies",
            "incomplete",
            "measured_at",
            "build_output",
            "evicted_at",
            "evicted_bytes",
            "evict_reason",
        ],
    ),
    (
        "workspaces",
        &[
            "id",
            "repo_id",
            "owner",
            "purpose",
            "change_id",
            "backend",
            "path",
            "state_dir",
            "lease_id",
            "state",
            "divergent",
            "attention",
            "created_at",
            "last_snapshot_at",
            "watcher",
            "remote_token_id",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::db::Db;

    /// Each difference between the schema and the registry, saying what to do
    /// about it. `later` is a schema change applied after every migration.
    fn problems(later: &str) -> Vec<String> {
        let db = Db::open_in_memory().unwrap();
        let schema: BTreeSet<(String, String)> = db
            .with(|conn| {
                conn.execute_batch(later)?;
                // `xinfo`, so that a generated column is not passed over.
                conn.prepare(
                    "SELECT m.name, p.name FROM sqlite_schema m, pragma_table_xinfo(m.name) p
                     WHERE m.type = 'table' AND m.name NOT GLOB 'sqlite_*'",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
            })
            .unwrap();
        let registered = ID_COLUMNS
            .iter()
            .map(|entry| (entry.table, entry.column))
            .chain(
                NON_ID_COLUMNS
                    .iter()
                    .flat_map(|(table, columns)| columns.iter().map(|column| (*table, *column))),
            );

        let mut seen = BTreeSet::new();
        let mut problems = Vec::new();
        for (table, column) in registered {
            if !seen.insert((table.to_owned(), column.to_owned())) {
                problems.push(format!(
                    "{table}.{column} is classified twice: keep one of its entries"
                ));
            }
        }
        for (table, column) in schema.difference(&seen) {
            problems.push(format!(
                "{table}.{column} is not classified: if it holds a git or jj id, add it to \
                 ID_COLUMNS with what migration does with it, else add it to NON_ID_COLUMNS"
            ));
        }
        for (table, column) in seen.difference(&schema) {
            problems.push(format!(
                "{table}.{column} is classified but the schema has no such column: \
                 remove its entry, or give it the column's new name"
            ));
        }
        problems
    }

    #[test]
    fn every_column_is_classified() {
        let problems = problems("");
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn a_new_column_fails_until_it_is_classified() {
        let problems = problems("ALTER TABLE landings ADD COLUMN fixture_commit TEXT");
        assert_eq!(
            problems,
            [
                "landings.fixture_commit is not classified: if it holds a git or jj id, add it to \
              ID_COLUMNS with what migration does with it, else add it to NON_ID_COLUMNS"
            ]
        );
    }

    #[test]
    fn a_classified_column_that_is_gone_fails() {
        let problems = problems("ALTER TABLE reclaims DROP COLUMN final_op_id");
        assert_eq!(
            problems,
            [
                "reclaims.final_op_id is classified but the schema has no such column: \
              remove its entry, or give it the column's new name"
            ]
        );
    }

    /// The whole operation log is rewritten, so a kept operation id would
    /// name nothing.
    #[test]
    fn no_operation_id_is_kept() {
        for entry in ID_COLUMNS {
            if entry.shape.kinds().contains(&Operation) {
                assert_ne!(entry.at_migration, Keep, "{}.{}", entry.table, entry.column);
            }
        }
    }

    /// Migration rewrites a value of these shapes from its ids alone.
    #[test]
    fn a_rewritten_column_is_never_a_list_or_json() {
        for entry in ID_COLUMNS {
            if matches!(entry.at_migration, Map | MapCheckedPairs) {
                assert!(
                    matches!(entry.shape, One(_) | Joined(_) | BlobKey),
                    "{}.{}",
                    entry.table,
                    entry.column
                );
            }
        }
    }

    /// Whether `line` starts the definition of `function`. A comment or a
    /// call that names it does not.
    fn defines(line: &str, function: &str) -> bool {
        let mut rest = line.trim_start();
        for qualifier in ["pub(crate) ", "pub(super) ", "pub ", "const ", "async "] {
            rest = rest.strip_prefix(qualifier).unwrap_or(rest);
        }
        rest.strip_prefix("fn ")
            .and_then(|rest| rest.strip_prefix(function))
            .is_some_and(|rest| rest.starts_with(['(', '<']))
    }

    #[test]
    fn a_named_read_is_of_a_kept_column_and_exists() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in ID_COLUMNS {
            let column = format!("{}.{}", entry.table, entry.column);
            assert!(
                entry.read_with_current.is_empty() || entry.at_migration == Keep,
                "{column} is rewritten, so no read has to translate it"
            );
            for (file, function) in entry.read_with_current {
                let source = std::fs::read_to_string(src.join(file)).expect(file);
                let found = source.lines().filter(|line| defines(line, function));
                assert_eq!(
                    found.count(),
                    1,
                    "{column}: {file} must define `{function}` once; name the function that reads it now"
                );
            }
        }
    }
}
