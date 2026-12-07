//! Queries on `undo_records` and `undo_dependents` (R3.26): every undo the
//! daemon writes, and the changes built on what it took back.
//!
//! A record is written pending before the undo's operation, whose
//! `reef.undo` attribute carries its id, and committed with the operation's
//! id after. The next start confirms a pending record by finding its
//! operation, or drops it. A dependent row is open until its owner proposes
//! the change again, the undo is undone, the change is abandoned, or GC
//! deletes it.

use std::collections::{HashMap, HashSet};

use rusqlite::{OptionalExtension as _, Transaction, params};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

/// The columns of `undo_records`, in the order [`record_from_row`] reads
/// them and [`RECORD_COLUMNS`] selects them.
const RECORD_COLUMNS: &str = "r.repo_id, r.id, r.status, r.undone_operation_id, r.operation_id, \
     r.actor, r.scope, r.agent, r.workspace_id, r.session_id, r.identity_id, \
     r.client_session, r.remote_token_id, r.remote_token_name, r.web_session, \
     r.operation_collected, r.created_at";

/// The columns of `undo_dependents`, in the order [`dependent_from_row`]
/// reads them.
const DEPENDENT_COLUMNS: &str = "d.repo_id, d.undo_id, d.change_id, d.below_change_id, \
     d.from_commit_id, d.to_commit_id, d.conflicted, d.closed_at, d.close_reason, \
     d.close_transition_id";

/// An undo the daemon recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoRecordRow {
    /// The repository.
    pub repo_id: RepoId,
    /// `und_` and 16 hex digits.
    pub id: String,
    /// `pending` or `committed`.
    pub status: String,
    /// The operation undone, full hex.
    pub undone_operation_id: String,
    /// The undo's own operation, once committed.
    pub operation_id: Option<String>,
    /// `human` or `agent`.
    pub actor: String,
    /// `own` or `person`.
    pub scope: String,
    /// The caller's declared agent, untrusted text.
    pub agent: Option<String>,
    /// The workspace the caller named.
    pub workspace_id: Option<String>,
    /// The caller's workspace's provenance session, if it has one.
    pub session_id: Option<String>,
    /// That session's identity.
    pub identity_id: Option<String>,
    /// Its declared client session.
    pub client_session: Option<String>,
    /// The remote token, through the remote listener.
    pub remote_token_id: Option<String>,
    /// Its name.
    pub remote_token_name: Option<String>,
    /// The web UI session, through the web listener.
    pub web_session: Option<String>,
    /// GC dropped the undo's own operation.
    pub operation_collected: bool,
    /// When it was written.
    pub created_at: Timestamp,
}

/// A change an undo rebased because it was built on what the undo took
/// back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoDependentRow {
    /// The repository.
    pub repo_id: RepoId,
    /// The record, `und_<16 hex>`.
    pub undo_id: String,
    /// The dependent change, in hex.
    pub change_id: String,
    /// The nearest change the undone operation wrote, below it.
    pub below_change_id: String,
    /// Its commit before the undo.
    pub from_commit_id: String,
    /// And after it.
    pub to_commit_id: String,
    /// jj's conflict in `to_commit_id`.
    pub conflicted: bool,
    /// When the mark closed.
    pub closed_at: Option<Timestamp>,
    /// `proposed`, `redone` or `abandoned`.
    pub close_reason: Option<String>,
    /// The proposal that closed it.
    pub close_transition_id: Option<String>,
}

fn record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UndoRecordRow> {
    Ok(UndoRecordRow {
        repo_id: row.get(0)?,
        id: row.get(1)?,
        status: row.get(2)?,
        undone_operation_id: row.get(3)?,
        operation_id: row.get(4)?,
        actor: row.get(5)?,
        scope: row.get(6)?,
        agent: row.get(7)?,
        workspace_id: row.get(8)?,
        session_id: row.get(9)?,
        identity_id: row.get(10)?,
        client_session: row.get(11)?,
        remote_token_id: row.get(12)?,
        remote_token_name: row.get(13)?,
        web_session: row.get(14)?,
        operation_collected: row.get(15)?,
        created_at: Timestamp(row.get(16)?),
    })
}

/// The record's columns in a joined `SELECT`, before the dependent's.
const RECORD_FIELDS: usize = 17;

/// The dependent's columns, starting at `offset`.
fn dependent_from_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<UndoDependentRow> {
    let at = |index: usize| offset + index;
    Ok(UndoDependentRow {
        repo_id: row.get(at(0))?,
        undo_id: row.get(at(1))?,
        change_id: row.get(at(2))?,
        below_change_id: row.get(at(3))?,
        from_commit_id: row.get(at(4))?,
        to_commit_id: row.get(at(5))?,
        conflicted: row.get(at(6))?,
        closed_at: row.get::<_, Option<i64>>(at(7))?.map(Timestamp),
        close_reason: row.get(at(8))?,
        close_transition_id: row.get(at(9))?,
    })
}

impl Db {
    /// Writes `record`, pending, before its undo's operation.
    pub fn insert_pending_undo(&self, record: &UndoRecordRow) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO undo_records(repo_id, id, status, undone_operation_id, operation_id,
                     actor, scope, agent, workspace_id, session_id, identity_id, client_session,
                     remote_token_id, remote_token_name, web_session, operation_collected,
                     created_at)
                 VALUES (?1, ?2, 'pending', ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                         ?13, 0, ?14)",
                params![
                    record.repo_id,
                    record.id,
                    record.undone_operation_id,
                    record.actor,
                    record.scope,
                    record.agent,
                    record.workspace_id,
                    record.session_id,
                    record.identity_id,
                    record.client_session,
                    record.remote_token_id,
                    record.remote_token_name,
                    record.web_session,
                    record.created_at.0,
                ],
            )?;
            Ok(())
        })
    }

    /// Deletes the pending record `id`: its undo's operation was never
    /// written.
    pub fn delete_pending_undo(&self, repo: RepoId, id: &str) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM undo_records
                 WHERE repo_id = ?1 AND id = ?2 AND status = 'pending'",
                params![repo, id],
            )?;
            Ok(())
        })
    }

    /// Commits the pending record `id` with its undo's operation and the
    /// dependent rows it wrote, in one transaction.
    pub fn commit_undo(
        &self,
        repo: RepoId,
        id: &str,
        operation_id: &str,
        rows: &[UndoDependentRow],
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            tx.execute(
                "UPDATE undo_records SET status = 'committed', operation_id = ?3
                 WHERE repo_id = ?1 AND id = ?2 AND status = 'pending'",
                params![repo, id, operation_id],
            )?;
            for row in rows {
                tx.execute(
                    "INSERT INTO undo_dependents(repo_id, undo_id, change_id, below_change_id,
                         from_commit_id, to_commit_id, conflicted, closed_at, close_reason,
                         close_transition_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, NULL)",
                    params![
                        row.repo_id,
                        row.undo_id,
                        row.change_id,
                        row.below_change_id,
                        row.from_commit_id,
                        row.to_commit_id,
                        row.conflicted,
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// Every pending record, of every repository, oldest first.
    pub fn pending_undos(&self) -> Result<Vec<UndoRecordRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {RECORD_COLUMNS} FROM undo_records r
                 WHERE r.status = 'pending' ORDER BY r.created_at, r.id"
            ))?;
            statement
                .query_map([], record_from_row)?
                .collect::<Result<_, _>>()
        })
    }

    /// The open dependent rows of `repo` with their records (of `only`'s
    /// changes, when given), newest record first.
    pub fn open_undone(
        &self,
        repo: RepoId,
        only: Option<&[String]>,
    ) -> Result<Vec<(UndoRecordRow, UndoDependentRow)>, DbError> {
        self.with(|conn| {
            let filter = match only {
                None | Some([]) => String::new(),
                Some(_) => " AND d.change_id IN (SELECT value FROM json_each(?2))".to_owned(),
            };
            let mut statement = conn.prepare(&format!(
                "SELECT {RECORD_COLUMNS}, {DEPENDENT_COLUMNS}
                 FROM undo_records r
                 JOIN undo_dependents d ON d.repo_id = r.repo_id AND d.undo_id = r.id
                 WHERE r.repo_id = ?1 AND r.status = 'committed' AND d.closed_at IS NULL{filter}
                 ORDER BY r.created_at DESC, r.id DESC, d.change_id"
            ))?;
            let rows = match only {
                None | Some([]) => statement
                    .query_map(params![repo], |row| {
                        Ok((
                            record_from_row(row)?,
                            dependent_from_row(row, RECORD_FIELDS)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?,
                Some(changes) => {
                    let json = serde_json::to_string(changes).unwrap_or_default();
                    statement
                        .query_map(params![repo, json], |row| {
                            Ok((
                                record_from_row(row)?,
                                dependent_from_row(row, RECORD_FIELDS)?,
                            ))
                        })?
                        .collect::<Result<Vec<_>, _>>()?
                }
            };
            Ok(rows)
        })
    }

    /// The changes of `repo` with an open dependent row: the carry follower
    /// leaves them to their owners (R3.26).
    pub fn open_undone_changes(&self, repo: RepoId) -> Result<HashSet<String>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT DISTINCT change_id FROM undo_dependents
                 WHERE repo_id = ?1 AND closed_at IS NULL",
            )?;
            statement
                .query_map([repo], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })
    }

    /// The record `id`, pending or committed.
    pub fn undo_record(&self, repo: RepoId, id: &str) -> Result<Option<UndoRecordRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM undo_records r
                     WHERE r.repo_id = ?1 AND r.id = ?2"
                ),
                params![repo, id],
                record_from_row,
            )
            .optional()
        })
    }

    /// The record of `repo`'s undo operation `operation_id`, if it made one.
    pub fn undo_of_operation(
        &self,
        repo: RepoId,
        operation_id: &str,
    ) -> Result<Option<UndoRecordRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM undo_records r
                     WHERE r.repo_id = ?1 AND r.operation_id = ?2"
                ),
                params![repo, operation_id],
                record_from_row,
            )
            .optional()
        })
    }

    /// Closes `change`'s open dependent row written by `undo_id`, with
    /// `reason`: the assignment follower and GC close one row.
    pub fn close_undone(
        &self,
        repo: RepoId,
        undo_id: &str,
        change: &str,
        reason: &str,
        at: Timestamp,
    ) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE undo_dependents SET closed_at = ?4, close_reason = ?5
                 WHERE repo_id = ?1 AND undo_id = ?2 AND change_id = ?3 AND closed_at IS NULL",
                params![repo, undo_id, change, at.0, reason],
            )
        })
    }

    /// Closes the open dependent rows of the record of `repo`'s operation
    /// `operation_id`, with `reason`.
    pub fn close_undone_of_operation(
        &self,
        repo: RepoId,
        operation_id: &str,
        reason: &str,
        at: Timestamp,
    ) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE undo_dependents SET closed_at = ?3, close_reason = ?4
                 WHERE repo_id = ?1 AND closed_at IS NULL
                   AND undo_id IN (SELECT id FROM undo_records
                                   WHERE repo_id = ?1 AND operation_id = ?2)",
                params![repo, operation_id, at.0, reason],
            )
        })
    }

    /// Maps the operation ids of `repo`'s records through GC's rewrite (old
    /// id to new); an undo operation it dropped marks its record collected.
    /// Returns how many records were mapped and how many marked.
    pub fn map_undo_operations(
        &self,
        repo: RepoId,
        rewritten: &HashMap<String, String>,
    ) -> Result<(usize, usize), DbError> {
        self.in_transaction(|tx| {
            let rows: Vec<(String, Option<String>, String)> = {
                let mut statement = tx.prepare(
                    "SELECT id, operation_id, undone_operation_id FROM undo_records
                     WHERE repo_id = ?1 AND status = 'committed' AND operation_collected = 0",
                )?;
                statement
                    .query_map([repo], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<Result<_, _>>()?
            };
            let (mut mapped, mut collected) = (0, 0);
            for (id, operation, undone) in rows {
                if let Some(new) = rewritten.get(&undone) {
                    tx.execute(
                        "UPDATE undo_records SET undone_operation_id = ?3
                         WHERE repo_id = ?1 AND id = ?2",
                        params![repo, id, new],
                    )?;
                }
                if let Some(operation) = operation {
                    if let Some(new) = rewritten.get(&operation) {
                        tx.execute(
                            "UPDATE undo_records SET operation_id = ?3
                             WHERE repo_id = ?1 AND id = ?2",
                            params![repo, id, new],
                        )?;
                        mapped += 1;
                    } else {
                        tx.execute(
                            "UPDATE undo_records SET operation_collected = 1
                             WHERE repo_id = ?1 AND id = ?2",
                            params![repo, id],
                        )?;
                        collected += 1;
                    }
                }
            }
            Ok((mapped, collected))
        })
    }

    /// Deletes `repo`'s dependent rows closed before `before`, and its
    /// records written before it with no dependent row left. Returns how
    /// many rows and records went.
    pub fn gc_undo(&self, repo: RepoId, before: Timestamp) -> Result<(u64, u64), DbError> {
        self.in_transaction(|tx| {
            let rows = tx.execute(
                "DELETE FROM undo_dependents
                 WHERE repo_id = ?1 AND closed_at IS NOT NULL AND closed_at < ?2",
                params![repo, before.0],
            )?;
            let records = tx.execute(
                "DELETE FROM undo_records
                 WHERE repo_id = ?1 AND status = 'committed' AND created_at < ?2
                   AND NOT EXISTS (SELECT 1 FROM undo_dependents d
                                   WHERE d.repo_id = undo_records.repo_id
                                     AND d.undo_id = undo_records.id)",
                params![repo, before.0],
            )?;
            Ok((
                u64::try_from(rows).unwrap_or(0),
                u64::try_from(records).unwrap_or(0),
            ))
        })
    }

    /// How many records and dependent rows `repo` has, for tests and GC's
    /// report.
    pub fn undo_counts(&self, repo: RepoId) -> Result<(u64, u64), DbError> {
        self.with(|conn| {
            let records: i64 = conn.query_row(
                "SELECT count(*) FROM undo_records WHERE repo_id = ?1",
                [repo],
                |row| row.get(0),
            )?;
            let dependents: i64 = conn.query_row(
                "SELECT count(*) FROM undo_dependents WHERE repo_id = ?1",
                [repo],
                |row| row.get(0),
            )?;
            Ok((
                u64::try_from(records).unwrap_or(0),
                u64::try_from(dependents).unwrap_or(0),
            ))
        })
    }
}

/// Closes `change`'s open dependent rows with `reason` and `transition`, in
/// `tx`: the transition that clears the mark commits with it (R3.26).
pub(super) fn close_undone_for_change_in(
    tx: &Transaction<'_>,
    repo: RepoId,
    change: &str,
    reason: &str,
    transition: &str,
    at: Timestamp,
) -> Result<usize, DbError> {
    Ok(tx.execute(
        "UPDATE undo_dependents
         SET closed_at = ?3, close_reason = ?4, close_transition_id = ?5
         WHERE repo_id = ?1 AND change_id = ?2 AND closed_at IS NULL",
        params![repo, change, at.0, reason, transition],
    )?)
}
