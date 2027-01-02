//! Queries on `landings`, `landing_changes`, `landing_evidence` and
//! `landing_policies` (R3.13, ADR 0064).
//!
//! A landing row is written when the gate decides: `blocked`, or `queued`
//! once the enqueue transition is committed. The worker finishes it
//! `landed`, `dequeued` or `cancelled` ([`Db::finish_landing`]), which for a
//! landing also pins the evidence its changes' satisfied rules used, links
//! that evidence to the change, and keeps the policy bytes. All four tables
//! are per repository and deleted with it ([`Db::delete_repository`]); GC
//! maps operation ids ([`Db::map_landing_operations`]) and deletes nothing.

use std::collections::HashMap;
use std::fmt::Write as _;

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension as _, Row, Transaction, params, params_from_iter};

use reef_lib::jj::CommitIdHex;
use reef_lib::jj::revset::Destinations;
use reef_lib::jj::undo::Landings;

use super::landing_requests::{LandingRequestRow, record_landing_request_in};
use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

/// The rows that make a bookmark a landing destination (#479, S-348): a
/// landing's row is queued before its land operation is written, and
/// landed after.
const DESTINATION_ROWS: &str = "outcome IN ('landed', 'queued')";

/// One landing, as `landings` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandingRow {
    /// The repository.
    pub repo_id: RepoId,
    /// `lnd_` and 16 hex digits.
    pub id: String,
    /// The destination bookmark.
    pub destination: String,
    /// Its head when read.
    pub destination_before: Option<String>,
    /// Its head after a landing.
    pub destination_after: Option<String>,
    /// `blocked`, `queued`, `landed`, `dequeued` or `cancelled`.
    pub outcome: String,
    /// For blocked and dequeued: `policy`, `conflicted`, `unlanded_parents`,
    /// `amended`, `destination`, `busy` or `failed`.
    pub reason: Option<String>,
    /// More about the reason.
    pub message: Option<String>,
    /// The commit the policy was read from.
    pub policy_commit: Option<String>,
    /// The policy file's blob id there.
    pub policy_blob: Option<String>,
    /// The SHA-256 of the bytes evaluated.
    pub policy_sha256: Option<String>,
    /// How many identical blocked requests it stands for.
    pub attempts: u32,
    /// The enqueue transition's operation.
    pub enqueue_operation_id: Option<String>,
    /// The land or dequeue transition's operation.
    pub operation_id: Option<String>,
    /// GC dropped `operation_id`.
    pub operation_collected: bool,
    /// The `reef-agent` that asked.
    pub agent: Option<String>,
    /// `human`, `agent` or `daemon`.
    pub actor: Option<String>,
    /// The identity that asked, by name.
    pub identity_name: Option<String>,
    /// The remote token that asked: id.
    pub remote_token: Option<String>,
    /// Its name then.
    pub remote_token_name: Option<String>,
    /// The web UI session that asked (R3.31).
    pub web_session: Option<String>,
    /// When it was asked for.
    pub created_at: Timestamp,
    /// When it finished.
    pub finished_at: Option<Timestamp>,
    /// The batch it is, or was last, in (R3.14).
    pub batch_id: Option<String>,
    /// The `[history]` table it landed under, as JSON (R3.16).
    pub history: Option<String>,
    /// When a push first carried its landed commit to the destination's git
    /// remote (R3.17).
    pub pushed_at: Option<Timestamp>,
    /// That push's operation.
    pub push_operation_id: Option<String>,
    /// The landing id of its stack's head in the request that made it
    /// (R3.10); `None` for a change landed alone.
    pub stack: Option<String>,
    /// Its place in that stack, from 0 at the bottom.
    pub stack_position: Option<u32>,
    /// The evaluation key the automatic service queued it under (R3.45);
    /// `None` for a landing a client asked for.
    pub automatic_key: Option<String>,
    /// What its last judgment's `[[priority.rule]]` entries added (R3.21).
    pub priority_add: i64,
    /// The policy's `[priority] human` then (R3.21).
    pub priority_human: i64,
    /// Why a person waits on it: `request`, `proposal`, `signoff`,
    /// comma-separated; empty when only an agent does (R3.21).
    pub waiting: String,
    /// The `[[priority.rule]]` entries that matched, by index (R3.21).
    pub priority_rules: Vec<u32>,
}

/// One change of a landing, as `landing_changes` holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandingChangeRow {
    /// Its place in the landing, from 0.
    pub position: u32,
    /// The change, in hex.
    pub change_id: String,
    /// The commit it was queued at.
    pub queued_commit: String,
    /// That commit's tree.
    pub queued_tree: Option<String>,
    /// The commit that landed.
    pub landed_commit: Option<String>,
    /// Its tree.
    pub landed_tree: Option<String>,
    /// Whether it was rebased.
    pub rebased: bool,
    /// `{"paths": [...], "total": n}`.
    pub overlap: Option<String>,
    /// `{"paths": [...], "total": n}`.
    pub conflicts: Option<String>,
    /// `allow`, `block`, `no_policy` or `invalid_policy`.
    pub decision: Option<String>,
    /// `reef_policy::Evaluation` as JSON.
    pub evaluation: Option<String>,
    /// The SHA-256 of `evaluation`, for deduplicating blocked attempts.
    pub evaluation_sha256: Option<String>,
    /// The tree its `[[require]]` rules were judged on in its batch
    /// (R3.14).
    pub tested_tree: Option<String>,
    /// The trial commit carrying it.
    pub tested_commit: Option<String>,
    /// The evaluation over the tested tree's evidence, as JSON.
    pub tested_evaluation: Option<String>,
    /// Its position in its batch, from 1.
    pub batch_position: Option<u32>,
    /// Whether it landed with its description rewritten as a summary
    /// (R3.16).
    pub summarized: bool,
}

/// A landing and its changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredLanding {
    /// The landing.
    pub row: LandingRow,
    /// Its changes, in order.
    pub changes: Vec<LandingChangeRow>,
    /// The evidence it pinned: `(change, evidence id)`.
    pub pinned: Vec<(String, String)>,
}

/// What [`Db::landing_page`] selects.
#[derive(Clone, Debug, Default)]
pub struct LandingFilter {
    /// Destination bookmarks; empty for all.
    pub destinations: Vec<String>,
    /// Outcomes; empty for all.
    pub outcomes: Vec<String>,
    /// Change id prefixes; empty for all.
    pub changes: Vec<String>,
    /// Only landings that finished after this.
    pub finished_after: Option<Timestamp>,
}

impl LandingFilter {
    /// Whether `landing` passes, as [`Db::landing_page`]'s SQL selects it.
    /// A listing that filters in memory, as the queue's order does, uses this
    /// so the two agree.
    pub(crate) fn matches(&self, landing: &StoredLanding) -> bool {
        let row = &landing.row;
        let destination =
            self.destinations.is_empty() || self.destinations.contains(&row.destination);
        let outcome = self.outcomes.is_empty() || self.outcomes.contains(&row.outcome);
        let change = self.changes.is_empty()
            || landing.changes.iter().any(|change| {
                self.changes
                    .iter()
                    .any(|prefix| change.change_id.starts_with(prefix.as_str()))
            });
        let finished = self
            .finished_after
            .is_none_or(|after| row.finished_at.is_some_and(|at| at > after));
        destination && outcome && change && finished
    }
}

const COLUMNS: &str = "repo_id, id, destination, destination_before, destination_after, outcome,
     reason, message, policy_commit, policy_blob, policy_sha256, attempts, enqueue_operation_id,
     operation_id, operation_collected, agent, actor, identity_name, remote_token,
     remote_token_name, created_at, finished_at, batch_id, history, pushed_at, push_operation_id,
     stack, stack_position, automatic_key, web_session, priority_add, priority_human, waiting,
     priority_rules";

const CHANGE_COLUMNS: &str = "position, change_id, queued_commit, queued_tree, landed_commit,
     landed_tree, rebased, overlap, conflicts, decision, evaluation, evaluation_sha256,
     tested_tree, tested_commit, tested_evaluation, batch_position, summarized";

fn landing_from_row(row: &Row<'_>) -> rusqlite::Result<LandingRow> {
    Ok(LandingRow {
        repo_id: row.get(0)?,
        id: row.get(1)?,
        destination: row.get(2)?,
        destination_before: row.get(3)?,
        destination_after: row.get(4)?,
        outcome: row.get(5)?,
        reason: row.get(6)?,
        message: row.get(7)?,
        policy_commit: row.get(8)?,
        policy_blob: row.get(9)?,
        policy_sha256: row.get(10)?,
        attempts: u32::try_from(row.get::<_, i64>(11)?).unwrap_or(u32::MAX),
        enqueue_operation_id: row.get(12)?,
        operation_id: row.get(13)?,
        operation_collected: row.get::<_, i64>(14)? != 0,
        agent: row.get(15)?,
        actor: row.get(16)?,
        identity_name: row.get(17)?,
        remote_token: row.get(18)?,
        remote_token_name: row.get(19)?,
        created_at: row.get(20)?,
        finished_at: row.get(21)?,
        batch_id: row.get(22)?,
        history: row.get(23)?,
        pushed_at: row.get(24)?,
        push_operation_id: row.get(25)?,
        stack: row.get(26)?,
        stack_position: row
            .get::<_, Option<i64>>(27)?
            .and_then(|position| u32::try_from(position).ok()),
        automatic_key: row.get(28)?,
        web_session: row.get(29)?,
        priority_add: row.get(30)?,
        priority_human: row.get(31)?,
        waiting: row.get(32)?,
        priority_rules: row.get::<_, String>(33).and_then(|text| {
            serde_json::from_str(&text).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    33,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })?,
    })
}

fn change_from_row(row: &Row<'_>) -> rusqlite::Result<LandingChangeRow> {
    Ok(LandingChangeRow {
        position: u32::try_from(row.get::<_, i64>(0)?).unwrap_or(u32::MAX),
        change_id: row.get(1)?,
        queued_commit: row.get(2)?,
        queued_tree: row.get(3)?,
        landed_commit: row.get(4)?,
        landed_tree: row.get(5)?,
        rebased: row.get::<_, i64>(6)? != 0,
        overlap: row.get(7)?,
        conflicts: row.get(8)?,
        decision: row.get(9)?,
        evaluation: row.get(10)?,
        evaluation_sha256: row.get(11)?,
        tested_tree: row.get(12)?,
        tested_commit: row.get(13)?,
        tested_evaluation: row.get(14)?,
        batch_position: row
            .get::<_, Option<i64>>(15)?
            .and_then(|position| u32::try_from(position).ok()),
        summarized: row.get::<_, i64>(16)? != 0,
    })
}

fn write_landing_in(tx: &Transaction<'_>, row: &LandingRow) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "INSERT OR REPLACE INTO landings({COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
                     ?31, ?32, ?33, ?34)"
        ),
        params![
            row.repo_id,
            row.id,
            row.destination,
            row.destination_before,
            row.destination_after,
            row.outcome,
            row.reason,
            row.message,
            row.policy_commit,
            row.policy_blob,
            row.policy_sha256,
            i64::from(row.attempts),
            row.enqueue_operation_id,
            row.operation_id,
            i64::from(row.operation_collected),
            row.agent,
            row.actor,
            row.identity_name,
            row.remote_token,
            row.remote_token_name,
            row.created_at,
            row.finished_at,
            row.batch_id,
            row.history,
            row.pushed_at,
            row.push_operation_id,
            row.stack,
            row.stack_position.map(i64::from),
            row.automatic_key,
            row.web_session,
            row.priority_add,
            row.priority_human,
            row.waiting,
            serde_json::to_string(&row.priority_rules).unwrap_or_else(|_| "[]".to_owned()),
        ],
    )?;
    Ok(())
}

fn write_changes_in(
    tx: &Transaction<'_>,
    repo: RepoId,
    landing: &str,
    changes: &[LandingChangeRow],
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM landing_changes WHERE repo_id = ?1 AND landing_id = ?2",
        params![repo, landing],
    )?;
    for change in changes {
        tx.execute(
            &format!(
                "INSERT INTO landing_changes(repo_id, landing_id, {CHANGE_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17, ?18, ?19)"
            ),
            params![
                repo,
                landing,
                i64::from(change.position),
                change.change_id,
                change.queued_commit,
                change.queued_tree,
                change.landed_commit,
                change.landed_tree,
                i64::from(change.rebased),
                change.overlap,
                change.conflicts,
                change.decision,
                change.evaluation,
                change.evaluation_sha256,
                change.tested_tree,
                change.tested_commit,
                change.tested_evaluation,
                change.batch_position.map(i64::from),
                i64::from(change.summarized),
            ],
        )?;
    }
    Ok(())
}

/// Appends ` AND <expr> IN (?, ...)` for `values`.
fn push_in(sql: &mut String, args: &mut Vec<SqlValue>, expr: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    let marks = vec!["?"; values.len()].join(", ");
    let _ = write!(sql, " AND {expr} IN ({marks})");
    args.extend(values.iter().cloned().map(SqlValue::Text));
}

impl Db {
    /// Writes `row` and its `changes`, replacing any row with its id.
    /// `request`, when given, is the `landing_requests` row written in the
    /// same transaction (R4.01, ADR 0127 decision 14).
    pub fn write_landing(
        &self,
        row: &LandingRow,
        changes: &[LandingChangeRow],
        request: Option<&LandingRequestRow>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            write_landing_in(tx, row)?;
            write_changes_in(tx, row.repo_id, &row.id, changes)?;
            if let Some(request) = request {
                record_landing_request_in(tx, request)?;
            }
            Ok(())
        })
    }

    /// Writes every landing of `landings` and its changes in one
    /// transaction (R3.10: a stack's landings are seen together or not at
    /// all), with `request` in the same transaction when given (R4.01, ADR
    /// 0127 decision 14).
    pub fn write_landings(
        &self,
        landings: &[(LandingRow, Vec<LandingChangeRow>)],
        request: Option<&LandingRequestRow>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            for (row, changes) in landings {
                write_landing_in(tx, row)?;
                write_changes_in(tx, row.repo_id, &row.id, changes)?;
            }
            if let Some(request) = request {
                record_landing_request_in(tx, request)?;
            }
            Ok(())
        })
    }

    /// Finishes a landing: writes `row` and its `changes`, and for a landed
    /// one pins `pins` (`(change, evidence id)`, linked to the change at
    /// `commit`), and keeps `policy` (`(sha256, bytes)`), in one
    /// transaction.
    pub fn finish_landing(
        &self,
        row: &LandingRow,
        changes: &[LandingChangeRow],
        pins: &[(String, String)],
        policy: Option<(&str, &[u8])>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            write_landing_in(tx, row)?;
            write_changes_in(tx, row.repo_id, &row.id, changes)?;
            let at = row.finished_at.unwrap_or(row.created_at);
            for (change, evidence) in pins {
                tx.execute(
                    "INSERT INTO landing_evidence(repo_id, landing_id, change_id, evidence_id)
                     VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                    params![row.repo_id, row.id, change, evidence],
                )?;
                let commit = changes
                    .iter()
                    .find(|c| c.change_id == *change)
                    .and_then(|c| c.landed_commit.clone());
                tx.execute(
                    "INSERT INTO evidence_links(repo_id, change_id, evidence_id, commit_id, linked_at)
                     SELECT ?1, ?2, ?3, ?4, ?5
                     WHERE EXISTS (SELECT 1 FROM evidence WHERE repo_id = ?1 AND id = ?3)
                     ON CONFLICT DO NOTHING",
                    params![row.repo_id, change, evidence, commit, at],
                )?;
            }
            if let Some((sha256, bytes)) = policy {
                tx.execute(
                    "INSERT INTO landing_policies(repo_id, sha256, bytes, first_used_at)
                     VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                    params![row.repo_id, sha256, bytes, at],
                )?;
            }
            Ok(())
        })
    }

    /// Adds `reason` to queued landing `id`'s `waiting`, keeping the order
    /// `request,proposal,signoff`; a no-op when it is already there or the
    /// landing is no longer queued (R3.21).
    pub fn add_waiting(&self, repo: RepoId, id: &str, reason: &str) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            let waiting: Option<String> = tx
                .query_row(
                    "SELECT waiting FROM landings
                     WHERE repo_id = ?1 AND id = ?2 AND outcome = 'queued'",
                    params![repo, id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(waiting) = waiting else {
                return Ok(());
            };
            let mut present: Vec<&str> =
                waiting.split(',').filter(|word| !word.is_empty()).collect();
            if !present.contains(&reason) {
                present.push(reason);
            }
            let order = ["request", "proposal", "signoff"];
            present.sort_by_key(|word| {
                order
                    .iter()
                    .position(|known| known == word)
                    .unwrap_or(usize::MAX)
            });
            tx.execute(
                "UPDATE landings SET waiting = ?3 WHERE repo_id = ?1 AND id = ?2",
                params![repo, id, present.join(",")],
            )?;
            Ok(())
        })
    }

    /// Counts one more identical blocked request on landing `id`, with
    /// `request` in the same transaction when given (R4.01, ADR 0127
    /// decision 14).
    pub fn bump_landing_attempts(
        &self,
        repo: RepoId,
        id: &str,
        at: Timestamp,
        request: Option<&LandingRequestRow>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            tx.execute(
                "UPDATE landings SET attempts = attempts + 1, finished_at = ?3
                 WHERE repo_id = ?1 AND id = ?2",
                params![repo, id, at],
            )?;
            if let Some(request) = request {
                record_landing_request_in(tx, request)?;
            }
            Ok(())
        })
    }

    /// Records landing `id` as the change at `position` of the stack whose
    /// head's landing is `stack` (R3.10).
    pub fn set_landing_stack(
        &self,
        repo: RepoId,
        id: &str,
        stack: &str,
        position: u32,
    ) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE landings SET stack = ?3, stack_position = ?4 WHERE repo_id = ?1 AND id = ?2",
                params![repo, id, stack, i64::from(position)],
            )?;
            Ok(())
        })
    }

    pub(super) fn landings_where(
        &self,
        tail: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<StoredLanding>, DbError> {
        self.with(|conn| {
            let rows: Vec<LandingRow> = {
                let mut statement =
                    conn.prepare(&format!("SELECT {COLUMNS} FROM landings l {tail}"))?;
                statement
                    .query_map(args, landing_from_row)?
                    .collect::<Result<_, _>>()?
            };
            let mut out = Vec::with_capacity(rows.len());
            let mut changes = conn.prepare(&format!(
                "SELECT {CHANGE_COLUMNS} FROM landing_changes
                 WHERE repo_id = ?1 AND landing_id = ?2 ORDER BY position"
            ))?;
            let mut pins = conn.prepare(
                "SELECT change_id, evidence_id FROM landing_evidence
                 WHERE repo_id = ?1 AND landing_id = ?2 ORDER BY change_id, evidence_id",
            )?;
            for row in rows {
                let landing_changes = changes
                    .query_map(params![row.repo_id, row.id], change_from_row)?
                    .collect::<Result<_, _>>()?;
                let pinned = pins
                    .query_map(params![row.repo_id, row.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                out.push(StoredLanding {
                    row,
                    changes: landing_changes,
                    pinned,
                });
            }
            Ok(out)
        })
    }

    /// Landing `id`.
    pub fn landing(&self, repo: RepoId, id: &str) -> Result<Option<StoredLanding>, DbError> {
        Ok(self
            .landings_where("WHERE repo_id = ?1 AND id = ?2", &[&repo, &id])?
            .into_iter()
            .next())
    }

    /// The latest landing of the change whose id starts with `change`.
    pub fn latest_landing_of(
        &self,
        repo: RepoId,
        change: &str,
    ) -> Result<Option<StoredLanding>, DbError> {
        let prefix = format!("{change}%");
        Ok(self
            .landings_where(
                "WHERE repo_id = ?1 AND id IN (SELECT landing_id FROM landing_changes
                   WHERE repo_id = ?1 AND change_id LIKE ?2)
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                &[&repo, &prefix],
            )?
            .into_iter()
            .next())
    }

    /// The newest landing with outcome `landed` that has a `landing_changes`
    /// row for `change`, preferring the row whose `landed_commit` is one of
    /// `commits`, the names of one commit (R3.37).
    pub fn landed_landing_of(
        &self,
        repo: RepoId,
        change: &str,
        commits: &[String],
    ) -> Result<Option<StoredLanding>, DbError> {
        let id: Option<String> = self.with(|conn| {
            let marks = vec!["?"; commits.len()].join(", ");
            let key = [repo.as_hex(), change.to_owned()];
            conn.query_row(
                &format!(
                    "SELECT l.id FROM landings l
                     JOIN landing_changes c ON c.repo_id = l.repo_id AND c.landing_id = l.id
                     WHERE l.repo_id = ? AND l.outcome = 'landed' AND c.change_id = ?
                     ORDER BY (c.landed_commit IN ({marks})) DESC, l.finished_at DESC, l.id DESC
                     LIMIT 1"
                ),
                params_from_iter(key.iter().chain(commits)),
                |row| row.get(0),
            )
            .optional()
        })?;
        match id {
            Some(id) => self.landing(repo, &id),
            None => Ok(None),
        }
    }

    /// How many changes the landing operation `operation` landed: a group
    /// landed together (R3.47).
    pub fn landed_by_operation(&self, repo: RepoId, operation: &str) -> Result<usize, DbError> {
        self.with(|conn| {
            // `INDEXED BY`: the index `landings_by_operation` is for (#480),
            // which the planner does not choose on its own here: it takes
            // the primary key by `repo_id` and filters the rest.
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM landing_changes c
                 WHERE c.repo_id = ?1 AND c.landed_commit IS NOT NULL
                   AND c.landing_id IN (
                     SELECT l.id FROM landings l INDEXED BY landings_by_operation
                     WHERE l.repo_id = ?1 AND l.operation_id = ?2 AND l.outcome = 'landed')",
                params![repo, operation],
                |row| row.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
    }

    /// The queued landing of `change`, if any.
    pub fn open_landing_of(
        &self,
        repo: RepoId,
        change: &str,
    ) -> Result<Option<StoredLanding>, DbError> {
        Ok(self
            .landings_where(
                "WHERE repo_id = ?1 AND outcome = 'queued' AND id IN (
                   SELECT landing_id FROM landing_changes WHERE repo_id = ?1 AND change_id = ?2)
                 ORDER BY created_at DESC LIMIT 1",
                &[&repo, &change],
            )?
            .into_iter()
            .next())
    }

    /// The landings one `LandChange` made for a stack whose head's landing
    /// is `stack` (R3.10), bottom first.
    pub fn landings_of_stack(
        &self,
        repo: RepoId,
        stack: &str,
    ) -> Result<Vec<StoredLanding>, DbError> {
        self.landings_where(
            "WHERE repo_id = ?1 AND stack = ?2 ORDER BY stack_position, created_at, id",
            &[&repo, &stack],
        )
    }

    /// Every queued landing of `repo`, oldest first.
    pub fn open_landings(&self, repo: RepoId) -> Result<Vec<StoredLanding>, DbError> {
        self.landings_where(
            "WHERE repo_id = ?1 AND outcome = 'queued' ORDER BY created_at, id",
            &[&repo],
        )
    }

    /// What `repo`'s landings say an undo never moves (S-348): the
    /// bookmarks a landing landed on, or is queued to land on (a landing's
    /// row is queued before its land operation is written, and landed
    /// after), in name order; and each landed landing's destination head
    /// after it, which keeps its history once the bookmark is renamed or
    /// deleted. One read of the repository's landed and queued rows.
    pub fn undo_landings(&self, repo: RepoId) -> Result<Landings, DbError> {
        let rows: Vec<(String, Option<String>)> = self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT DISTINCT destination,
                        CASE outcome WHEN 'landed' THEN destination_after END
                 FROM landings
                 WHERE repo_id = ?1 AND {DESTINATION_ROWS} ORDER BY 1, 2"
            ))?;
            statement
                .query_map([repo], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()
        })?;
        let mut destinations = Vec::new();
        let mut landed = Vec::new();
        for (destination, after) in rows {
            if let Some(after) = after.and_then(|after| after.parse::<CommitIdHex>().ok()) {
                landed.push((destination.clone(), after));
            }
            destinations.push(destination);
        }
        Ok(Landings {
            destinations: Destinations::new(destinations),
            landed,
        })
    }

    /// `repo`'s landing destinations (#479): the bookmarks a landing landed
    /// on, or is queued to land on, as [`Db::undo_landings`] reads them.
    /// Every write refuses to rewrite their history.
    pub fn landing_destinations(&self, repo: RepoId) -> Result<Destinations, DbError> {
        // One seek of `landings_destinations` per name rather than a read of
        // every landing: each write and snapshot asks.
        let names: Vec<String> = self.with(|conn| {
            let mut statement = conn.prepare_cached(&format!(
                "WITH RECURSIVE names(name) AS (
                     SELECT min(destination) FROM landings
                     WHERE repo_id = ?1 AND {DESTINATION_ROWS}
                     UNION ALL
                     SELECT (SELECT min(destination) FROM landings
                             WHERE repo_id = ?1 AND {DESTINATION_ROWS} AND destination > name)
                     FROM names WHERE name IS NOT NULL)
                 SELECT name FROM names WHERE name IS NOT NULL"
            ))?;
            statement
                .query_map([repo], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })?;
        Ok(Destinations::new(names))
    }

    /// How many landings of `repo` are queued.
    pub fn queued_landing_count(&self, repo: RepoId) -> Result<u64, DbError> {
        self.with(|conn| {
            let n: i64 = conn.query_row(
                "SELECT count(*) FROM landings WHERE repo_id = ?1 AND outcome = 'queued'",
                [repo],
                |row| row.get(0),
            )?;
            Ok(u64::try_from(n).unwrap_or(0))
        })
    }

    /// A page of `repo`'s landings matching `filter`, newest first, after
    /// `cursor` (`created_at`, id).
    pub fn landing_page(
        &self,
        repo: RepoId,
        filter: &LandingFilter,
        cursor: Option<(Timestamp, &str)>,
        limit: usize,
    ) -> Result<Vec<StoredLanding>, DbError> {
        let mut sql = String::from("WHERE repo_id = ?");
        let mut args: Vec<SqlValue> = vec![SqlValue::Text(repo.to_string())];
        push_in(&mut sql, &mut args, "destination", &filter.destinations);
        push_in(&mut sql, &mut args, "outcome", &filter.outcomes);
        if !filter.changes.is_empty() {
            let likes = vec!["change_id LIKE ?"; filter.changes.len()].join(" OR ");
            let _ = write!(
                sql,
                " AND id IN (SELECT landing_id FROM landing_changes c
                   WHERE c.repo_id = l.repo_id AND ({likes}))"
            );
            args.extend(
                filter
                    .changes
                    .iter()
                    .map(|c| SqlValue::Text(format!("{c}%"))),
            );
        }
        if let Some(after) = filter.finished_after {
            sql.push_str(" AND finished_at > ?");
            args.push(SqlValue::Integer(after.0));
        }
        if let Some((at, id)) = cursor {
            sql.push_str(" AND (created_at < ? OR (created_at = ? AND id < ?))");
            args.push(SqlValue::Integer(at.0));
            args.push(SqlValue::Integer(at.0));
            args.push(SqlValue::Text(id.to_owned()));
        }
        let _ = write!(sql, " ORDER BY created_at DESC, id DESC LIMIT {limit}");
        self.with(|conn| {
            let ids: Vec<String> = {
                let mut statement = conn.prepare(&format!("SELECT id FROM landings l {sql}"))?;
                statement
                    .query_map(params_from_iter(args.iter()), |row| row.get(0))?
                    .collect::<Result<_, _>>()?
            };
            Ok(ids)
        })
        .and_then(|ids| {
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(landing) = self.landing(repo, &id)? {
                    out.push(landing);
                }
            }
            Ok(out)
        })
    }

    /// The policy bytes `repo`'s landings kept under `sha256`.
    pub fn landing_policy(&self, repo: RepoId, sha256: &str) -> Result<Option<Vec<u8>>, DbError> {
        self.with(|conn| {
            conn.query_row(
                "SELECT bytes FROM landing_policies WHERE repo_id = ?1 AND sha256 = ?2",
                params![repo, sha256],
                |row| row.get(0),
            )
            .optional()
        })
    }

    /// GC's step: maps each landing's operation ids through `rewritten`; an
    /// operation not in it was dropped (`operation_collected`). Returns
    /// (mapped, collected).
    pub fn map_landing_operations(
        &self,
        repo: RepoId,
        rewritten: &HashMap<String, String>,
    ) -> Result<(usize, usize), DbError> {
        self.in_transaction(|tx| {
            let rows: Vec<(String, Option<String>, Option<String>)> = {
                let mut statement = tx.prepare(
                    "SELECT id, enqueue_operation_id,
                            CASE WHEN operation_collected = 0 THEN operation_id END
                     FROM landings
                     WHERE repo_id = ?1
                       AND (enqueue_operation_id IS NOT NULL
                            OR (operation_id IS NOT NULL AND operation_collected = 0))",
                )?;
                statement
                    .query_map([repo], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<Result<_, _>>()?
            };
            let (mut mapped, mut collected) = (0, 0);
            for (id, enqueue, operation) in rows {
                let enqueue = enqueue.map(|old| rewritten.get(&old).cloned().unwrap_or(old));
                let (operation, gone) = match operation {
                    Some(old) => match rewritten.get(&old) {
                        Some(new) => (Some(new.clone()), false),
                        None => (Some(old), true),
                    },
                    None => (None, false),
                };
                // An enqueue operation GC dropped keeps its old id;
                // `operation_collected` is about `operation_id`, and a row
                // already collected keeps its old id and flag.
                tx.execute(
                    "UPDATE landings SET enqueue_operation_id = ?3,
                       operation_id = COALESCE(?4, operation_id),
                       operation_collected = MAX(operation_collected, ?5)
                     WHERE repo_id = ?1 AND id = ?2",
                    params![repo, id, enqueue, operation, i64::from(gone)],
                )?;
                if gone {
                    collected += 1;
                } else {
                    mapped += 1;
                }
            }
            Ok((mapped, collected))
        })
    }

    /// Every repository with a queued landing or a queued change.
    pub fn repos_with_queued(&self) -> Result<Vec<RepoId>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT repo_id FROM landings WHERE outcome = 'queued'
                 UNION SELECT repo_id FROM lifecycle WHERE state = 'queued'",
            )?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })
    }

    /// `repo`'s queued changes with no queued landing: a crash cut the
    /// landing row after the enqueue.
    pub fn queued_without_landing(
        &self,
        repo: RepoId,
    ) -> Result<Vec<super::LifecycleRow>, DbError> {
        let rows = self.lifecycle_page(
            repo,
            &super::LifecycleFilter {
                states: vec!["queued".to_owned()],
                ..super::LifecycleFilter::default()
            },
            None,
            usize::try_from(crate::landing::MAX_QUEUED).unwrap_or(1000),
        )?;
        let mut out = Vec::new();
        for row in rows {
            if self.open_landing_of(repo, &row.change_id)?.is_none() {
                out.push(row);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `EXPLAIN QUERY PLAN` of `sql` with `params`, one line per step.
    fn plan(sql: &str, params: impl rusqlite::Params) -> Vec<String> {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            statement
                .query_map(params, |row| row.get::<_, String>(3))?
                .collect()
        })
        .unwrap()
    }

    // #478 test 14 (#480, R4-5): revert's group count, which StartRevert runs
    // a second time before the touch, is an index lookup.
    #[test]
    fn a_group_count_uses_its_index() {
        let repo: RepoId = "00000000000000aa".parse().unwrap();
        let steps = plan(
            "SELECT COUNT(*) FROM landing_changes c
             WHERE c.repo_id = ?1 AND c.landed_commit IS NOT NULL
               AND c.landing_id IN (
                 SELECT l.id FROM landings l INDEXED BY landings_by_operation
                 WHERE l.repo_id = ?1 AND l.operation_id = ?2 AND l.outcome = 'landed')",
            params![repo, "op"],
        );
        assert!(
            steps
                .iter()
                .any(|step| step.contains("landings_by_operation")),
            "{steps:?}"
        );
    }

    // R3.47 (S-348): an undo keeps the history of a bookmark something
    // landed on, or is queued to land on, since a landing's row turns
    // `landed` only after its operation; and each landed head, which
    // outlives its bookmark's name.
    #[test]
    fn undo_landings_are_landed_or_queued() {
        let db = Db::open_in_memory().unwrap();
        let repo: RepoId = "00000000000000aa".parse().unwrap();
        let other: RepoId = "00000000000000bb".parse().unwrap();
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        db.with(|conn| {
            for (n, (repo_id, destination, outcome, after)) in [
                (repo, "main", "landed", Some(&b)),
                (repo, "main", "landed", Some(&a)),
                (repo, "main", "landed", Some(&a)),
                (repo, "release", "queued", Some(&c)),
                (repo, "blocked", "blocked", Some(&c)),
                (repo, "dequeued", "dequeued", None),
                (repo, "cancelled", "cancelled", None),
                (other, "elsewhere", "landed", Some(&c)),
            ]
            .into_iter()
            .enumerate()
            {
                conn.execute(
                    "INSERT INTO landings(repo_id, id, destination, outcome, destination_after,
                                          created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                    params![
                        repo_id,
                        format!("lnd_{n:016x}"),
                        destination,
                        outcome,
                        after
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let hex = |text: &String| text.parse::<CommitIdHex>().unwrap();
        assert_eq!(
            db.undo_landings(repo).unwrap(),
            Landings {
                destinations: Destinations::new(["main".to_owned(), "release".to_owned()]),
                landed: vec![("main".to_owned(), hex(&a)), ("main".to_owned(), hex(&b))],
            }
        );
        // #479: the writes protect the bookmarks the undo does.
        assert_eq!(
            db.landing_destinations(repo).unwrap(),
            db.undo_landings(repo).unwrap().destinations
        );
    }

    /// #479's cost check: every write and snapshot reads the destinations,
    /// here from 10,000 landed rows of one repository, in a database on
    /// disk. `cargo nextest run -p reef-daemon --lib --run-ignored all
    /// landing_destinations_of_10_000_landings --nocapture`.
    #[test]
    #[ignore = "a measurement, not an assertion; see #479's cost"]
    fn landing_destinations_of_10_000_landings() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("reef.db")).unwrap();
        let repo: RepoId = "00000000000000aa".parse().unwrap();
        let other: RepoId = "00000000000000bb".parse().unwrap();
        let hex = |n: usize, len: usize| format!("{n:0len$x}");
        db.in_transaction(|tx| {
            for (repo_id, count) in [(repo, 10_000), (other, 10_000)] {
                for n in 0..count {
                    let destination = if n % 100 == 0 { "release" } else { "main" };
                    tx.execute(
                        "INSERT INTO landings(repo_id, id, destination, destination_before,
                             destination_after, outcome, message, policy_commit, policy_blob,
                             policy_sha256, enqueue_operation_id, operation_id, agent,
                             history, priority_rules, created_at, finished_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'landed', ?6, ?4, ?4, ?7, ?8, ?8,
                                 'agent-1', ?9, '[]', ?10, ?10)",
                        params![
                            repo_id,
                            format!("lnd_{n:016x}"),
                            destination,
                            hex(n, 40),
                            hex(n + 1, 40),
                            "landed after checks".repeat(5),
                            hex(n, 64),
                            hex(n, 128),
                            "{\"summary\":\"x\"}".repeat(10),
                            i64::try_from(n).unwrap(),
                        ],
                    )?;
                }
            }
            Ok(())
        })
        .unwrap();
        let mut took: Vec<std::time::Duration> = (0..1_000)
            .map(|_| {
                let started = std::time::Instant::now();
                let destinations = db.landing_destinations(repo).unwrap();
                let elapsed = started.elapsed();
                assert_eq!(destinations.names(), ["main", "release"]);
                elapsed
            })
            .collect();
        took.sort();
        println!(
            "landing_destinations at 10,000 landed rows: p50 {:?}, p99 {:?}",
            took[took.len() / 2],
            took[took.len() * 99 / 100]
        );
    }
}
