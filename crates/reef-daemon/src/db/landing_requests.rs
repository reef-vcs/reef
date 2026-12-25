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

/// Records `row` in `tx`: removes any of the repository's rows older than 24
/// hours and the same key's stale row, then inserts `row`. A fresh row for
/// the same key is an invariant violation and fails the insert.
pub(crate) fn record_landing_request_in(
    tx: &Transaction<'_>,
    row: &LandingRequestRow,
) -> rusqlite::Result<()> {
    let cutoff = row.created_at.0.saturating_sub(LANDING_REQUEST_TTL_MS);
    tx.execute(
        "DELETE FROM landing_requests WHERE repo_id = ?1 AND created_at < ?2",
        params![row.repo_id, cutoff],
    )?;
    tx.execute(
        "DELETE FROM landing_requests
         WHERE request_caller = ?1 AND request_id = ?2 AND created_at < ?3",
        params![row.caller, row.request_id, cutoff],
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::tests::repo;

    fn row(
        repo_id: RepoId,
        request_id: &str,
        landing_id: &str,
        created_at: Timestamp,
    ) -> LandingRequestRow {
        LandingRequestRow {
            caller: String::new(),
            request_id: request_id.to_owned(),
            repo_id,
            workspace: String::new(),
            revision: "@".to_owned(),
            commit_id: "c".repeat(64),
            landing_id: landing_id.to_owned(),
            created_at,
        }
    }

    // R4.01 PR 1 review N1: the table keeps about one day of requests, so an
    // insert prunes that repository's rows older than 24 hours.
    #[test]
    fn an_old_landing_request_row_is_pruned_by_the_next_insert() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let now = Timestamp::now();
        let day_ms = 24 * 60 * 60 * 1000;
        db.record_landing_request(&row(
            record.id,
            "request-00000000old",
            "lnd_0000000000000001",
            Timestamp(now.0 - day_ms - 60_000),
        ))
        .unwrap();
        db.record_landing_request(&row(
            record.id,
            "request-0000000recent",
            "lnd_0000000000000002",
            Timestamp(now.0 - 60_000),
        ))
        .unwrap();
        db.record_landing_request(&row(
            record.id,
            "request-00000000new",
            "lnd_0000000000000003",
            now,
        ))
        .unwrap();
        assert_eq!(
            db.landing_request("", "request-00000000old").unwrap(),
            None,
            "a row older than 24 hours is gone after the next insert"
        );
        assert!(
            db.landing_request("", "request-0000000recent")
                .unwrap()
                .is_some()
        );
        assert!(
            db.landing_request("", "request-00000000new")
                .unwrap()
                .is_some()
        );
    }

    // R4.01 PR 1: a row exactly 24 hours old is still kept; the next insert
    // past the cutoff replaces it by key.
    #[test]
    fn a_stale_row_with_the_same_key_is_replaced() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let now = Timestamp::now();
        let day_ms = 24 * 60 * 60 * 1000;
        db.record_landing_request(&row(
            record.id,
            "request-0000000001",
            "lnd_0000000000000001",
            Timestamp(now.0 - day_ms - 60_000),
        ))
        .unwrap();
        db.record_landing_request(&row(
            record.id,
            "request-0000000001",
            "lnd_0000000000000002",
            now,
        ))
        .unwrap();
        let stored = db
            .landing_request("", "request-0000000001")
            .unwrap()
            .unwrap();
        assert_eq!(stored.landing_id, "lnd_0000000000000002");
    }
}
