//! What this daemon still owes each store remote of attestations, the commits it has owed them
//! up to, how far it has looked for rows added since (R4.03), and the rows a push reads to send
//! them. What is remembered lives in `meta`: one row per owed attestation, so that settling one
//! rewrites nothing else.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use super::{Db, DbError};
use crate::model::RepoId;

/// The `meta` key of an owed attestation is this, the repository, `:`, the remote's name as a
/// JSON string, `:`, the kind's letter, `:` and the attestation's id.
const OWED_PREFIX: &str = "attest_owed:";
/// The `meta` key of [`SeenRows`] is this, the repository, `:`, the remote's name as a JSON
/// string and `:`.
const SEEN_PREFIX: &str = "attest_seen:";
/// The `meta` key of a remote's heads is this, as [`SEEN_PREFIX`]'s is.
const HEADS_PREFIX: &str = "attest_heads:";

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
}

/// How a push changes the heads of one remote: the commit this daemon has owed each of its refs
/// up to, by the ref's name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadsUpdate {
    /// What was owed was worked out from heads that were saved, not from none.
    pub from_saved: bool,
    /// The heads to save, each by its ref.
    pub set: BTreeMap<String, String>,
    /// The refs whose head is dropped.
    pub remove: Vec<String>,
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

/// The owed rows of `remote`, by a range of the primary key.
fn owed_range(repo: RepoId, remote: &str) -> (String, String) {
    let from = remote_prefix(OWED_PREFIX, repo, remote);
    // Every key under the prefix goes on with a kind's letter, and `~` sorts after them all.
    let to = format!("{from}~");
    (from, to)
}

/// Drops what is owed to `remote`, its heads and how far rows were read.
pub(super) fn forget_in(conn: &Connection, repo: RepoId, remote: &str) -> rusqlite::Result<()> {
    let (from, to) = owed_range(repo, remote);
    conn.execute(
        "DELETE FROM meta WHERE key >= ?1 AND key < ?2",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key IN (?1, ?2)",
        [
            remote_prefix(SEEN_PREFIX, repo, remote),
            remote_prefix(HEADS_PREFIX, repo, remote),
        ],
    )
    .map(drop)
}

/// The `meta` prefixes of every remote of `repo`, for the removal of the repository.
pub(super) fn repository_prefixes(repo: RepoId) -> [String; 3] {
    [OWED_PREFIX, SEEN_PREFIX, HEADS_PREFIX].map(|table| format!("{table}{}:", repo.as_hex()))
}

/// The prefix of every remote's heads, which a restore drops: what is owed is then worked out
/// from none.
pub(super) const HEADS: &str = HEADS_PREFIX;

fn heads_in(conn: &Connection, key: &str) -> rusqlite::Result<Option<BTreeMap<String, String>>> {
    Ok(value_of(conn, key)?.and_then(|value| serde_json::from_str(&value).ok()))
}

impl Db {
    /// Adds `owed` to what `remote` is owed, changes its heads by `heads` and saves `seen`, in
    /// one transaction: no head or saved time is ever ahead of what is owed.
    ///
    /// Heads that were dropped after `heads` was worked out from them stay dropped. Nothing is
    /// saved for a remote that has no row any more, as after its repository was removed.
    pub fn owe_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        owed: &[(AttestationKind, String)],
        heads: Option<&HeadsUpdate>,
        seen: Option<&SeenRows>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            let there = tx
                .query_row(
                    "SELECT 1 FROM store_remotes WHERE repo_id = ?1 AND name = ?2",
                    params![repo, remote],
                    |_| Ok(()),
                )
                .optional()?;
            if there.is_none() {
                return Ok(());
            }
            for (kind, id) in owed {
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES (?1, '1')
                     ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
                    [owed_key(repo, remote, *kind, id)],
                )?;
            }
            if let Some(update) = heads {
                let key = remote_prefix(HEADS_PREFIX, repo, remote);
                let held = heads_in(tx, &key)?;
                if held.is_some() || !update.from_saved {
                    let mut held = held.unwrap_or_default();
                    held.retain(|name, _| !update.remove.contains(name));
                    held.extend(update.set.clone());
                    tx.execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                        params![key, json(&held)?],
                    )?;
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

    /// The heads of `remote`, as hex ids by ref name. `None`: nothing was owed to it yet, or
    /// they were dropped, so everything it is known to have is owed.
    pub fn attestation_heads(
        &self,
        repo: RepoId,
        remote: &str,
    ) -> Result<Option<BTreeMap<String, String>>, DbError> {
        let key = remote_prefix(HEADS_PREFIX, repo, remote);
        self.with(|conn| heads_in(conn, &key))
    }

    /// At most `limit` of what `remote` is owed, in one order, after `after`.
    pub fn owed_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        after: Option<&OwedAttestation>,
        limit: usize,
    ) -> Result<Vec<OwedAttestation>, DbError> {
        let (from, to) = owed_range(repo, remote);
        let last = after.map_or_else(
            || from.clone(),
            |after| owed_key(repo, remote, after.kind, &after.id),
        );
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT substr(key, length(?1) + 1), CAST(value AS INTEGER) FROM meta
                 WHERE key > ?2 AND key < ?3 ORDER BY key LIMIT ?4",
            )?;
            let rows = statement.query_map(params![from, last, to, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            let mut owed = Vec::new();
            for row in rows {
                let (key, version) = row?;
                let (kind, id) = match key.split_once(':') {
                    Some(("e", id)) => (AttestationKind::Evidence, id),
                    Some(("p", id)) => (AttestationKind::Provenance, id),
                    _ => continue,
                };
                owed.push(OwedAttestation {
                    kind,
                    id: id.to_owned(),
                    version,
                });
            }
            Ok(owed)
        })
    }

    /// How many attestations `remote` is owed.
    pub fn count_owed_attestations(&self, repo: RepoId, remote: &str) -> Result<usize, DbError> {
        let (from, to) = owed_range(repo, remote);
        self.with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM meta WHERE key >= ?1 AND key < ?2",
                params![from, to],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| usize::try_from(count).unwrap_or_default())
        })
    }

    /// Removes what was sent or will never be. One owed again since it was read stays.
    pub fn settle_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        settled: &[OwedAttestation],
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            for one in settled {
                tx.execute(
                    "DELETE FROM meta WHERE key = ?1 AND CAST(value AS INTEGER) = ?2",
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

    /// Drops what is owed to `remote`, its heads and how far rows were read: the store no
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
                "SELECT evidence_id, change_id, commit_id, CAST(linked_at AS INTEGER)
                 FROM evidence_links
                 WHERE repo_id = ?1 AND linked_at >= ?2 AND (change_id, evidence_id) > (?4, ?3)
                   AND ?6 IS NOT NULL
                 ORDER BY change_id, evidence_id LIMIT ?5"
            }
            CommitSource::Jobs => {
                "SELECT e.evidence_id, e.job_id, j.commit_id, CAST(e.accepted_at AS INTEGER)
                 FROM job_evidence e
                 JOIN jobs j ON j.repo_id = e.repo_id AND j.id = e.job_id
                 WHERE e.repo_id = ?1 AND e.accepted_at >= ?2 AND j.commit_id IS NOT NULL
                   AND (e.job_id, e.evidence_id) > (?4, ?3) AND ?6 IS NOT NULL
                 ORDER BY e.job_id, e.evidence_id LIMIT ?5"
            }
            // By the index on the times, newest first.
            CommitSource::Records => {
                "SELECT id, '', commit_id, CAST(recorded_at AS INTEGER) FROM provenance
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
                    })
                })?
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

    /// The change the provenance record `id` is filed under.
    pub fn provenance_change(&self, repo: RepoId, id: &str) -> Result<Option<String>, DbError> {
        self.with(|conn| {
            conn.prepare_cached("SELECT change_id FROM provenance WHERE repo_id = ?1 AND id = ?2")?
                .query_row(params![repo, id], |row| row.get(0))
                .optional()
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
