//! The attestations this daemon still owes each store remote, how far it has looked for new
//! ones (R4.03), and the rows a push reads to send them. What is remembered lives in `meta`, one
//! row per owed attestation, so that settling one rewrites nothing else.

use std::collections::{BTreeMap, BTreeSet};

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
    /// The changes to link it to, each of a commit the store holds.
    pub change_ids: BTreeSet<String>,
}

/// How far the rows added to `evidence`, `evidence_links` and `provenance` were read for one
/// store remote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenRows {
    /// The newest time among the rows read, never one ahead of the clock.
    pub since: i64,
    /// The rows queued whose time is near or after `since`, by a key naming the table and the
    /// row, with that time: the next read finds them again.
    pub window: BTreeMap<String, i64>,
}

/// An `evidence` row as a push looks for new ones.
pub struct NewEvidence {
    /// Its id.
    pub id: String,
    /// The tree it is about.
    pub tree_id: String,
    /// When it was added.
    pub added_at: i64,
}

/// An `evidence_links` row, with the tree of its evidence.
pub struct NewLink {
    /// The evidence.
    pub evidence_id: String,
    /// The change it was added for.
    pub change_id: String,
    /// The commit it was added for.
    pub commit_id: String,
    /// The tree the evidence is about.
    pub tree_id: String,
    /// When the link was made.
    pub linked_at: i64,
}

/// A `provenance` row as a push looks for new ones.
pub struct NewProvenance {
    /// Its id.
    pub id: String,
    /// The commit it is about.
    pub commit_id: String,
    /// That commit's change.
    pub change_id: String,
    /// When it was recorded.
    pub recorded_at: i64,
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

fn owed_key(repo: RepoId, remote: &str, owed: &OwedAttestation) -> String {
    format!(
        "{}{}:{}",
        remote_prefix(OWED_PREFIX, repo, remote),
        owed.kind.letter(),
        owed.id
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

/// Drops what is owed to `remote` and how far it was read.
pub(super) fn forget_in(conn: &Connection, repo: RepoId, remote: &str) -> rusqlite::Result<()> {
    let (from, to) = owed_range(repo, remote);
    conn.execute(
        "DELETE FROM meta WHERE key >= ?1 AND key < ?2",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        [remote_prefix(SEEN_PREFIX, repo, remote)],
    )
    .map(drop)
}

/// The `meta` prefixes of every remote of `repo`, for the removal of the repository.
pub(super) fn repository_prefixes(repo: RepoId) -> [String; 2] {
    [OWED_PREFIX, SEEN_PREFIX].map(|table| format!("{table}{}:", repo.as_hex()))
}

impl Db {
    /// Adds `owed` to what `remote` is owed, joining the change ids of one already there, and
    /// saves `seen`, in one transaction: a row is never read past without being owed.
    pub fn owe_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        owed: &[OwedAttestation],
        seen: Option<&SeenRows>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            for one in owed {
                let key = owed_key(repo, remote, one);
                let mut change_ids = one.change_ids.clone();
                if let Some(held) = value_of(tx, &key)? {
                    change_ids.extend(
                        serde_json::from_str::<BTreeSet<String>>(&held).unwrap_or_default(),
                    );
                }
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                    params![key, json(&change_ids)?],
                )?;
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

    /// Everything `remote` is owed.
    pub fn owed_attestations(
        &self,
        repo: RepoId,
        remote: &str,
    ) -> Result<Vec<OwedAttestation>, DbError> {
        let (from, to) = owed_range(repo, remote);
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT substr(key, length(?1) + 1), value FROM meta
                 WHERE key >= ?1 AND key < ?2 ORDER BY key",
            )?;
            let rows = statement.query_map(params![from, to], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut owed = Vec::new();
            for row in rows {
                let (key, change_ids) = row?;
                let (kind, id) = match key.split_once(':') {
                    Some(("e", id)) => (AttestationKind::Evidence, id),
                    Some(("p", id)) => (AttestationKind::Provenance, id),
                    _ => continue,
                };
                owed.push(OwedAttestation {
                    kind,
                    id: id.to_owned(),
                    change_ids: serde_json::from_str(&change_ids).unwrap_or_default(),
                });
            }
            Ok(owed)
        })
    }

    /// Removes what was sent or will never be. One that gained change ids since it was read
    /// stays.
    pub fn settle_attestations(
        &self,
        repo: RepoId,
        remote: &str,
        settled: &[OwedAttestation],
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            for one in settled {
                tx.execute(
                    "DELETE FROM meta WHERE key = ?1 AND value = ?2",
                    params![owed_key(repo, remote, one), json(&one.change_ids)?],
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

    /// Drops what is owed to `remote` and how far it was read: its marks were cleared, so the
    /// next push's walk finds every commit again.
    pub fn forget_attestations(&self, repo: RepoId, remote: &str) -> Result<(), DbError> {
        self.in_transaction(|tx| Ok(forget_in(tx, repo, remote)?))
    }

    /// The evidence of `repo` added at or after `from`.
    pub fn evidence_added_since(
        &self,
        repo: RepoId,
        from: i64,
    ) -> Result<Vec<NewEvidence>, DbError> {
        self.with(|conn| {
            conn.prepare(
                "SELECT id, CAST(tree_id AS TEXT), CAST(added_at AS INTEGER) FROM evidence
                 WHERE repo_id = ?1 AND added_at >= ?2",
            )?
            .query_map(params![repo, from], |row| {
                Ok(NewEvidence {
                    id: row.get(0)?,
                    tree_id: row.get(1)?,
                    added_at: row.get(2)?,
                })
            })?
            .collect()
        })
    }

    /// The evidence links of `repo` made at or after `from`. It reads every link of the
    /// repository: no index is on their times.
    pub fn evidence_links_since(&self, repo: RepoId, from: i64) -> Result<Vec<NewLink>, DbError> {
        self.with(|conn| {
            conn.prepare(
                "SELECT l.evidence_id, l.change_id, l.commit_id, CAST(e.tree_id AS TEXT),
                        CAST(l.linked_at AS INTEGER)
                 FROM evidence_links l
                 JOIN evidence e ON e.repo_id = l.repo_id AND e.id = l.evidence_id
                 WHERE l.repo_id = ?1 AND l.linked_at >= ?2",
            )?
            .query_map(params![repo, from], |row| {
                Ok(NewLink {
                    evidence_id: row.get(0)?,
                    change_id: row.get(1)?,
                    commit_id: row.get(2)?,
                    tree_id: row.get(3)?,
                    linked_at: row.get(4)?,
                })
            })?
            .collect()
        })
    }

    /// The provenance records of `repo` recorded at or after `from`.
    pub fn provenance_recorded_since(
        &self,
        repo: RepoId,
        from: i64,
    ) -> Result<Vec<NewProvenance>, DbError> {
        self.with(|conn| {
            conn.prepare(
                "SELECT id, commit_id, change_id, CAST(recorded_at AS INTEGER) FROM provenance
                 WHERE repo_id = ?1 AND recorded_at >= ?2",
            )?
            .query_map(params![repo, from], |row| {
                Ok(NewProvenance {
                    id: row.get(0)?,
                    commit_id: row.get(1)?,
                    change_id: row.get(2)?,
                    recorded_at: row.get(3)?,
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
