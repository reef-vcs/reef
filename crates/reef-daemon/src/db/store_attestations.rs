//! What this daemon still owes each store remote of attestations, the commits its pushes gave
//! the store, how far it has looked for rows added since (R4.03), and the rows a push reads to
//! send them. What is remembered lives in `meta`: one row per owed attestation and one per
//! tip, so that neither is rewritten for another.

use std::collections::BTreeMap;

use reef_lib::jj::remote_view::Tip;
use reef_objects::ObjectId;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use super::store_remotes::row_in;
use super::{Db, DbError, StoreRemoteRow};
use crate::model::RepoId;

/// The `meta` key of an owed attestation is this, the repository, `:`, the remote's name as a
/// JSON string, `:`, the kind's letter, `:` and the attestation's id.
const OWED_PREFIX: &str = "attest_owed:";
/// The `meta` key of [`SeenRows`] is this, the repository, `:`, the remote's name as a JSON
/// string and `:`.
const SEEN_PREFIX: &str = "attest_seen:";
/// The `meta` key of a tip is this, the repository, `:`, the remote's name as a JSON string,
/// `:` and the commit's id; its value is the ids of the commit's parents, as a JSON list.
const TIP_PREFIX: &str = "attest_tip:";

/// Which table an attestation's row is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttestationKind {
    /// `evidence`.
    Evidence,
    /// `provenance`.
    Provenance,
}

impl AttestationKind {
    fn letter(self) -> &'static str {
        match self {
            AttestationKind::Evidence => "e",
            AttestationKind::Provenance => "p",
        }
    }
}

/// One attestation to send to a store remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedAttestation {
    /// Which table holds it.
    pub kind: AttestationKind,
    /// SHA-256 of its envelope.
    pub id: String,
    /// How often it has been owed: settling one read earlier leaves it owed again.
    pub version: i64,
    /// The changes evidence was linked to by a commit the remote was given, each saying
    /// whether the add that first stored it wrote the link.
    pub links: BTreeMap<String, bool>,
}

/// An attestation to owe a remote.
#[derive(Clone, Debug)]
pub struct Owing {
    /// Which table holds it.
    pub kind: AttestationKind,
    /// SHA-256 of its envelope.
    pub id: String,
    /// As [`OwedAttestation::links`]; these are added to those already saved.
    pub links: BTreeMap<String, bool>,
}

/// The `meta` value of an owed attestation.
#[derive(Default, Serialize, Deserialize)]
struct OwedValue {
    version: i64,
    links: BTreeMap<String, bool>,
}

fn owed_value(value: &str) -> OwedValue {
    serde_json::from_str(value).unwrap_or_default()
}

/// How a push changes the tips of one remote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TipsUpdate {
    /// What was owed was worked out from tips that were saved, not from none.
    pub from_saved: bool,
    /// The tips to save.
    pub add: Vec<Tip>,
    /// The commits that are tips no more.
    pub remove: Vec<ObjectId>,
}

/// How far the rows added to `evidence_links`, `job_evidence` and `provenance` were read for one
/// store remote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenRows {
    /// The newest time among the rows read, never one ahead of the clock.
    pub since: i64,
    /// The clock at that read: a clock that now says less was set back.
    pub clock: i64,
    /// The rows queued whose time is near or after `since`, by a key naming the table and the
    /// row, with that time: the next read finds them again.
    pub window: BTreeMap<String, i64>,
}

/// Where a push reads rows that name a commit an attestation was made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitSource {
    /// `evidence_links`.
    Links,
    /// `job_evidence`, with the commit of its job.
    Jobs,
    /// `provenance`.
    Records,
}

/// A row naming a commit an attestation was made for, as a push looks for new ones.
pub struct NamedCommit {
    /// The attestation.
    pub id: String,
    /// What tells this row from the attestation's others: the change of a link, the job of a
    /// job's acceptance.
    pub row: String,
    /// The change the row names the commit for; empty for none, and for a record, which goes
    /// by its commit alone.
    pub change_id: String,
    /// The commit.
    pub commit_id: String,
    /// When the row was written.
    pub at: i64,
}

/// One `evidence_links` row of a piece of evidence.
pub struct EvidenceChange {
    /// The change it was added for.
    pub change_id: String,
    /// The commit it was added for.
    pub commit_id: String,
    /// Written by the add that first stored the evidence (as [`Db::first_add_links`]).
    pub first_add: bool,
}

/// What a row holds that is sent.
pub struct SignedRow {
    /// The envelope.
    pub envelope: Vec<u8>,
    /// The signing key's id.
    pub key_id: String,
    /// The signing key's `SubjectPublicKeyInfo`, when its row exists.
    pub public_key: Option<Vec<u8>>,
}

/// A stored witness of an attestation, unchecked.
pub struct StoredWitness {
    /// The witness envelope.
    pub envelope: Vec<u8>,
    /// The witness signer's `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
}

fn remote_prefix(table: &str, repo: RepoId, remote: &str) -> String {
    format!(
        "{table}{}:{}:",
        repo.as_hex(),
        serde_json::Value::from(remote)
    )
}

fn owed_key(repo: RepoId, remote: &str, kind: AttestationKind, id: &str) -> String {
    format!(
        "{}{}:{id}",
        remote_prefix(OWED_PREFIX, repo, remote),
        kind.letter()
    )
}

fn json<T: Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn value_of(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
}

/// The rows of `table` for `remote`, by a range of the primary key: every key under the
/// prefix goes on with a letter or a digit, and `~` sorts after them all.
fn range_of(table: &str, repo: RepoId, remote: &str) -> (String, String) {
    let from = remote_prefix(table, repo, remote);
    let to = format!("{from}~");
    (from, to)
}

/// Drops what is owed to `remote`, its tips and how far rows were read.
pub(super) fn forget_in(conn: &Connection, repo: RepoId, remote: &str) -> rusqlite::Result<()> {
    for table in [OWED_PREFIX, TIP_PREFIX] {
        let (from, to) = range_of(table, repo, remote);
        conn.execute(
            "DELETE FROM meta WHERE key >= ?1 AND key < ?2",
            params![from, to],
        )?;
    }
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        [remote_prefix(SEEN_PREFIX, repo, remote)],
    )
    .map(drop)
}

/// The `meta` prefixes of every remote of `repo`, for the removal of the repository.
pub(super) fn repository_prefixes(repo: RepoId) -> [String; 3] {
    [OWED_PREFIX, SEEN_PREFIX, TIP_PREFIX].map(|table| format!("{table}{}:", repo.as_hex()))
}

/// Whether the remote's row still stands for `of`. What was sent to one store is never
/// written under another's row.
fn row_stands(
    conn: &Connection,
    repo: RepoId,
    remote: &str,
    of: &StoreRemoteRow,
) -> rusqlite::Result<bool> {
    Ok(row_in(conn, repo, remote)?.is_some_and(|row| row.stands_for(of)))
}

/// The object a 64-digit column names; `None` for a git id or a damaged column.
pub(crate) fn object_id(hex: &str) -> Option<ObjectId> {
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect();
    ObjectId::from_bytes(&bytes?).ok()
}

impl Db {
    /// Adds `owed` to what `remote` is owed, changes its tips by `tips` and saves `seen`, in
    /// one transaction: no tip or saved time is ever ahead of what is owed.
    ///
    /// Tips that were dropped after `tips` was worked out from them stay dropped. Nothing is
    /// saved unless the remote's row is still the one `of` was read from.
    pub fn owe_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        of: &StoreRemoteRow,
        owed: &[Owing],
        tips: Option<&TipsUpdate>,
        seen: Option<&SeenRows>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            if !row_stands(tx, repo, remote, of)? {
                return Ok(());
            }
            for one in owed {
                let key = owed_key(repo, remote, one.kind, &one.id);
                let mut value = value_of(tx, &key)?
                    .map(|value| owed_value(&value))
                    .unwrap_or_default();
                value.version += 1;
                for (change_id, first_add) in &one.links {
                    *value.links.entry(change_id.clone()).or_default() |= first_add;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                    params![key, json(&value)?],
                )?;
            }
            if let Some(update) = tips {
                let (from, to) = range_of(TIP_PREFIX, repo, remote);
                let dropped = update.from_saved
                    && tx
                        .query_row(
                            "SELECT 1 FROM meta WHERE key >= ?1 AND key < ?2 LIMIT 1",
                            params![from, to],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_none();
                if !dropped {
                    for commit in &update.remove {
                        tx.execute(
                            "DELETE FROM meta WHERE key = ?1",
                            [format!("{from}{}", commit.hex())],
                        )?;
                    }
                    for tip in &update.add {
                        let parents: Vec<String> = tip.parents.iter().map(ObjectId::hex).collect();
                        tx.execute(
                            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                            params![format!("{from}{}", tip.commit.hex()), json(&parents)?],
                        )?;
                    }
                }
            }
            if let Some(seen) = seen {
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                    params![remote_prefix(SEEN_PREFIX, repo, remote), json(seen)?],
                )?;
            }
            Ok(())
        })
    }

    /// The commits pushes gave the store of `remote`, as tips: it was given all they reach.
    pub fn attestation_tips(&self, repo: RepoId, remote: &str) -> Result<Vec<Tip>, DbError> {
        let (from, to) = range_of(TIP_PREFIX, repo, remote);
        self.with(|conn| {
            let mut statement = conn.prepare_cached(
                "SELECT substr(key, length(?1) + 1), value FROM meta
                 WHERE key >= ?1 AND key < ?2 ORDER BY key",
            )?;
            let rows = statement.query_map(params![from, to], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut tips = Vec::new();
            for row in rows {
                let (commit, parents) = row?;
                let parents: Vec<String> = serde_json::from_str(&parents).unwrap_or_default();
                if let Some(commit) = object_id(&commit) {
                    let parents = parents.iter().filter_map(|id| object_id(id)).collect();
                    tips.push(Tip { commit, parents });
                }
            }
            Ok(tips)
        })
    }

    /// At most `limit` of what `remote` is owed, in one order, after `after`.
    pub fn owed_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        after: Option<&OwedAttestation>,
        limit: usize,
    ) -> Result<Vec<OwedAttestation>, DbError> {
        let (from, to) = range_of(OWED_PREFIX, repo, remote);
        let last = after.map_or_else(
            || from.clone(),
            |after| owed_key(repo, remote, after.kind, &after.id),
        );
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT substr(key, length(?1) + 1), value FROM meta
                 WHERE key > ?2 AND key < ?3 ORDER BY key LIMIT ?4",
            )?;
            let rows = statement.query_map(params![from, last, to, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut owed = Vec::new();
            for row in rows {
                let (key, value) = row?;
                let value = owed_value(&value);
                let (kind, id) = match key.split_once(':') {
                    Some(("e", id)) => (AttestationKind::Evidence, id),
                    Some(("p", id)) => (AttestationKind::Provenance, id),
                    _ => continue,
                };
                owed.push(OwedAttestation {
                    kind,
                    id: id.to_owned(),
                    version: value.version,
                    links: value.links,
                });
            }
            Ok(owed)
        })
    }

    /// How many attestations `remote` is owed.
    pub fn count_owed_attestations(&self, repo: RepoId, remote: &str) -> Result<usize, DbError> {
        let (from, to) = range_of(OWED_PREFIX, repo, remote);
        self.with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM meta WHERE key >= ?1 AND key < ?2",
                params![from, to],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| usize::try_from(count).unwrap_or_default())
        })
    }

    /// Removes what was sent or will never be. One owed again since it was read stays, and so
    /// does everything once the remote's row is not the one `of` was read from.
    pub fn settle_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        of: &StoreRemoteRow,
        settled: &[OwedAttestation],
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            if !row_stands(tx, repo, remote, of)? {
                return Ok(());
            }
            for one in settled {
                tx.execute(
                    "DELETE FROM meta WHERE key = ?1 AND json_extract(value, '$.version') = ?2",
                    params![owed_key(repo, remote, one.kind, &one.id), one.version],
                )?;
            }
            Ok(())
        })
    }

    /// How far new rows were read for `remote`; the start, when nothing is saved.
    pub fn attestations_seen(&self, repo: RepoId, remote: &str) -> Result<SeenRows, DbError> {
        let value = self.meta(&remote_prefix(SEEN_PREFIX, repo, remote))?;
        Ok(value
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default())
    }

    /// Drops what is owed to `remote`, its tips and how far rows were read: the store no
    /// longer vouches for what it held.
    pub fn forget_attestations(&self, repo: RepoId, remote: &str) -> Result<(), DbError> {
        self.in_transaction(|tx| Ok(forget_in(tx, repo, remote)?))
    }

    /// At most `limit` rows of `source` written at or after `from`, in one order, after
    /// `after`. The links are read by a scan: no index is on their times.
    pub fn named_commits(
        &self,
        source: CommitSource,
        repo: RepoId,
        from: i64,
        after: Option<&NamedCommit>,
        limit: usize,
    ) -> Result<Vec<NamedCommit>, DbError> {
        let sql = match source {
            CommitSource::Links => {
                "SELECT evidence_id, change_id, commit_id, CAST(linked_at AS INTEGER), change_id
                 FROM evidence_links
                 WHERE repo_id = ?1 AND linked_at >= ?2 AND (change_id, evidence_id) > (?4, ?3)
                   AND ?6 IS NOT NULL
                 ORDER BY change_id, evidence_id LIMIT ?5"
            }
            CommitSource::Jobs => {
                "SELECT e.evidence_id, e.job_id, j.commit_id, CAST(e.accepted_at AS INTEGER),
                   coalesce(j.change_id, '')
                 FROM job_evidence e
                 JOIN jobs j ON j.repo_id = e.repo_id AND j.id = e.job_id
                 WHERE e.repo_id = ?1 AND e.accepted_at >= ?2 AND j.commit_id IS NOT NULL
                   AND (e.job_id, e.evidence_id) > (?4, ?3) AND ?6 IS NOT NULL
                 ORDER BY e.job_id, e.evidence_id LIMIT ?5"
            }
            // By the index on the times, newest first.
            CommitSource::Records => {
                "SELECT id, '', commit_id, CAST(recorded_at AS INTEGER), '' FROM provenance
                 WHERE repo_id = ?1 AND recorded_at >= ?2
                   AND (recorded_at < ?6 OR (recorded_at = ?6 AND id > ?3)) AND ?4 IS NOT NULL
                 ORDER BY recorded_at DESC, id LIMIT ?5"
            }
        };
        let id = after.map_or("", |after| after.id.as_str());
        let row = after.map_or("", |after| after.row.as_str());
        let at = after.map_or(i64::MAX, |after| after.at);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with(|conn| {
            conn.prepare_cached(sql)?
                .query_map(params![repo, from, id, row, limit, at], |row| {
                    Ok(NamedCommit {
                        id: row.get(0)?,
                        row: row.get(1)?,
                        commit_id: row.get(2)?,
                        at: row.get(3)?,
                        change_id: row.get(4)?,
                    })
                })?
                .collect()
        })
    }

    /// The tree the evidence `id` is about; `None` when no row has the id.
    pub fn evidence_tree(&self, repo: RepoId, id: &str) -> Result<Option<String>, DbError> {
        self.with(|conn| {
            conn.prepare_cached("SELECT tree_id FROM evidence WHERE repo_id = ?1 AND id = ?2")?
                .query_row(params![repo, id], |row| row.get(0))
                .optional()
        })
    }

    /// The commit of each job whose evidence `id` was accepted, and its change; the change is
    /// empty for a job with none.
    pub fn evidence_job_commits(
        &self,
        repo: RepoId,
        id: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        self.with(|conn| {
            conn.prepare_cached(
                "SELECT j.commit_id, coalesce(j.change_id, '') FROM job_evidence e
                 JOIN jobs j ON j.repo_id = e.repo_id AND j.id = e.job_id
                 WHERE e.repo_id = ?1 AND e.evidence_id = ?2 AND j.commit_id IS NOT NULL",
            )?
            .query_map(params![repo, id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
        })
    }

    /// The links of the evidence `id`, and for one with none nothing.
    pub fn evidence_changes(&self, repo: RepoId, id: &str) -> Result<Vec<EvidenceChange>, DbError> {
        self.with(|conn| {
            conn.prepare_cached(
                "SELECT l.change_id, l.commit_id, l.linked_at = e.added_at
                 FROM evidence_links l
                 JOIN evidence e ON e.repo_id = l.repo_id AND e.id = l.evidence_id
                 WHERE l.repo_id = ?1 AND l.evidence_id = ?2",
            )?
            .query_map(params![repo, id], |row| {
                Ok(EvidenceChange {
                    change_id: row.get(0)?,
                    commit_id: row.get(1)?,
                    first_add: row.get(2)?,
                })
            })?
            .collect()
        })
    }

    /// The ids of the evidence about `tree` and of the provenance record of `commit`.
    pub fn attestation_ids_of(
        &self,
        repo: RepoId,
        commit: &str,
        tree: Option<&str>,
    ) -> Result<(Vec<String>, Option<String>), DbError> {
        self.with(|conn| {
            let evidence = match tree {
                Some(tree) => conn
                    .prepare_cached("SELECT id FROM evidence WHERE repo_id = ?1 AND tree_id = ?2")?
                    .query_map(params![repo, tree], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?,
                None => Vec::new(),
            };
            let provenance = conn
                .prepare_cached("SELECT id FROM provenance WHERE repo_id = ?1 AND commit_id = ?2")?
                .query_row(params![repo, commit], |row| row.get(0))
                .optional()?;
            Ok((evidence, provenance))
        })
    }

    /// The envelope and key of one attestation's row, if it is still stored.
    pub fn signed_row(
        &self,
        repo: RepoId,
        kind: AttestationKind,
        id: &str,
    ) -> Result<Option<SignedRow>, DbError> {
        let table = match kind {
            AttestationKind::Evidence => "evidence",
            AttestationKind::Provenance => "provenance",
        };
        let sql = format!(
            "SELECT r.envelope, r.key_id, k.public_key FROM {table} r
             LEFT JOIN evidence_keys k ON k.id = r.key_id
             WHERE r.repo_id = ?1 AND r.id = ?2"
        );
        self.with(|conn| {
            conn.prepare_cached(&sql)?
                .query_row(params![repo, id], |row| {
                    Ok(SignedRow {
                        envelope: row.get(0)?,
                        key_id: row.get(1)?,
                        public_key: row.get(2)?,
                    })
                })
                .optional()
        })
    }

    /// The witnesses stored for the attestation `id` of `repo`, earliest claimed first.
    pub fn stored_witnesses(&self, repo: RepoId, id: &str) -> Result<Vec<StoredWitness>, DbError> {
        self.with(|conn| {
            conn.prepare_cached(
                "SELECT envelope, public_key FROM attestation_witnesses
                 WHERE repo_id = ?1 AND attestation_id = ?2 ORDER BY witnessed_on, key_id",
            )?
            .query_map(params![repo, id], |row| {
                Ok(StoredWitness {
                    envelope: row.get(0)?,
                    public_key: row.get(1)?,
                })
            })?
            .collect()
        })
    }
}
