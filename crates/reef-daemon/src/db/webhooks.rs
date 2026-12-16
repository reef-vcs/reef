//! Queries on `webhook_deliveries` (R3.46, ADR 0120): one push of a
//! pending instruction to the runner its `[[webhooks]]` entry names. The
//! row is the only delivery state: an attempt is recorded before it is
//! sent, and a restart finds the same row waiting at its recorded time. Rows
//! are kept with their instruction and deleted with their repository.

use std::collections::HashMap;

use rusqlite::types::Value;
use rusqlite::{OptionalExtension as _, Row, params, params_from_iter};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

const COLUMNS: &str = "id, repo_id, comment_id, endpoint, state, attempts, next_attempt_at, \
                       created_at, last_attempt_at, last_status, last_error, sent_at";

/// One instruction's push to a runner, as `webhook_deliveries` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookDeliveryRow {
    /// `msg_` and 32 hex digits, the `webhook-id` header.
    pub id: String,
    /// The repository.
    pub repo_id: RepoId,
    /// The instruction.
    pub comment_id: String,
    /// The `[[webhooks]]` entry's name.
    pub endpoint: String,
    /// `waiting`, `sent`, `gave_up` or `skipped`.
    pub state: String,
    /// Attempts made so far.
    pub attempts: u32,
    /// When the next attempt runs; `None` once final.
    pub next_attempt_at: Option<Timestamp>,
    /// When the row was written.
    pub created_at: Timestamp,
    /// When the last attempt was recorded.
    pub last_attempt_at: Option<Timestamp>,
    /// The last answer's HTTP status; `None` for none.
    pub last_status: Option<u16>,
    /// The daemon's words for the last failure.
    pub last_error: Option<String>,
    /// When the runner answered 2xx.
    pub sent_at: Option<Timestamp>,
}

/// What one attempt gave, as the row records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The runner answered 2xx.
    Sent {
        /// Its HTTP status.
        status: u16,
    },
    /// The next attempt waits until `next`.
    Retry {
        /// The answer's status; `None` for no answer.
        status: Option<u16>,
        /// Why it failed.
        error: Option<String>,
        /// When the next attempt runs.
        next: Timestamp,
    },
    /// No more attempts.
    GaveUp {
        /// The last answer's status; `None` for none.
        status: Option<u16>,
        /// Why it stopped.
        error: String,
    },
    /// The instruction left `pending` before a 2xx.
    Skipped {
        /// Why, such as `taken (channel hook)`.
        why: String,
    },
}

/// One endpoint's deliveries as the daemon status reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointSummary {
    /// The `[[webhooks]]` entry's name.
    pub endpoint: String,
    /// Deliveries waiting for an attempt.
    pub waiting: u32,
    /// The latest attempt's HTTP status.
    pub last_status: Option<u16>,
    /// The latest attempt's error.
    pub last_error: Option<String>,
    /// When the latest attempt ran.
    pub last_attempt_at: Option<Timestamp>,
}

fn row_of(row: &Row<'_>) -> rusqlite::Result<WebhookDeliveryRow> {
    Ok(WebhookDeliveryRow {
        id: row.get(0)?,
        repo_id: row.get(1)?,
        comment_id: row.get(2)?,
        endpoint: row.get(3)?,
        state: row.get(4)?,
        attempts: row
            .get::<_, i64>(5)
            .ok()
            .and_then(|attempts| u32::try_from(attempts).ok())
            .unwrap_or(0),
        next_attempt_at: row.get::<_, Option<i64>>(6)?.map(Timestamp),
        created_at: Timestamp(row.get(7)?),
        last_attempt_at: row.get::<_, Option<i64>>(8)?.map(Timestamp),
        last_status: row
            .get::<_, Option<i64>>(9)?
            .and_then(|status| u16::try_from(status).ok()),
        last_error: row.get(10)?,
        sent_at: row.get::<_, Option<i64>>(11)?.map(Timestamp),
    })
}

impl Db {
    /// Inserts a waiting delivery for an instruction, `INSERT OR IGNORE`:
    /// `None` when the instruction has a delivery already.
    pub fn insert_webhook_delivery(
        &self,
        repo: RepoId,
        comment_id: &str,
        endpoint: &str,
        id: &str,
        first_at: Timestamp,
        now: Timestamp,
    ) -> Result<Option<WebhookDeliveryRow>, DbError> {
        self.with(|conn| {
            let changed = conn.execute(
                "INSERT OR IGNORE INTO webhook_deliveries(
                     id, repo_id, comment_id, endpoint, state, attempts,
                     next_attempt_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'waiting', 0, ?5, ?6)",
                params![id, repo, comment_id, endpoint, first_at, now],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM webhook_deliveries WHERE id = ?1"),
                [id],
                row_of,
            )
            .optional()
        })
    }

    /// `waiting` rows with `next_attempt_at <= now`, oldest `created_at`
    /// first.
    pub fn due_webhook_deliveries(
        &self,
        now: Timestamp,
        limit: usize,
    ) -> Result<Vec<WebhookDeliveryRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM webhook_deliveries
                 WHERE state = 'waiting' AND next_attempt_at <= ?1
                 ORDER BY created_at, id LIMIT ?2"
            ))?;
            statement
                .query_map(
                    params![now, i64::try_from(limit).unwrap_or(i64::MAX)],
                    row_of,
                )?
                .collect()
        })
    }

    /// When the next waiting attempt is due; `None` when none waits.
    pub fn next_webhook_attempt_at(&self) -> Result<Option<Timestamp>, DbError> {
        self.with(|conn| {
            conn.query_row(
                "SELECT MIN(next_attempt_at) FROM webhook_deliveries WHERE state = 'waiting'",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map(|at| at.flatten().map(Timestamp))
        })
    }

    /// Records one attempt before it is sent, only while the row is
    /// `waiting` and due at `now`: attempts + 1, `last_attempt_at = now`,
    /// `next_attempt_at = retry_at`. Returns the new count, or `None` when
    /// the row left `waiting` or another sender already moved it past `now`.
    pub fn start_webhook_attempt(
        &self,
        id: &str,
        now: Timestamp,
        retry_at: Timestamp,
    ) -> Result<Option<u32>, DbError> {
        self.with(|conn| {
            conn.query_row(
                "UPDATE webhook_deliveries
                 SET attempts = attempts + 1, last_attempt_at = ?2, next_attempt_at = ?3
                 WHERE id = ?1 AND state = 'waiting'
                   AND next_attempt_at IS NOT NULL AND next_attempt_at <= ?2
                 RETURNING attempts",
                params![id, now, retry_at],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(|attempts| attempts.and_then(|attempts| u32::try_from(attempts).ok()))
        })
    }

    /// Distinct endpoints with at least one `waiting` row.
    pub fn waiting_webhook_endpoints(&self) -> Result<Vec<String>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT DISTINCT endpoint FROM webhook_deliveries WHERE state = 'waiting'",
            )?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect()
        })
    }

    /// Marks every `waiting` row for `endpoint` `gave_up` with `error`,
    /// keeping its `last_status`.
    pub fn give_up_webhook_deliveries(
        &self,
        endpoint: &str,
        error: &str,
    ) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE webhook_deliveries
                 SET state = 'gave_up', next_attempt_at = NULL, last_error = ?2
                 WHERE endpoint = ?1 AND state = 'waiting'",
                params![endpoint, error],
            )
        })
    }

    /// Writes the outcome, only while the row is `waiting`.
    pub fn finish_webhook_attempt(
        &self,
        id: &str,
        outcome: &AttemptOutcome,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.with(|conn| {
            let _changed = match outcome {
                AttemptOutcome::Sent { status } => conn.execute(
                    "UPDATE webhook_deliveries
                     SET state = 'sent', next_attempt_at = NULL, last_status = ?2,
                         last_error = NULL, sent_at = ?3
                     WHERE id = ?1 AND state = 'waiting'",
                    params![id, i64::from(*status), now],
                )?,
                AttemptOutcome::Retry {
                    status,
                    error,
                    next,
                } => conn.execute(
                    "UPDATE webhook_deliveries
                     SET next_attempt_at = ?4, last_status = ?2, last_error = ?3
                     WHERE id = ?1 AND state = 'waiting'",
                    params![id, status.map(i64::from), error, next],
                )?,
                AttemptOutcome::GaveUp { status, error } => conn.execute(
                    "UPDATE webhook_deliveries
                     SET state = 'gave_up', next_attempt_at = NULL, last_status = ?2,
                         last_error = ?3
                     WHERE id = ?1 AND state = 'waiting'",
                    params![id, status.map(i64::from), error],
                )?,
                AttemptOutcome::Skipped { why } => conn.execute(
                    "UPDATE webhook_deliveries
                     SET state = 'skipped', next_attempt_at = NULL, last_error = ?2
                     WHERE id = ?1 AND state = 'waiting'",
                    params![id, why],
                )?,
            };
            Ok(())
        })
    }

    /// A `waiting` row becomes `skipped`; true when one did.
    pub fn skip_webhook_delivery(
        &self,
        repo: RepoId,
        comment_id: &str,
        why: &str,
    ) -> Result<bool, DbError> {
        self.with(|conn| {
            let changed = conn.execute(
                "UPDATE webhook_deliveries
                 SET state = 'skipped', next_attempt_at = NULL, last_error = ?3
                 WHERE repo_id = ?1 AND comment_id = ?2 AND state = 'waiting'",
                params![repo, comment_id, why],
            )?;
            Ok(changed > 0)
        })
    }

    /// One query for a page of comments.
    pub fn webhook_deliveries_for(
        &self,
        repo: RepoId,
        comment_ids: &[&str],
    ) -> Result<HashMap<String, WebhookDeliveryRow>, DbError> {
        if comment_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let marks = vec!["?"; comment_ids.len()].join(", ");
        let mut values = vec![Value::Text(repo.to_string())];
        values.extend(comment_ids.iter().map(|id| Value::Text((*id).to_owned())));
        let sql = format!(
            "SELECT {COLUMNS} FROM webhook_deliveries
             WHERE repo_id = ? AND comment_id IN ({marks})"
        );
        self.with(|conn| {
            let mut statement = conn.prepare(&sql)?;
            let mut rows = HashMap::new();
            for row in statement.query_map(params_from_iter(values), row_of)? {
                let row = row?;
                rows.insert(row.comment_id.clone(), row);
            }
            Ok(rows)
        })
    }

    /// Each endpoint's waiting count and latest attempt, by name.
    pub fn webhook_endpoint_summaries(&self) -> Result<Vec<EndpointSummary>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT e.endpoint,
                        (SELECT count(*) FROM webhook_deliveries d
                         WHERE d.endpoint = e.endpoint AND d.state = 'waiting'),
                        (SELECT d.last_status FROM webhook_deliveries d
                         WHERE d.endpoint = e.endpoint AND d.last_attempt_at IS NOT NULL
                         ORDER BY d.last_attempt_at DESC, d.id DESC LIMIT 1),
                        (SELECT d.last_error FROM webhook_deliveries d
                         WHERE d.endpoint = e.endpoint AND d.last_attempt_at IS NOT NULL
                         ORDER BY d.last_attempt_at DESC, d.id DESC LIMIT 1),
                        (SELECT d.last_attempt_at FROM webhook_deliveries d
                         WHERE d.endpoint = e.endpoint AND d.last_attempt_at IS NOT NULL
                         ORDER BY d.last_attempt_at DESC, d.id DESC LIMIT 1)
                 FROM (SELECT DISTINCT endpoint FROM webhook_deliveries) e
                 ORDER BY e.endpoint",
            )?;
            statement
                .query_map([], |row| {
                    Ok(EndpointSummary {
                        endpoint: row.get(0)?,
                        waiting: row
                            .get::<_, i64>(1)
                            .ok()
                            .and_then(|waiting| u32::try_from(waiting).ok())
                            .unwrap_or(0),
                        last_status: row
                            .get::<_, Option<i64>>(2)?
                            .and_then(|status| u16::try_from(status).ok()),
                        last_error: row.get(3)?,
                        last_attempt_at: row.get::<_, Option<i64>>(4)?.map(Timestamp),
                    })
                })?
                .collect()
        })
    }

    /// Committed `pending` instructions with no delivery, `confirmed_at >=
    /// since`, at most `limit`.
    pub fn pending_instructions_without_delivery(
        &self,
        since: Timestamp,
        limit: usize,
    ) -> Result<Vec<(RepoId, String)>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT c.repo_id, c.id FROM comments c
                 WHERE c.status = 'committed' AND c.kind = 'instruction'
                   AND c.state = 'pending' AND c.confirmed_at IS NOT NULL
                   AND c.confirmed_at >= ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM webhook_deliveries w
                     WHERE w.repo_id = c.repo_id AND w.comment_id = c.id)
                 ORDER BY c.confirmed_at, c.id LIMIT ?2",
            )?;
            statement
                .query_map(
                    params![since, i64::try_from(limit).unwrap_or(i64::MAX)],
                    |row| Ok((row.get::<_, RepoId>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect()
        })
    }
}

#[cfg(any(test, feature = "testing"))]
impl Db {
    /// Sets every waiting row due now, for a test that drives retries
    /// without sleeping out the schedule.
    pub(crate) fn make_webhook_deliveries_due(&self) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE webhook_deliveries SET next_attempt_at = 0 WHERE state = 'waiting'",
                [],
            )
        })
    }

    /// Every delivery row, oldest first, for a test.
    pub(crate) fn all_webhook_deliveries(&self) -> Result<Vec<WebhookDeliveryRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM webhook_deliveries ORDER BY created_at, id"
            ))?;
            statement.query_map([], row_of)?.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::tests::repo;

    fn id(n: u8) -> String {
        format!("msg_{n:032x}")
    }

    fn repo_id() -> RepoId {
        "aaaa000000000001".parse().unwrap()
    }

    #[test]
    fn one_delivery_per_instruction() {
        let db = Db::open_in_memory().unwrap();
        let repo = repo_id();
        let first = db
            .insert_webhook_delivery(
                repo,
                "cmt_0000000000000001",
                "runner",
                &id(1),
                Timestamp(10),
                Timestamp(10),
            )
            .unwrap()
            .expect("the first insert writes a row");
        assert_eq!(first.state, "waiting");
        assert_eq!(first.attempts, 0);
        assert_eq!(first.next_attempt_at, Some(Timestamp(10)));
        let second = db
            .insert_webhook_delivery(
                repo,
                "cmt_0000000000000001",
                "runner",
                &id(2),
                Timestamp(20),
                Timestamp(20),
            )
            .unwrap();
        assert_eq!(second, None);
    }

    #[test]
    fn due_rows_come_oldest_first() {
        let db = Db::open_in_memory().unwrap();
        let repo = repo_id();
        db.insert_webhook_delivery(
            repo,
            "cmt_0000000000000002",
            "runner",
            &id(2),
            Timestamp(20),
            Timestamp(20),
        )
        .unwrap();
        db.insert_webhook_delivery(
            repo,
            "cmt_0000000000000001",
            "runner",
            &id(1),
            Timestamp(10),
            Timestamp(10),
        )
        .unwrap();
        db.insert_webhook_delivery(
            repo,
            "cmt_0000000000000003",
            "runner",
            &id(3),
            Timestamp(100),
            Timestamp(100),
        )
        .unwrap();
        let due: Vec<String> = db
            .due_webhook_deliveries(Timestamp(50), 10)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(due, [id(1), id(2)]);
        let limited: Vec<String> = db
            .due_webhook_deliveries(Timestamp(50), 1)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(limited, [id(1)]);
        assert_eq!(
            db.next_webhook_attempt_at().unwrap(),
            Some(Timestamp(10)),
            "the earliest waiting row"
        );
    }

    #[test]
    fn an_attempt_is_recorded_before_it_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reef.sqlite3");
        let db = Db::open(&path).unwrap();
        let repo = repo_id();
        db.insert_webhook_delivery(
            repo,
            "cmt_0000000000000001",
            "runner",
            &id(1),
            Timestamp(10),
            Timestamp(10),
        )
        .unwrap();
        let attempts = db
            .start_webhook_attempt(&id(1), Timestamp(11), Timestamp(12))
            .unwrap();
        assert_eq!(attempts, Some(1));
        assert_eq!(
            db.start_webhook_attempt(&id(1), Timestamp(11), Timestamp(13))
                .unwrap(),
            None,
            "another sender cannot claim a row waiting for its retry"
        );
        let row = db
            .webhook_deliveries_for(repo, &["cmt_0000000000000001"])
            .unwrap()
            .remove("cmt_0000000000000001")
            .unwrap();
        assert_eq!(row.attempts, 1);
        assert_eq!(row.last_attempt_at, Some(Timestamp(11)));
        assert_eq!(row.next_attempt_at, Some(Timestamp(12)));
        assert_eq!(row.state, "waiting");
        drop(db);
        // The retry time is in the row: a reopened database finds it due
        // when it is due, not before.
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.due_webhook_deliveries(Timestamp(11), 10).unwrap().len(),
            0
        );
        let due = db.due_webhook_deliveries(Timestamp(12), 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id(1));
        db.finish_webhook_attempt(&id(1), &AttemptOutcome::Sent { status: 204 }, Timestamp(13))
            .unwrap();
        assert_eq!(
            db.start_webhook_attempt(&id(1), Timestamp(14), Timestamp(15))
                .unwrap(),
            None,
            "a sent row takes no attempt"
        );
    }

    #[test]
    fn only_waiting_rows_move() {
        let db = Db::open_in_memory().unwrap();
        let repo = repo_id();
        for (n, terminal) in [
            (1_u8, AttemptOutcome::Sent { status: 200 }),
            (
                2,
                AttemptOutcome::GaveUp {
                    status: Some(500),
                    error: "no 2xx after 7 attempts".to_owned(),
                },
            ),
            (
                3,
                AttemptOutcome::Skipped {
                    why: "taken (channel hook)".to_owned(),
                },
            ),
        ] {
            let comment = format!("cmt_{n:016}");
            db.insert_webhook_delivery(
                repo,
                &comment,
                "runner",
                &id(n),
                Timestamp(10),
                Timestamp(10),
            )
            .unwrap();
            db.finish_webhook_attempt(&id(n), &terminal, Timestamp(20))
                .unwrap();
            let before = db
                .webhook_deliveries_for(repo, &[comment.as_str()])
                .unwrap()
                .remove(&comment)
                .unwrap();
            db.finish_webhook_attempt(
                &id(n),
                &AttemptOutcome::Retry {
                    status: Some(503),
                    error: Some("later".to_owned()),
                    next: Timestamp(99),
                },
                Timestamp(30),
            )
            .unwrap();
            assert!(!db.skip_webhook_delivery(repo, &comment, "skipped").unwrap());
            let after = db
                .webhook_deliveries_for(repo, &[comment.as_str()])
                .unwrap()
                .remove(&comment)
                .unwrap();
            assert_eq!(after, before, "a terminal row never moves");
        }
    }

    #[test]
    fn a_forgotten_repository_keeps_no_deliveries() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        db.insert_webhook_delivery(
            record.id,
            "cmt_0000000000000001",
            "runner",
            &id(1),
            Timestamp(10),
            Timestamp(10),
        )
        .unwrap();
        db.delete_repository(record.id).unwrap();
        assert_eq!(
            db.webhook_deliveries_for(record.id, &["cmt_0000000000000001"])
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            db.due_webhook_deliveries(Timestamp(i64::MAX), 10)
                .unwrap()
                .len(),
            0
        );
    }
}
