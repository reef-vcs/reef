//! Witnesses in the daemon (R4.01, ADR 0127 decision 11): the daemon signs
//! a witness statement with its current authority key when an evidence or
//! provenance row is added, stores it in `attestation_witnesses`, and uses
//! the row's witness time at every judgement.
//!
//! Witness time is computed at each judgement, never frozen into
//! `added_at`: the earlier of the row's receipt time and the earliest
//! `witnessedOn` among the stored witnesses whose key is a trusted,
//! unrevoked authority now whose life contains the claimed time. A later
//! backdated revocation of an authority therefore removes every witness it
//! made, and the row falls back to its receipt time.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use reef_evidence::SigningKey;
use reef_evidence::witness::{
    CheckedWitness, Timestamp as EvidenceTimestamp, WitnessKey, WitnessKind, WitnessStatement,
    check_witness, sign_witness, witness_time,
};
use rusqlite::{Transaction, params, types::Value as SqlValue};
use tokio_util::sync::CancellationToken;

use crate::db::{Db, DbError};
use crate::identity::authority::Current;
use crate::model::{RepoId, Timestamp};

/// The `meta` key recording that the upgrade backfill finished.
pub(crate) const BACKFILL_META: &str = "witness-backfill";

/// Rows the upgrade backfill handles per batch (R4.01 brief decision 7).
const BACKFILL_BATCH: i64 = 500;

/// A witness row ready to store in `attestation_witnesses`.
#[derive(Clone, Debug)]
pub struct WitnessRow {
    /// SHA-256 of `public_key`, lowercase hex (computed from the key).
    pub key_id: String,
    /// Unix milliseconds the witness claims, the row's receipt time.
    pub witnessed_on: i64,
    /// The canonical DSSE witness envelope.
    pub envelope: Vec<u8>,
    /// The signer's DER `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
}

/// Signs this daemon's witness for `attestation_id` at `witnessed_on` with
/// `key`: the current authority key when a row is added, or the current
/// key for the upgrade backfill.
pub(crate) fn sign(
    attestation_id: &str,
    witnessed_on: Timestamp,
    key: &SigningKey,
) -> Option<WitnessRow> {
    let statement = WitnessStatement {
        attestation: attestation_id.to_owned(),
        witnessed_on: EvidenceTimestamp::from_millis(witnessed_on.0),
        kind: WitnessKind::ReefDaemon,
    };
    match sign_witness(&statement, key) {
        Ok(envelope) => Some(WitnessRow {
            key_id: key.public_key().id().to_string(),
            witnessed_on: witnessed_on.0,
            envelope: envelope.to_bytes(),
            public_key: key.public_key().spki().to_vec(),
        }),
        Err(error) => {
            tracing::warn!(
                attestation_id,
                error = %error,
                "could not sign a witness for an attestation row"
            );
            None
        }
    }
}

/// Writes `witness` for `attestation_id` in `repo_id`, ignoring a row the
/// authority already witnessed (`INSERT OR IGNORE` on the primary key).
pub(crate) fn insert_in(
    tx: &Transaction<'_>,
    repo_id: RepoId,
    attestation_id: &str,
    witness: &WitnessRow,
) -> Result<(), DbError> {
    tx.execute(
        "INSERT OR IGNORE INTO attestation_witnesses(repo_id, attestation_id, key_id, witnessed_on,
                                                     envelope, public_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            repo_id,
            attestation_id,
            witness.key_id,
            witness.witnessed_on,
            witness.envelope,
            witness.public_key,
        ],
    )?;
    Ok(())
}

/// The authorities a daemon trusts for witnessing now: its current
/// authority key and its retired, unrevoked ones (ADR 0127 decision 11).
/// A revoked authority is never returned, whatever time its witnesses
/// claim.
fn trusted_keys(db: &Db) -> Result<HashMap<String, WitnessKey>, DbError> {
    let mut keys = HashMap::new();
    for row in db.authorities()? {
        if row.kind != "reef-daemon" || row.revocation.is_some() {
            continue;
        }
        keys.insert(
            row.id.clone(),
            WitnessKey {
                key_id: row.id,
                created_at: EvidenceTimestamp::from_millis(row.created_at.0),
                retired_at: row
                    .retired_at
                    .map(|at| EvidenceTimestamp::from_millis(at.0)),
            },
        );
    }
    Ok(keys)
}

/// The witnesses and trusted keys a judgement of a page of rows uses, read
/// once at that judgement. Stored witnesses are checked again here with
/// [`check_witness`]; a row that does not verify is ignored and logged.
pub(crate) struct Judgement {
    witnesses: HashMap<(RepoId, String), Vec<CheckedWitness>>,
    keys: HashMap<String, WitnessKey>,
}

impl Judgement {
    /// Loads the witnesses for `entries` (`repo_id`, `attestation_id`) and
    /// the keys' current status. Blocking: the checks are CPU work.
    pub(crate) fn load(db: &Db, entries: &[(RepoId, String)]) -> Result<Judgement, DbError> {
        let keys = trusted_keys(db)?;
        let mut by_repo: HashMap<RepoId, HashSet<String>> = HashMap::new();
        for (repo, id) in entries {
            by_repo.entry(*repo).or_default().insert(id.clone());
        }
        let mut witnesses: HashMap<(RepoId, String), Vec<CheckedWitness>> = HashMap::new();
        for (repo, ids) in by_repo {
            let ids: Vec<String> = ids.into_iter().collect();
            for chunk in ids.chunks(500) {
                let placeholders = (0..chunk.len())
                    .map(|index| format!("?{}", index + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT attestation_id, envelope, public_key FROM attestation_witnesses
                     WHERE repo_id = ?1 AND attestation_id IN ({placeholders})"
                );
                let mut values: Vec<SqlValue> = vec![SqlValue::from(repo.as_hex())];
                values.extend(chunk.iter().map(|id| SqlValue::from(id.clone())));
                let rows = db.with(|conn| {
                    let mut statement = conn.prepare(&sql)?;
                    statement
                        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Vec<u8>>(1)?,
                                row.get::<_, Vec<u8>>(2)?,
                            ))
                        })?
                        .collect::<Result<Vec<_>, _>>()
                })?;
                for (attestation_id, envelope, public_key) in rows {
                    match check_witness(&envelope, &public_key, &attestation_id) {
                        Ok(checked) => witnesses
                            .entry((repo, attestation_id))
                            .or_default()
                            .push(checked),
                        Err(error) => tracing::warn!(
                            %repo,
                            attestation_id,
                            error = %error,
                            "a stored witness does not verify; ignored"
                        ),
                    }
                }
            }
        }
        Ok(Judgement { witnesses, keys })
    }

    /// The time the row `attestation_id` of `repo_id`, received at
    /// `received`, is judged at: its witness time (ADR 0057 decision 6 as
    /// amended).
    pub(crate) fn time(
        &self,
        repo_id: RepoId,
        attestation_id: &str,
        received: Timestamp,
    ) -> Timestamp {
        let Some(list) = self.witnesses.get(&(repo_id, attestation_id.to_owned())) else {
            return received;
        };
        let time = witness_time(
            attestation_id,
            list,
            &|key_id| self.keys.get(key_id).cloned(),
            EvidenceTimestamp::from_millis(received.0),
        );
        Timestamp(time.millis())
    }
}

/// Writes a backfill witness in `tx` only if its source row still exists:
/// a GC that deleted the row between selection and insertion leaves no
/// orphan witness.
fn insert_backfill_in(
    tx: &Transaction<'_>,
    table: &str,
    repo_id: RepoId,
    attestation_id: &str,
    witness: &WitnessRow,
) -> Result<(), DbError> {
    let sql = format!(
        "INSERT OR IGNORE INTO attestation_witnesses(repo_id, attestation_id, key_id,
                                                     witnessed_on, envelope, public_key)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE EXISTS (SELECT 1 FROM {table} WHERE repo_id = ?1 AND id = ?2)"
    );
    tx.execute(
        &sql,
        params![
            repo_id,
            attestation_id,
            witness.key_id,
            witness.witnessed_on,
            witness.envelope,
            witness.public_key,
        ],
    )?;
    Ok(())
}

/// The upgrade backfill (R4.01 brief decision 7): for every evidence and
/// provenance row received at or after the current authority key's
/// `created_at` that has no witness under that key, signs a witness at the
/// row's receipt time, in batches of 500. Writes with `INSERT OR IGNORE`,
/// so a crash or a second start does no harm; a `meta` row records that
/// the pass finished. Runs in the background after the daemon serves, and
/// stops between batches when the daemon shuts down, leaving the marker
/// unset for the next start.
pub(crate) fn backfill<F>(db: &Db, shutdown: &CancellationToken, current: F) -> Result<u64, DbError>
where
    F: Fn() -> Arc<Current>,
{
    #[cfg(any(test, feature = "testing"))]
    crate::testing::witness_backfill_at();
    let result = backfill_pass(db, shutdown, &current);
    #[cfg(any(test, feature = "testing"))]
    crate::testing::witness_backfill_finished();
    result
}

/// One pass of [`backfill`]: each table is paged by its primary key
/// `(repo_id, id)` with a keyset cursor, so every batch is O(batch) instead
/// of rescanning and sorting both tables. The authority key is cloned per
/// batch and the lock released before signing, so a rotation never waits
/// for the pass and the next batch uses the new key and its `created_at`.
fn backfill_pass<F>(db: &Db, shutdown: &CancellationToken, current: &F) -> Result<u64, DbError>
where
    F: Fn() -> Arc<Current>,
{
    if shutdown.is_cancelled() {
        return Ok(0);
    }
    if db.meta(BACKFILL_META)?.is_some() {
        return Ok(0);
    }
    let mut done = 0u64;
    for (table, time_column) in [("evidence", "added_at"), ("provenance", "recorded_at")] {
        done += backfill_table(db, shutdown, table, time_column, current)?;
        if shutdown.is_cancelled() {
            return Ok(done);
        }
    }
    if shutdown.is_cancelled() {
        return Ok(done);
    }
    db.set_meta(BACKFILL_META, &Timestamp::now().0.to_string())?;
    Ok(done)
}

/// Witnesses the rows of `table` with no witness under the current
/// authority key, paging by `(repo_id, id)` with a keyset cursor.
fn backfill_table<F>(
    db: &Db,
    shutdown: &CancellationToken,
    table: &str,
    time_column: &str,
    current: &F,
) -> Result<u64, DbError>
where
    F: Fn() -> Arc<Current>,
{
    let mut cursor = (String::new(), String::new());
    let mut done = 0u64;
    loop {
        if shutdown.is_cancelled() {
            return Ok(done);
        }
        // Cloned under the read lock and dropped at once; the batch signs
        // outside the lock, and the next batch sees a rotation.
        let snapshot = current();
        let key_id = snapshot.row.id.clone();
        let from = snapshot.row.created_at.0;
        let sql = format!(
            "SELECT repo_id, id, {time_column} FROM {table}
             WHERE (repo_id, id) > (?1, ?2)
               AND {time_column} >= ?3
               AND NOT EXISTS (
                   SELECT 1 FROM attestation_witnesses w
                   WHERE w.repo_id = {table}.repo_id
                     AND w.attestation_id = {table}.id
                     AND w.key_id = ?4)
             ORDER BY repo_id, id
             LIMIT ?5"
        );
        let rows: Vec<(String, String, i64)> = db.with(|conn| {
            let mut statement = conn.prepare(&sql)?;
            statement
                .query_map(
                    params![cursor.0, cursor.1, from, key_id, BACKFILL_BATCH],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?
                .collect::<Result<Vec<_>, _>>()
        })?;
        let Some(last) = rows.last() else { break };
        cursor = (last.0.clone(), last.1.clone());
        let batch: Vec<(RepoId, String, WitnessRow)> = rows
            .into_iter()
            .filter_map(|(repo, id, received)| {
                let repo_id: RepoId = repo.parse().ok()?;
                let witness = sign(&id, Timestamp(received), &snapshot.key)?;
                Some((repo_id, id, witness))
            })
            .collect();
        if !batch.is_empty() {
            db.in_transaction(|tx| {
                for (repo_id, id, witness) in &batch {
                    insert_backfill_in(tx, table, *repo_id, id, witness)?;
                }
                Ok(())
            })?;
            done += u64::try_from(batch.len()).unwrap_or(u64::MAX);
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backfill_insert_needs_its_source_row() {
        let db = Db::open_in_memory().unwrap();
        let repo: RepoId = "aaaa000000000001".parse().unwrap();
        let attestation = "a".repeat(64);
        let witness = WitnessRow {
            key_id: "k".to_owned(),
            witnessed_on: 1,
            envelope: b"{}".to_vec(),
            public_key: vec![0],
        };
        let count = |db: &Db| -> i64 {
            db.with(|conn| {
                conn.query_row("SELECT count(*) FROM attestation_witnesses", [], |row| {
                    row.get(0)
                })
            })
            .unwrap()
        };
        db.in_transaction(|tx| insert_backfill_in(tx, "evidence", repo, &attestation, &witness))
            .unwrap();
        assert_eq!(count(&db), 0, "no source row: no witness");
        db.with(|conn| {
            conn.execute("PRAGMA foreign_keys = OFF", [])?;
            conn.execute(
                "INSERT INTO evidence(repo_id, id, envelope, format, tree_id, kind, result, target,
                                      key_id, started_at, finished_at, added_at)
                 VALUES (?1, ?2, x'00', 1, 't', 'test', 'pass', NULL, 'k', 1, 1, 1)",
                params![repo, attestation],
            )
            .map(drop)
        })
        .unwrap();
        db.in_transaction(|tx| insert_backfill_in(tx, "evidence", repo, &attestation, &witness))
            .unwrap();
        assert_eq!(count(&db), 1, "the row exists: the witness is written");
    }
}
