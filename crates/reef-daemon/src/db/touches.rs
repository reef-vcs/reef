//! Queries on `web_touches` (#478, ADR 0118): the one-use challenges the
//! daemon issues for a web undo or a revert. A start sweeps, applies the
//! caps and inserts in one transaction; a take is one `UPDATE` that needs the
//! row unspent and unexpired, so two takes of one challenge cannot both
//! match. Only the challenge's SHA-256 is stored, so a reader of the database
//! or a backup cannot send one.

use rusqlite::{OptionalExtension as _, Row, params};

use super::{Db, DbError};
use crate::identity::touches::{KEEP_EXPIRED, MAX_PENDING, MAX_PENDING_PER_STARTER, MAX_ROWS};
use crate::model::{RepoId, Timestamp};

const COLUMNS: &str = "digest, repo_id, starter, origin, rp_id, identity_id, approves, issued_at, \
                       expires_at, spent_at";

/// A challenge the daemon issued for a web undo or a revert (#478): the
/// page it was issued to, the person, what it approves, and its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TouchRow {
    /// SHA-256 of the challenge the start returned.
    pub digest: [u8; 32],
    /// The repository the write it approves is in.
    pub repo_id: RepoId,
    /// Who started it: `web:<session>`, or `device:<token id>`.
    pub starter: String,
    /// The page's exact origin.
    pub origin: String,
    /// The page's RP ID.
    pub rp_id: String,
    /// The person identity it was issued to.
    pub identity_id: String,
    /// What it approves, as JSON (`{"undo":{…}}`, `{"revert":{…}}`).
    pub approves: String,
    /// When it was issued.
    pub issued_at: Timestamp,
    /// When it stops being accepted.
    pub expires_at: Timestamp,
    /// When it was taken, if it was.
    pub spent_at: Option<Timestamp>,
}

/// What taking a challenge did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Took {
    /// The challenge was unspent and unexpired, and is now spent: the row as
    /// it is after.
    Taken(TouchRow),
    /// Another take spent it first.
    Spent,
    /// Its time ran out; it stays unspent.
    Expired,
    /// No row has it: never issued, or deleted by a sweep or a cap.
    Unknown,
}

fn row_of(row: &Row<'_>) -> rusqlite::Result<TouchRow> {
    let bytes: Vec<u8> = row.get(0)?;
    let digest = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Blob,
            "a touch digest is not 32 bytes".into(),
        )
    })?;
    Ok(TouchRow {
        digest,
        repo_id: row.get(1)?,
        starter: row.get(2)?,
        origin: row.get(3)?,
        rp_id: row.get(4)?,
        identity_id: row.get(5)?,
        approves: row.get(6)?,
        issued_at: row.get(7)?,
        expires_at: row.get(8)?,
        spent_at: row.get(9)?,
    })
}

/// The digests of the first `excess` rows of `sql`, in its order; none when
/// `excess` is zero or less.
fn oldest(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
    excess: i64,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<Vec<u8>>> {
    if excess <= 0 {
        return Ok(Vec::new());
    }
    let mut statement = tx.prepare(&format!("{sql} LIMIT {excess}"))?;
    let rows = statement.query_map(params, |row| row.get::<_, Vec<u8>>(0))?;
    rows.collect()
}

/// How many rows `sql` counts, with `params`.
fn count_of(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<i64> {
    tx.query_row(sql, params, |row| row.get(0))
}

/// The time a row must have expired before to be swept.
fn swept_after(now: Timestamp) -> Timestamp {
    let keep = i64::try_from(KEEP_EXPIRED.as_millis()).unwrap_or(i64::MAX);
    Timestamp(now.0.saturating_sub(keep))
}

impl Db {
    /// Records the challenge `row` and makes room for it, in one transaction:
    /// the sweep, then each cap, then the insert. A start never fails on a
    /// cap; it deletes the oldest row, and a touch over a deleted challenge
    /// reads [`Took::Unknown`] (S-414).
    pub fn start_touch(&self, row: &TouchRow, now: Timestamp) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            tx.execute(
                "DELETE FROM web_touches WHERE expires_at < ?1",
                [swept_after(now)],
            )?;
            let pending = "spent_at IS NULL AND expires_at > ?1";
            // The starter's oldest pending rows, until `MAX_PENDING_PER_STARTER - 1` remain.
            let starters = count_of(
                tx,
                &format!("SELECT count(*) FROM web_touches WHERE starter = ?2 AND {pending}"),
                &[&now, &row.starter],
            )?;
            let keep = i64::try_from(MAX_PENDING_PER_STARTER - 1).unwrap_or(0);
            for digest in oldest(
                tx,
                &format!(
                    "SELECT digest FROM web_touches WHERE starter = ?2 AND {pending}
                     ORDER BY issued_at"
                ),
                starters - keep,
                &[&now, &row.starter],
            )? {
                tx.execute("DELETE FROM web_touches WHERE digest = ?1", [digest])?;
            }
            // The oldest pending rows in all, until `MAX_PENDING - 1` remain.
            let pending_rows = count_of(
                tx,
                &format!("SELECT count(*) FROM web_touches WHERE {pending}"),
                &[&now],
            )?;
            let keep = i64::try_from(MAX_PENDING - 1).unwrap_or(0);
            for digest in oldest(
                tx,
                &format!("SELECT digest FROM web_touches WHERE {pending} ORDER BY issued_at"),
                pending_rows - keep,
                &[&now],
            )? {
                tx.execute("DELETE FROM web_touches WHERE digest = ?1", [digest])?;
            }
            // The oldest rows in all, a spent or expired one first, until
            // `MAX_ROWS - 1` remain.
            let rows = count_of(tx, "SELECT count(*) FROM web_touches", &[])?;
            let keep = i64::try_from(MAX_ROWS - 1).unwrap_or(0);
            for digest in oldest(
                tx,
                "SELECT digest FROM web_touches
                 ORDER BY (spent_at IS NULL AND expires_at > ?1), issued_at",
                rows - keep,
                &[&now],
            )? {
                tx.execute("DELETE FROM web_touches WHERE digest = ?1", [digest])?;
            }
            tx.execute(
                &format!(
                    "INSERT INTO web_touches({COLUMNS})
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
                ),
                params![
                    row.digest.as_slice(),
                    row.repo_id,
                    row.starter,
                    row.origin,
                    row.rp_id,
                    row.identity_id,
                    row.approves,
                    row.issued_at,
                    row.expires_at,
                    row.spent_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Takes the challenge `digest` at `now`: the one `UPDATE` that needs it
    /// unspent and unexpired decides single use, so two concurrent takes
    /// cannot both match. When it matches nothing, one read says why.
    pub fn take_touch(&self, digest: &[u8; 32], now: Timestamp) -> Result<Took, DbError> {
        self.in_transaction(|tx| {
            let taken = tx
                .query_row(
                    &format!(
                        "UPDATE web_touches SET spent_at = ?2
                         WHERE digest = ?1 AND spent_at IS NULL AND expires_at > ?2
                         RETURNING {COLUMNS}"
                    ),
                    params![digest.as_slice(), now],
                    row_of,
                )
                .optional()?;
            if let Some(row) = taken {
                return Ok(Took::Taken(row));
            }
            let why = tx
                .query_row(
                    "SELECT spent_at, expires_at FROM web_touches WHERE digest = ?1",
                    [digest.as_slice()],
                    |row| {
                        Ok((
                            row.get::<_, Option<Timestamp>>(0)?,
                            row.get::<_, Timestamp>(1)?,
                        ))
                    },
                )
                .optional()?;
            Ok(match why {
                Some((Some(_), _)) => Took::Spent,
                Some((None, expires)) if expires <= now => Took::Expired,
                // No row, or one unspent and unexpired that the update
                // above would have matched: nothing issued it for this try.
                None | Some((None, _)) => Took::Unknown,
            })
        })
    }

    /// Deletes every row `KEEP_EXPIRED` past its expiry, and returns how
    /// many went; the daemon runs it once at start, and every start does it
    /// in [`Db::start_touch`].
    pub fn sweep_touches(&self, now: Timestamp) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM web_touches WHERE expires_at < ?1",
                [swept_after(now)],
            )
        })
    }

    /// Every touch row, oldest first, spent and expired included; for the
    /// tests of a challenge's life across a restart (#478).
    #[cfg(any(test, feature = "testing"))]
    pub fn touches(&self) -> Result<Vec<TouchRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM web_touches ORDER BY issued_at"
            ))?;
            let rows = statement.query_map([], row_of)?;
            rows.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::db::repositories::tests::repo;

    const REPO: &str = "aaaa000000000001";
    const MINUTE: i64 = 60_000;

    /// A touch row with `byte` for its digest, for `starter` and the
    /// repository `REPO`.
    fn row(byte: u8, starter: &str, now: Timestamp) -> TouchRow {
        TouchRow {
            digest: [byte; 32],
            repo_id: REPO.parse().unwrap(),
            starter: starter.to_owned(),
            origin: "http://aaaa.reef.localhost:1".to_owned(),
            rp_id: "reef.localhost".to_owned(),
            identity_id: "idn_1".to_owned(),
            approves: "{\"undo\":{}}".to_owned(),
            issued_at: now,
            expires_at: Timestamp(now.0 + 2 * MINUTE),
            spent_at: None,
        }
    }

    /// A touch row of the `n`th challenge, for `starter`.
    fn nth(n: u64, starter: &str, now: Timestamp) -> TouchRow {
        let mut row = row(0, starter, now);
        row.digest[..8].copy_from_slice(&n.to_be_bytes());
        row
    }

    /// A database file and its handle.
    fn database() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("reef.sqlite3")).unwrap();
        (dir, db)
    }

    #[test]
    fn a_challenge_issued_before_a_reopen_is_taken_once_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reef.sqlite3");
        let now = Timestamp::now();
        let row = nth(1, "web:a", now);
        {
            let db = Db::open(&path).unwrap();
            db.start_touch(&row, now).unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert!(matches!(
            db.take_touch(&row.digest, now).unwrap(),
            Took::Taken(taken) if taken.spent_at == Some(Timestamp(taken.spent_at.unwrap().0))
        ));
        assert_eq!(
            db.take_touch(&row.digest, now).unwrap(),
            Took::Spent,
            "a challenge is good once, across a reopen"
        );
    }

    #[test]
    fn a_spent_challenge_stays_spent_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reef.sqlite3");
        let now = Timestamp::now();
        let row = nth(2, "web:a", now);
        {
            let db = Db::open(&path).unwrap();
            db.start_touch(&row, now).unwrap();
            assert!(matches!(
                db.take_touch(&row.digest, now).unwrap(),
                Took::Taken(_)
            ));
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.take_touch(&row.digest, now).unwrap(), Took::Spent);
    }

    #[test]
    fn an_expired_challenge_is_refused() {
        let (_dir, db) = database();
        let now = Timestamp::now();
        let row = TouchRow {
            expires_at: now,
            ..nth(3, "web:a", now)
        };
        db.start_touch(&row, now).unwrap();
        assert_eq!(db.take_touch(&row.digest, now).unwrap(), Took::Expired);
        let rows = db.touches().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spent_at, None, "an expired try spends nothing");
    }

    #[test]
    fn an_unknown_challenge_is_refused() {
        let (_dir, db) = database();
        let now = Timestamp::now();
        assert_eq!(db.take_touch(&[9; 32], now).unwrap(), Took::Unknown);
    }

    #[test]
    fn two_takes_of_one_challenge_spend_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reef.sqlite3");
        let now = Timestamp::now();
        let row = nth(4, "web:a", now);
        let db = Db::open(&path).unwrap();
        db.start_touch(&row, now).unwrap();
        let second = Db::open(&path).unwrap();
        let (first, other) = (Arc::new(db), Arc::new(second));
        let digest = row.digest;
        let take = |db: Arc<Db>| {
            std::thread::spawn(
                move || match db.take_touch(&digest, Timestamp::now()).unwrap() {
                    Took::Taken(_) => 1,
                    Took::Spent => 0,
                    other => panic!("{other:?}"),
                },
            )
        };
        let (one, two) = (take(Arc::clone(&first)), take(Arc::clone(&other)));
        let taken = one.join().unwrap() + two.join().unwrap();
        assert_eq!(taken, 1, "one challenge, one take");
    }

    #[test]
    fn the_caps_bound_the_table() {
        let (_dir, db) = database();
        let now = Timestamp::now();

        // A ninth pending start deletes its starter's oldest, and only its.
        db.start_touch(&nth(10_000, "web:other", now), now).unwrap();
        for slot in 0..MAX_PENDING_PER_STARTER {
            let issued = Timestamp(now.0 + i64::try_from(slot).unwrap());
            db.start_touch(&nth(u64::try_from(slot).unwrap(), "web:a", issued), issued)
                .unwrap();
        }
        let ninth = Timestamp(now.0 + 9);
        db.start_touch(&nth(9, "web:a", ninth), ninth).unwrap();
        assert_eq!(pending(&db, "web:a"), MAX_PENDING_PER_STARTER);
        assert_eq!(
            db.take_touch(&nth(0, "web:a", now).digest, now).unwrap(),
            Took::Unknown,
            "the oldest went"
        );
        assert!(matches!(
            db.take_touch(&nth(9, "web:a", now).digest, now).unwrap(),
            Took::Taken(_)
        ));
        assert_eq!(pending(&db, "web:other"), 1, "another starter's rows stay");

        // A warm table: a 257th pending start deletes the oldest pending.
        let (_dir, db) = database();
        let mut starters = 0;
        while pending(&db, "every") < MAX_PENDING {
            starters += 1;
            for slot in 0..MAX_PENDING_PER_STARTER {
                let n = starters * 16 + slot;
                let issued = Timestamp(now.0 + i64::try_from(n).unwrap());
                db.start_touch(
                    &nth(
                        u64::try_from(n).unwrap(),
                        &format!("web:{starters}"),
                        issued,
                    ),
                    issued,
                )
                .unwrap();
            }
        }
        assert_eq!(pending(&db, "every"), MAX_PENDING);
        let oldest = db
            .touches()
            .unwrap()
            .into_iter()
            .min_by_key(|row| row.issued_at)
            .unwrap()
            .digest;
        let last = Timestamp(now.0 + 100_000);
        db.start_touch(&nth(99_999, "web:last", last), last)
            .unwrap();
        assert_eq!(pending(&db, "every"), MAX_PENDING);
        assert_eq!(
            db.take_touch(&oldest, now).unwrap(),
            Took::Unknown,
            "the oldest pending went"
        );

        // Spent rows count towards the row cap; the table stays at
        // `MAX_ROWS`.
        let (_dir, db) = database();
        for step in 0..(MAX_ROWS + 76) {
            let issued = Timestamp(now.0 + i64::try_from(step).unwrap());
            let row = nth(
                u64::try_from(step).unwrap(),
                &format!("web:{}", step % 40),
                issued,
            );
            db.start_touch(&row, issued).unwrap();
            if step % 2 == 0 {
                db.take_touch(&row.digest, issued).unwrap();
            }
        }
        assert!(db.touches().unwrap().len() <= MAX_ROWS);
    }

    #[test]
    fn the_sweep_deletes_an_hour_past_expiry() {
        let (_dir, db) = database();
        let now = Timestamp::now();
        let long_ago = Timestamp(now.0 - 61 * MINUTE);
        let just = Timestamp(now.0 - 59 * MINUTE);

        // A start sweeps: a row 61 minutes past its expiry never lands
        // beside a later start, and one 59 minutes past stays.
        for (n, expires) in [(20_u64, long_ago), (21, just)] {
            let mut row = nth(n, "web:a", now);
            row.expires_at = expires;
            db.start_touch(&row, now).unwrap();
        }
        let left = db.touches().unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].digest, nth(21, "web:a", now).digest);

        // And `sweep_touches` does the same on its own.
        let mut row = nth(22, "web:a", now);
        row.expires_at = long_ago;
        db.start_touch(&row, now).unwrap();
        assert_eq!(db.touches().unwrap().len(), 2);
        assert_eq!(db.sweep_touches(now).unwrap(), 1);
        assert_eq!(db.touches().unwrap().len(), 1);
    }

    #[test]
    fn a_forgotten_repository_keeps_no_touches() {
        let (_dir, db) = database();
        let now = Timestamp::now();
        db.insert_repository(&repo(REPO, "/src/app")).unwrap();
        db.start_touch(&nth(30, "web:a", now), now).unwrap();
        assert_eq!(db.touches().unwrap().len(), 1);
        db.delete_repository(REPO.parse().unwrap()).unwrap();
        assert_eq!(db.touches().unwrap().len(), 0);
    }

    /// How many pending rows `db` holds, for `starter` or for every starter.
    fn pending(db: &Db, starter: &str) -> usize {
        db.touches()
            .unwrap()
            .iter()
            .filter(|row| row.spent_at.is_none())
            .filter(|row| starter == "every" || row.starter == starter)
            .count()
    }
}
