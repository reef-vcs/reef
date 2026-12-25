//! Queries on `landing_requests` (R4.01 PR 1, ADR 0127 decision 14): one row
//! per (caller, request id), kept 24 hours, recording the landing a
//! `LandChange` call returned. A row older than 24 hours is replaced by the
//! next call with that key.

use rusqlite::{OptionalExtension as _, Row, Transaction, params};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

/// How long a `landing_requests` row is kept: 24 hours, in milliseconds.
pub const LANDING_REQUEST_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// A row of `landing_requests`: the caller and request id, the request as
/// given, and the landing it returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandingRequestRow {
    /// The caller: empty on the socket, the token id through the remote
    /// listener, `web:<session id>` through the web listener.
    pub caller: String,
    /// The client-chosen request id.
    pub request_id: String,
    /// The resolved repository id.
    pub repo_id: RepoId,
    /// The request's `workspace` as given; empty for none.
    pub workspace: String,
    /// The request's `revision` as given.
    pub revision: String,
    /// The commit `revision` resolved to.
    pub commit_id: String,
    /// The id of the landing the call returned.
    pub landing_id: String,
    /// When the row was written, in unix milliseconds.
    pub created_at: Timestamp,
}

/// One row from `SELECT request_caller, request_id, repo_id, workspace,
/// revision, commit_id, landing_id, created_at FROM landing_requests`.
fn request_from_row(row: &Row<'_>) -> rusqlite::Result<LandingRequestRow> {
    Ok(LandingRequestRow {
        caller: row.get(0)?,
        request_id: row.get(1)?,
        repo_id: row.get(2)?,
        workspace: row.get(3)?,
        revision: row.get(4)?,
        commit_id: row.get(5)?,
        landing_id: row.get(6)?,
        created_at: Timestamp(row.get(7)?),
    })
}

/// Records `row` in `tx`: removes the same key's row if it is more than 24
/// hours older than `row`, then inserts `row`. A fresh row for the same key is an
/// invariant violation and fails the insert.
pub(crate) fn record_landing_request_in(
    tx: &Transaction<'_>,
    row: &LandingRequestRow,
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM landing_requests
         WHERE request_caller = ?1 AND request_id = ?2 AND created_at < ?3",
        params![
            row.caller,
            row.request_id,
            row.created_at.0.saturating_sub(LANDING_REQUEST_TTL_MS)
        ],
    )?;
    tx.execute(
        "INSERT INTO landing_requests(request_caller, request_id, repo_id, workspace, revision,
           commit_id, landing_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            row.caller,
            row.request_id,
            row.repo_id,
            row.workspace,
            row.revision,
            row.commit_id,
            row.landing_id,
            row.created_at
        ],
    )?;
    Ok(())
}

impl Db {
    /// The row for `(caller, request_id)`, fresh or stale; the caller
    /// compares `created_at` with the 24-hour window.
    pub fn landing_request(
        &self,
        caller: &str,
        request_id: &str,
    ) -> Result<Option<LandingRequestRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                "SELECT request_caller, request_id, repo_id, workspace, revision, commit_id,
                   landing_id, created_at
                 FROM landing_requests WHERE request_caller = ?1 AND request_id = ?2",
                params![caller, request_id],
                request_from_row,
            )
            .optional()
        })
    }

    /// Records `row` in its own transaction, replacing the same key's row
    /// when that one is older than 24 hours.
    pub fn record_landing_request(&self, row: &LandingRequestRow) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            record_landing_request_in(tx, row)?;
            Ok(())
        })
    }
}
