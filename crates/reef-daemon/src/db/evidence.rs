//! Queries on `evidence`, `evidence_keys` and `evidence_links` (R3.01, ADR
//! 0055). An evidence row holds the canonical envelope; every other column
//! is an index over its verified payload, written once at insert. Keys are
//! machine-wide; evidence and links are per repository, and are deleted by
//! [`Db::delete_repository`] and by GC's retention (R3.02, ADR 0056), which
//! keeps what live work pins ([`PINNED`]).

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension as _, Row, Transaction, params, params_from_iter};

use super::{Db, DbError, PREFIX_LOOKUP_LIMIT, unique_match};
use crate::model::{RepoId, Timestamp};

/// The length of an evidence id: 64 hex digits, a SHA-256.
pub const EVIDENCE_ID_LEN: usize = 64;

/// The record kind errors name.
const WHAT: &str = "evidence";

/// Evidence objects GC's retention deletes per transaction (R3.02).
const SWEEP_BATCH: usize = 1000;

/// When the evidence row `e` is pinned by live work (R3.02): its tree is a
/// live commit's, or it is linked to a live change. Needs the temporary
/// tables [`Db::create_live_tables`] fills. The artifacts that pinned
/// evidence names are pinned by this condition alone.
pub const LIVE_PINNED: &str = "(e.tree_id IN (SELECT tree_id FROM temp.gc_live_trees)
      OR EXISTS (SELECT 1 FROM evidence_links l
                 WHERE l.repo_id = e.repo_id AND l.evidence_id = e.id
                   AND l.change_id IN (SELECT change_id FROM temp.gc_live_changes)))";

/// When the evidence row `e` is kept by GC's retention: [`LIVE_PINNED`],
/// or a landing used it (R3.13, `landing_evidence`), which keeps it until
/// the repository is forgotten.
pub const PINNED: &str = "(e.tree_id IN (SELECT tree_id FROM temp.gc_live_trees)
      OR EXISTS (SELECT 1 FROM evidence_links l
                 WHERE l.repo_id = e.repo_id AND l.evidence_id = e.id
                   AND l.change_id IN (SELECT change_id FROM temp.gc_live_changes))
      OR EXISTS (SELECT 1 FROM landing_evidence p
                 WHERE p.repo_id = e.repo_id AND p.evidence_id = e.id))";

/// One row of `evidence_keys`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceKeyRow {
    /// SHA-256 of `public_key`, lowercase hex.
    pub id: String,
    /// `ed25519`.
    pub algorithm: String,
    /// The DER `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
    /// When it first signed evidence on this machine.
    pub first_seen_at: Timestamp,
}

/// One row of `evidence`, as inserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRow {
    /// The repository it was added in.
    pub repo_id: RepoId,
    /// SHA-256 of `envelope`, lowercase hex.
    pub id: String,
    /// The canonical envelope.
    pub envelope: Vec<u8>,
    /// Which reader the envelope needs: `reef_evidence::FORMAT`.
    pub format: u32,
    /// The subject's digest key: `gitTree` or `reefTree` (ADR 0128
    /// decision 16). Existing rows keep migration 0056's default, `gitTree`.
    pub digest: String,
    /// The subject's tree.
    pub tree_id: String,
    /// The predicate's `kind`.
    pub kind: String,
    /// `pass`, `fail` or `error`.
    pub result: String,
    /// The predicate's `target`.
    pub target: Option<String>,
    /// The signer's key id.
    pub key_id: String,
    /// The claim's `startedOn`, truncated to the millisecond.
    pub started_at: Timestamp,
    /// The claim's `finishedOn`.
    pub finished_at: Timestamp,
    /// When it was first added in the repository.
    pub added_at: Timestamp,
    /// The adding request's `reef-agent`.
    pub added_by_agent: Option<String>,
    /// The remote token of the adding request (R2.08).
    pub remote_token_id: Option<String>,
    /// The web UI session of the adding request (R3.43).
    pub web_session: Option<String>,
}

/// What [`Db::add_evidence`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddedEvidence {
    /// The object is stored (or was), read back.
    Added {
        /// Whether it was new.
        inserted: Inserted,
        /// The row as stored.
        stored: Box<StoredEvidence>,
    },
    /// Nothing: the signing key already signed another object (R3.43).
    Spent {
        /// That object's repository.
        repo_id: String,
        /// Its id.
        evidence_id: String,
    },
}

/// An evidence row with its key's public key, as reads return it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredEvidence {
    /// The row. Its columns are read leniently: a value of the wrong type,
    /// written behind the daemon, reads as zero or empty rather than
    /// failing the read, since reads take an object's fields from its
    /// verified payload and only compare the columns with it.
    pub row: EvidenceRow,
    /// The DER `SubjectPublicKeyInfo` of `row.key_id`; `None` when no key
    /// row has that id, which reads as an invalid signature.
    pub public_key: Option<Vec<u8>>,
}

/// One row of `evidence_links`: evidence added for a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceLinkRow {
    /// The change, full hex.
    pub change_id: String,
    /// The evidence.
    pub evidence_id: String,
    /// The commit the change's revision resolved to when it was linked.
    pub commit_id: String,
    /// The tree of that commit's parents, merged, as the add read it
    /// (#477): the tree the linked commit's own diff starts at. `None` for
    /// a link written before the column, a landing's pin, or a commit
    /// whose parents merge with a conflict.
    pub base_tree_id: Option<String>,
    /// When.
    pub linked_at: Timestamp,
}

/// The link the add that first stored an object wrote (R3.48, #477): the
/// commit it linked the object to for this change, and that commit's
/// parents' merged tree as the add read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstLink {
    /// The commit the first add named.
    pub commit_id: String,
    /// The tree of its parents, merged; `None` when the link predates the
    /// column or the parents merge with a conflict.
    pub base_tree_id: Option<String>,
}

/// What an insert did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inserted {
    /// The evidence row is new; false when the object was already stored.
    pub created: bool,
}

/// Which evidence of a repository a listing returns: the fields AND, the
/// values within one OR, and an empty list matches everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvidenceFilter {
    /// Only evidence about this tree.
    pub tree_id: Option<String>,
    /// Git ids that name `tree_id` too, by checked pairs (ADR 0128 decision
    /// 16): evidence keyed `gitTree` about one of them is about `tree_id`.
    pub tree_git_ids: Vec<String>,
    /// Only evidence linked to this change.
    pub change_id: Option<String>,
    /// Only these kinds.
    pub kinds: Vec<String>,
    /// Only these results (`pass`, `fail`, `error`).
    pub results: Vec<String>,
    /// Only this target.
    pub target: Option<String>,
    /// Only evidence signed by these keys.
    pub key_ids: Vec<String>,
    /// Only evidence whose key is certified for one of these identities, by
    /// name (R3.03), as the session keys' columns say; reads check the
    /// certificates.
    pub identities: Vec<String>,
    /// Only evidence this executor job accepted (R3.05), by full id.
    pub job_id: Option<String>,
}

const COLUMNS: &str = "e.repo_id, e.id, e.envelope, e.format, e.tree_id, e.kind, e.result, \
     e.target, e.key_id, e.started_at, e.finished_at, e.added_at, e.added_by_agent, \
     e.remote_token_id, k.public_key, e.web_session, e.digest";

/// The evidence rows and their keys: a row whose key is missing still reads.
const FROM: &str = "evidence e LEFT JOIN evidence_keys k ON k.id = e.key_id";

/// Column `idx` as text, whatever was stored: a number as its digits, a
/// blob as lossy UTF-8, NULL as `None`.
pub(super) fn text_at(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get::<_, SqlValue>(idx)? {
        SqlValue::Null => None,
        SqlValue::Integer(n) => Some(n.to_string()),
        SqlValue::Real(x) => Some(x.to_string()),
        SqlValue::Text(text) => Some(text),
        SqlValue::Blob(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
    })
}

/// Column `idx` as an integer; 0 when it holds something else.
pub(super) fn integer_at(row: &Row<'_>, idx: usize) -> rusqlite::Result<i64> {
    Ok(match row.get::<_, SqlValue>(idx)? {
        SqlValue::Integer(n) => n,
        _ => 0,
    })
}

/// Column `idx` as bytes; text as its UTF-8, anything else empty.
pub(super) fn bytes_at(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<Vec<u8>>> {
    Ok(match row.get::<_, SqlValue>(idx)? {
        SqlValue::Blob(bytes) => Some(bytes),
        SqlValue::Text(text) => Some(text.into_bytes()),
        SqlValue::Null => None,
        _ => Some(Vec::new()),
    })
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<StoredEvidence> {
    Ok(StoredEvidence {
        row: EvidenceRow {
            repo_id: row.get(0)?,
            id: text_at(row, 1)?.unwrap_or_default(),
            envelope: bytes_at(row, 2)?.unwrap_or_default(),
            format: u32::try_from(integer_at(row, 3)?).unwrap_or(0),
            tree_id: text_at(row, 4)?.unwrap_or_default(),
            kind: text_at(row, 5)?.unwrap_or_default(),
            result: text_at(row, 6)?.unwrap_or_default(),
            target: text_at(row, 7)?,
            key_id: text_at(row, 8)?.unwrap_or_default(),
            started_at: Timestamp(integer_at(row, 9)?),
            finished_at: Timestamp(integer_at(row, 10)?),
            added_at: Timestamp(integer_at(row, 11)?),
            added_by_agent: text_at(row, 12)?,
            remote_token_id: text_at(row, 13)?,
            web_session: text_at(row, 15)?,
            digest: text_at(row, 16)?.unwrap_or_default(),
        },
        public_key: bytes_at(row, 14)?,
    })
}

/// Stores `row`, signed by `key` and linked by `link`, in `tx`: the key,
/// the evidence and the link each inserted unless already there.
///
/// `key` and `row` come from a verified envelope, so they are what the
/// stored rows must hold. An evidence row already stored keeps its first
/// `added_at`, adder and token, but its envelope and index columns are
/// rewritten from `row` where they differ: re-adding the genuine envelope
/// repairs a row changed behind the daemon. A key row is repaired the same
/// way; its id is the SHA-256 of its public key, so there is one right
/// value. Either way `created` is false.
#[expect(
    clippy::too_many_lines,
    reason = "one key, evidence and link insert/repair path in one transaction"
)]
pub fn insert_evidence_in(
    tx: &Transaction<'_>,
    key: &EvidenceKeyRow,
    row: &EvidenceRow,
    link: Option<&EvidenceLinkRow>,
) -> Result<Inserted, DbError> {
    let key_existed = tx
        .query_row(
            "SELECT 1 FROM evidence_keys WHERE id = ?1",
            [&key.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let changed_key = tx.execute(
        "INSERT INTO evidence_keys(id, algorithm, public_key, first_seen_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET algorithm = excluded.algorithm,
                                       public_key = excluded.public_key
         WHERE evidence_keys.algorithm IS NOT excluded.algorithm
            OR evidence_keys.public_key IS NOT excluded.public_key",
        params![key.id, key.algorithm, key.public_key, key.first_seen_at],
    )?;
    let repaired_key = key_existed && changed_key > 0;
    if repaired_key {
        tracing::warn!(key_id = %key.id, "a stored evidence key differed from its id; repaired");
    }
    let exists = tx
        .query_row(
            "SELECT 1 FROM evidence WHERE repo_id = ?1 AND id = ?2",
            params![row.repo_id, row.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        let repaired = tx.execute(
            "UPDATE evidence SET envelope = ?3, format = ?4, tree_id = ?5, kind = ?6,
                                 result = ?7, target = ?8, key_id = ?9, started_at = ?10,
                                 finished_at = ?11, digest = ?12
             WHERE repo_id = ?1 AND id = ?2
               AND (envelope IS NOT ?3 OR format IS NOT ?4 OR tree_id IS NOT ?5
                    OR kind IS NOT ?6 OR result IS NOT ?7 OR target IS NOT ?8
                    OR key_id IS NOT ?9 OR started_at IS NOT ?10 OR finished_at IS NOT ?11
                    OR digest IS NOT ?12)",
            params![
                row.repo_id,
                row.id,
                row.envelope,
                row.format,
                row.tree_id,
                row.kind,
                row.result,
                row.target,
                row.key_id,
                row.started_at,
                row.finished_at,
                row.digest,
            ],
        )?;
        if repaired > 0 {
            tracing::warn!(
                evidence_id = %row.id,
                "a stored evidence row differed from the verified envelope; repaired"
            );
        }
    } else {
        tx.execute(
            "INSERT INTO evidence(repo_id, id, envelope, format, tree_id, kind, result, target,
                                  key_id, started_at, finished_at, added_at, added_by_agent,
                                  remote_token_id, web_session, digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                row.repo_id,
                row.id,
                row.envelope,
                row.format,
                row.tree_id,
                row.kind,
                row.result,
                row.target,
                row.key_id,
                row.started_at,
                row.finished_at,
                row.added_at,
                row.added_by_agent,
                row.remote_token_id,
                row.web_session,
                row.digest,
            ],
        )?;
    }
    if let Some(link) = link {
        tx.execute(
            "INSERT INTO evidence_links(repo_id, change_id, evidence_id, commit_id, base_tree_id,
                                        linked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
            params![
                row.repo_id,
                link.change_id,
                link.evidence_id,
                link.commit_id,
                link.base_tree_id,
                link.linked_at
            ],
        )?;
    }
    Ok(Inserted { created: !exists })
}

/// The artifact digests the payload of the stored envelope `envelope`
/// names, without checking its signature: `None` when the envelope or its
/// payload does not parse as Reef evidence (R3.02's backfill).
pub(super) fn payload_artifacts(envelope: &[u8]) -> Option<Vec<String>> {
    let envelope: reef_evidence::Envelope = serde_json::from_slice(envelope).ok()?;
    let statement: reef_evidence::Statement =
        serde_json::from_slice(&envelope.payload_bytes()?).ok()?;
    let index = reef_evidence::verify::index_of(&statement).ok()?;
    Some(index.artifacts.into_iter().map(|a| a.sha256).collect())
}

/// The evidence `id` of `repo` in `tx`, with its key.
/// [`insert_evidence_in`] and the index of the artifacts its payload names
/// (`artifacts`, digests; R3.02): the insert `AddEvidence` and an executor
/// job's acceptance (R3.05) share.
pub fn add_evidence_in(
    tx: &Transaction<'_>,
    key: &EvidenceKeyRow,
    row: &EvidenceRow,
    link: Option<&EvidenceLinkRow>,
    artifacts: &[String],
    witness: Option<&crate::evidence::witness::WitnessRow>,
) -> Result<Inserted, DbError> {
    let inserted = insert_evidence_in(tx, key, row, link)?;
    super::artifacts::index_artifacts_in(tx, row.repo_id, &row.id, artifacts, row.added_at)?;
    if inserted.created
        && let Some(witness) = witness
    {
        crate::evidence::witness::insert_in(tx, row.repo_id, &row.id, witness)?;
    }
    Ok(inserted)
}

fn evidence_in(
    tx: &Transaction<'_>,
    repo: RepoId,
    id: &str,
) -> Result<Option<StoredEvidence>, DbError> {
    Ok(tx
        .query_row(
            &format!("SELECT {COLUMNS} FROM {FROM} WHERE e.repo_id = ?1 AND e.id = ?2"),
            params![repo, id],
            from_row,
        )
        .optional()?)
}

impl Db {
    /// [`insert_evidence_in`] in its own transaction.
    pub fn insert_evidence(
        &self,
        key: &EvidenceKeyRow,
        row: &EvidenceRow,
        link: Option<&EvidenceLinkRow>,
    ) -> Result<Inserted, DbError> {
        self.in_transaction(|tx| insert_evidence_in(tx, key, row, link))
    }

    /// [`insert_evidence_in`] and the index of the artifacts its payload
    /// names (`artifacts`, digests; R3.02), in one transaction, which also
    /// reads the row back: a GC deleting it meanwhile can neither split the
    /// add nor make its answer fail.
    ///
    /// With `spend`, the signing key signs this one object (R3.43): its
    /// session key row is marked spent by it in the same transaction, and
    /// a key already spent by another object adds nothing and returns
    /// [`AddedEvidence::Spent`] with that object's repository and id.
    pub fn add_evidence(
        &self,
        key: &EvidenceKeyRow,
        row: &EvidenceRow,
        link: Option<&EvidenceLinkRow>,
        artifacts: &[String],
        spend: bool,
        witness: Option<&crate::evidence::witness::WitnessRow>,
    ) -> Result<AddedEvidence, DbError> {
        self.in_transaction(|tx| {
            if spend {
                let marked = tx.execute(
                    "UPDATE session_keys SET spent_repo_id = ?2, spent_evidence_id = ?3
                     WHERE key_id = ?1
                       AND (spent_evidence_id IS NULL
                            OR (spent_repo_id = ?2 AND spent_evidence_id = ?3))",
                    params![key.id, row.repo_id, row.id],
                )?;
                if marked == 0 {
                    let by: Option<(String, String)> = tx
                        .query_row(
                            "SELECT spent_repo_id, spent_evidence_id FROM session_keys
                             WHERE key_id = ?1",
                            [&key.id],
                            |found| {
                                Ok((
                                    text_at(found, 0)?.unwrap_or_default(),
                                    text_at(found, 1)?.unwrap_or_default(),
                                ))
                            },
                        )
                        .optional()?;
                    let (repo_id, evidence_id) = by.unwrap_or_default();
                    return Ok(AddedEvidence::Spent {
                        repo_id,
                        evidence_id,
                    });
                }
            }
            let inserted = add_evidence_in(tx, key, row, link, artifacts, witness)?;
            let stored =
                evidence_in(tx, row.repo_id, &row.id)?.ok_or_else(|| DbError::NotFound {
                    what: WHAT,
                    id: row.id.clone(),
                })?;
            Ok(AddedEvidence::Added {
                inserted,
                stored: Box::new(stored),
            })
        })
    }

    /// Fills GC's temporary tables of live work (R3.02), replacing what
    /// they held: `temp.gc_live_trees`, `temp.gc_live_changes`, and an
    /// empty `temp.gc_doomed`. They live on the connection until
    /// [`Db::drop_live_tables`].
    pub fn create_live_tables<'a>(
        &self,
        trees: impl IntoIterator<Item = &'a String>,
        changes: impl IntoIterator<Item = &'a String>,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            tx.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS gc_live_trees(tree_id TEXT PRIMARY KEY) WITHOUT ROWID;
                 CREATE TEMP TABLE IF NOT EXISTS gc_live_changes(change_id TEXT PRIMARY KEY) WITHOUT ROWID;
                 CREATE TEMP TABLE IF NOT EXISTS gc_doomed(id TEXT PRIMARY KEY) WITHOUT ROWID;
                 DELETE FROM temp.gc_live_trees;
                 DELETE FROM temp.gc_live_changes;
                 DELETE FROM temp.gc_doomed;",
            )?;
            let mut tree = tx.prepare(
                "INSERT INTO temp.gc_live_trees(tree_id) VALUES (?1) ON CONFLICT DO NOTHING",
            )?;
            for id in trees {
                tree.execute([id])?;
            }
            let mut change = tx.prepare(
                "INSERT INTO temp.gc_live_changes(change_id) VALUES (?1) ON CONFLICT DO NOTHING",
            )?;
            for id in changes {
                change.execute([id])?;
            }
            Ok(())
        })
    }

    /// Drops GC's temporary tables.
    pub fn drop_live_tables(&self) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute_batch(
                "DROP TABLE IF EXISTS temp.gc_live_trees;
                 DROP TABLE IF EXISTS temp.gc_live_changes;
                 DROP TABLE IF EXISTS temp.gc_doomed;",
            )
        })
    }

    /// Records in `temp.gc_doomed` the evidence of `repo` GC's retention
    /// deletes: added before `before` and not [`PINNED`]. Returns how many.
    pub fn doom_evidence(&self, repo: RepoId, before: Timestamp) -> Result<u64, DbError> {
        self.in_transaction(|tx| {
            tx.execute("DELETE FROM temp.gc_doomed", [])?;
            let doomed = tx.execute(
                &format!(
                    "INSERT INTO temp.gc_doomed(id)
                     SELECT e.id FROM evidence e
                     WHERE e.repo_id = ?1 AND e.added_at < ?2 AND NOT {PINNED}"
                ),
                params![repo, before],
            )?;
            Ok(u64::try_from(doomed).unwrap_or(u64::MAX))
        })
    }

    /// Deletes the evidence in `temp.gc_doomed`, with its links and
    /// artifact index rows, 1,000 objects per transaction, each
    /// checked again (added before `before`, not pinned) in its
    /// transaction; then empties `temp.gc_doomed`. Returns how many went.
    pub fn delete_doomed_evidence(&self, repo: RepoId, before: Timestamp) -> Result<u64, DbError> {
        let mut deleted = 0u64;
        loop {
            let batch = self.in_transaction(|tx| {
                let ids: Vec<String> = {
                    let mut stmt = tx.prepare(&format!(
                        "SELECT e.id FROM temp.gc_doomed d
                         JOIN evidence e ON e.repo_id = ?1 AND e.id = d.id
                         WHERE e.added_at < ?2 AND NOT {PINNED}
                         LIMIT {SWEEP_BATCH}"
                    ))?;
                    stmt.query_map(params![repo, before], |row| row.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                let mut artifacts = tx.prepare_cached(
                    "DELETE FROM evidence_artifacts WHERE repo_id = ?1 AND evidence_id = ?2",
                )?;
                let mut links = tx.prepare_cached(
                    "DELETE FROM evidence_links WHERE repo_id = ?1 AND evidence_id = ?2",
                )?;
                let mut evidence =
                    tx.prepare_cached("DELETE FROM evidence WHERE repo_id = ?1 AND id = ?2")?;
                let mut witnesses = tx.prepare_cached(
                    "DELETE FROM attestation_witnesses
                     WHERE repo_id = ?1 AND attestation_id = ?2",
                )?;
                let mut doomed = tx.prepare_cached("DELETE FROM temp.gc_doomed WHERE id = ?1")?;
                for id in &ids {
                    artifacts.execute(params![repo, id])?;
                    links.execute(params![repo, id])?;
                    evidence.execute(params![repo, id])?;
                    witnesses.execute(params![repo, id])?;
                    doomed.execute([id])?;
                }
                Ok(ids.len())
            })?;
            deleted += u64::try_from(batch).unwrap_or(u64::MAX);
            if batch < SWEEP_BATCH {
                break;
            }
        }
        self.with(|conn| conn.execute("DELETE FROM temp.gc_doomed", []).map(drop))?;
        Ok(deleted)
    }

    /// The evidence of `repo` whose id starts with `prefix` (4 to 64 hex
    /// digits, either case). [`DbError::InvalidPrefix`] for another
    /// prefix, [`DbError::NotFound`] when none matches,
    /// [`DbError::Ambiguous`] when several do. The lookup is a range of the
    /// primary key, as the other tables' are.
    pub fn evidence_by_prefix(
        &self,
        repo: RepoId,
        prefix: &str,
    ) -> Result<StoredEvidence, DbError> {
        let pattern = format!(
            "{}*",
            super::normalize_prefix_up_to(WHAT, prefix, EVIDENCE_ID_LEN)?
        );
        let matches = self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM {FROM}
                 WHERE e.repo_id = ?1 AND e.id GLOB ?2
                 ORDER BY e.id LIMIT {PREFIX_LOOKUP_LIMIT}"
            ))?;
            stmt.query_map(params![repo, pattern], from_row)?.collect()
        })?;
        unique_match(WHAT, prefix, matches, |found| found.row.id.clone())
    }

    /// The evidence of `repo` with the full id `id`, if stored.
    pub fn evidence_by_id(
        &self,
        repo: RepoId,
        id: &str,
    ) -> Result<Option<StoredEvidence>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM {FROM} WHERE e.repo_id = ?1 AND e.id = ?2"),
                params![repo, id],
                from_row,
            )
            .optional()
        })
    }

    /// The git tree ids `repo`'s `gitTree` evidence names.
    pub fn git_tree_ids(&self, repo: RepoId) -> Result<Vec<String>, DbError> {
        self.with(|conn| {
            conn.prepare(
                "SELECT DISTINCT tree_id FROM evidence WHERE repo_id = ?1 AND digest = 'gitTree'",
            )?
            .query_map(params![repo], |row| row.get(0))?
            .collect()
        })
    }

    /// At most `limit` of `repo`'s evidence matching `filter`, newest added
    /// first (then by id), after `cursor` (the `(added_at, id)` of the last
    /// one of the previous page).
    pub fn list_evidence(
        &self,
        repo: RepoId,
        filter: &EvidenceFilter,
        cursor: Option<(Timestamp, &str)>,
        limit: usize,
    ) -> Result<Vec<StoredEvidence>, DbError> {
        let mut sql = format!("SELECT {COLUMNS} FROM {FROM} WHERE e.repo_id = ?");
        let mut values: Vec<SqlValue> = vec![SqlValue::Text(repo.as_hex())];
        let text = |value: &str| SqlValue::Text(value.to_owned());
        if let Some(tree) = &filter.tree_id {
            if filter.tree_git_ids.is_empty() {
                sql.push_str(" AND e.tree_id = ?");
                values.push(text(tree));
            } else {
                sql.push_str(" AND e.tree_id IN (?");
                values.push(text(tree));
                for old in &filter.tree_git_ids {
                    sql.push_str(", ?");
                    values.push(text(old));
                }
                sql.push_str(") AND (e.tree_id = ? OR e.digest = 'gitTree')");
                values.push(text(tree));
            }
        }
        if let Some(change) = &filter.change_id {
            sql.push_str(
                " AND e.id IN (SELECT evidence_id FROM evidence_links
                               WHERE repo_id = e.repo_id AND change_id = ?)",
            );
            values.push(text(change));
        }
        if let Some(job) = &filter.job_id {
            sql.push_str(
                " AND e.id IN (SELECT evidence_id FROM job_evidence
                               WHERE repo_id = e.repo_id AND job_id = ?)",
            );
            values.push(text(job));
        }
        if let Some(target) = &filter.target {
            sql.push_str(" AND e.target = ?");
            values.push(text(target));
        }
        for (column, wanted) in [
            ("e.kind", &filter.kinds),
            ("e.result", &filter.results),
            ("e.key_id", &filter.key_ids),
        ] {
            if wanted.is_empty() {
                continue;
            }
            sql.push_str(" AND ");
            sql.push_str(column);
            sql.push_str(" IN (");
            sql.push_str(&vec!["?"; wanted.len()].join(", "));
            sql.push(')');
            values.extend(wanted.iter().map(|value| text(value)));
        }
        if !filter.identities.is_empty() {
            sql.push_str(
                " AND e.key_id IN (SELECT k.key_id FROM session_keys k
                                   JOIN identities i ON i.id = k.identity_id
                                   WHERE i.name IN (",
            );
            sql.push_str(&vec!["?"; filter.identities.len()].join(", "));
            sql.push_str("))");
            values.extend(filter.identities.iter().map(|name| text(name)));
        }
        if let Some((at, id)) = cursor {
            sql.push_str(" AND (e.added_at < ? OR (e.added_at = ? AND e.id > ?))");
            values.extend([SqlValue::Integer(at.0), SqlValue::Integer(at.0), text(id)]);
        }
        sql.push_str(" ORDER BY e.added_at DESC, e.id LIMIT ?");
        values.push(SqlValue::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        self.with(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(values), from_row)?
                .collect()
        })
    }

    /// The changes each of `ids` was added for, oldest link first, in
    /// `repo`; ids without a link are absent.
    pub fn links_of(
        &self,
        repo: RepoId,
        ids: &[&str],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, DbError> {
        let mut links: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(links);
        }
        self.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT evidence_id, change_id FROM evidence_links
                 WHERE repo_id = ?1 AND evidence_id = ?2 ORDER BY linked_at, change_id",
            )?;
            for id in ids {
                let rows = stmt.query_map(params![repo, id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                for found in rows {
                    let (evidence, change) = found?;
                    links.entry(evidence).or_default().push(change);
                }
            }
            Ok(())
        })?;
        Ok(links)
    }

    /// The commit each of `ids` is linked to for `change` by the add that
    /// first stored it (R3.48): that link's `linked_at` is the evidence's
    /// `added_at`, since one transaction writes both. A link a later add
    /// wrote, for this change or another, is the later adder's word, and
    /// is absent, as is evidence first stored with no change.
    pub fn first_add_links(
        &self,
        repo: RepoId,
        change: &str,
        ids: &[&str],
    ) -> Result<std::collections::HashMap<String, FirstLink>, DbError> {
        let mut links = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(links);
        }
        self.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT l.commit_id, l.base_tree_id FROM evidence_links l
                 JOIN evidence e ON e.repo_id = l.repo_id AND e.id = l.evidence_id
                 WHERE l.repo_id = ?1 AND l.change_id = ?2 AND l.evidence_id = ?3
                   AND l.linked_at = e.added_at",
            )?;
            for id in ids {
                if let Some(link) = stmt
                    .query_row(params![repo, change, id], |row| {
                        Ok(FirstLink {
                            commit_id: row.get(0)?,
                            base_tree_id: row.get(1)?,
                        })
                    })
                    .optional()?
                {
                    links.insert((*id).to_owned(), link);
                }
            }
            Ok(())
        })?;
        Ok(links)
    }

    /// The key with this id, if it has signed evidence here.
    pub fn evidence_key(&self, id: &str) -> Result<Option<EvidenceKeyRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                "SELECT id, algorithm, public_key, first_seen_at FROM evidence_keys WHERE id = ?1",
                [id],
                |row| {
                    Ok(EvidenceKeyRow {
                        id: row.get(0)?,
                        algorithm: row.get(1)?,
                        public_key: row.get(2)?,
                        first_seen_at: row.get(3)?,
                    })
                },
            )
            .optional()
        })
    }

    /// How many rows `evidence`, `evidence_links` and `evidence_keys` have,
    /// in all repositories.
    pub fn evidence_counts(&self) -> Result<(u64, u64, u64), DbError> {
        self.with(|conn| {
            let count = |table: &str| {
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map(|n| u64::try_from(n).unwrap_or_default())
            };
            Ok((
                count("evidence")?,
                count("evidence_links")?,
                count("evidence_keys")?,
            ))
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::repositories::tests::repo;

    pub(crate) fn key(id: &str) -> EvidenceKeyRow {
        EvidenceKeyRow {
            id: id.to_owned(),
            algorithm: "ed25519".into(),
            public_key: vec![1, 2, 3],
            first_seen_at: Timestamp(1),
        }
    }

    pub(crate) fn row(repo_id: RepoId, id: &str, added_at: i64) -> EvidenceRow {
        EvidenceRow {
            repo_id,
            id: id.to_owned(),
            envelope: b"{}".to_vec(),
            format: 1,
            digest: "gitTree".into(),
            tree_id: "t1".into(),
            kind: "test".into(),
            result: "pass".into(),
            target: None,
            key_id: "k1".into(),
            started_at: Timestamp(10),
            finished_at: Timestamp(20),
            added_at: Timestamp(added_at),
            added_by_agent: Some("agent".into()),
            remote_token_id: None,
            web_session: None,
        }
    }

    #[test]
    fn insert_is_idempotent_and_links_once() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let link = EvidenceLinkRow {
            change_id: "c1".into(),
            evidence_id: "e1".into(),
            commit_id: "d1".into(),
            base_tree_id: Some("t1".into()),
            linked_at: Timestamp(5),
        };
        let first = db
            .insert_evidence(&key("k1"), &row(record.id, "e1", 100), Some(&link))
            .unwrap();
        assert!(first.created);
        let again = db
            .insert_evidence(&key("k1"), &row(record.id, "e1", 200), Some(&link))
            .unwrap();
        assert!(!again.created);
        assert_eq!(db.evidence_counts().unwrap(), (1, 1, 1));
        let found = db.evidence_by_id(record.id, "e1").unwrap().unwrap();
        assert_eq!(found.row.added_at, Timestamp(100), "the first add is kept");
        assert_eq!(found.public_key, Some(vec![1, 2, 3]));
        assert_eq!(
            db.links_of(record.id, &["e1", "e2"]).unwrap(),
            [("e1".to_owned(), vec!["c1".to_owned()])].into()
        );
    }

    // R3.48 review round 2: only the link the first add wrote names the
    // commit a sign-off counts through.
    #[test]
    fn a_first_add_link_is_the_one_written_with_the_evidence() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let link = |change: &str, evidence: &str, commit: &str, base: Option<&str>, at: i64| {
            EvidenceLinkRow {
                change_id: change.into(),
                evidence_id: evidence.into(),
                commit_id: commit.into(),
                base_tree_id: base.map(str::to_owned),
                linked_at: Timestamp(at),
            }
        };
        let add = |id: &str, at: i64, with: Option<EvidenceLinkRow>| {
            db.insert_evidence(&key("k1"), &row(record.id, id, at), with.as_ref())
                .unwrap();
        };
        add("e1", 100, Some(link("c1", "e1", "d1", Some("t1"), 100)));
        add("e1", 200, Some(link("c1", "e1", "d2", Some("t2"), 200)));
        add("e1", 300, Some(link("c2", "e1", "d3", None, 300)));
        add("e2", 100, None);
        add("e2", 400, Some(link("c1", "e2", "d4", None, 400)));
        let first = |change: &str| {
            db.first_add_links(record.id, change, &["e1", "e2"])
                .unwrap()
        };
        assert_eq!(
            first("c1"),
            [(
                "e1".to_owned(),
                FirstLink {
                    commit_id: "d1".to_owned(),
                    base_tree_id: Some("t1".to_owned())
                }
            )]
            .into()
        );
        assert_eq!(first("c2"), std::collections::HashMap::new());
        assert_eq!(
            db.first_add_links(record.id, "c1", &[]).unwrap(),
            std::collections::HashMap::new()
        );
    }

    // #477: a link records the tree the linked commit's own diff starts
    // at, and a link written without one reads back as before.
    #[test]
    fn a_link_records_its_base() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let with = EvidenceLinkRow {
            change_id: "c1".into(),
            evidence_id: "e1".into(),
            commit_id: "d1".into(),
            base_tree_id: Some("t1".into()),
            linked_at: Timestamp(100),
        };
        let without = EvidenceLinkRow {
            change_id: "c1".into(),
            evidence_id: "e2".into(),
            commit_id: "d2".into(),
            base_tree_id: None,
            linked_at: Timestamp(100),
        };
        db.insert_evidence(&key("k1"), &row(record.id, "e1", 100), Some(&with))
            .unwrap();
        db.insert_evidence(&key("k1"), &row(record.id, "e2", 100), Some(&without))
            .unwrap();
        let links = db.first_add_links(record.id, "c1", &["e1", "e2"]).unwrap();
        assert_eq!(
            links["e1"],
            FirstLink {
                commit_id: "d1".to_owned(),
                base_tree_id: Some("t1".to_owned())
            }
        );
        assert_eq!(
            links["e2"],
            FirstLink {
                commit_id: "d2".to_owned(),
                base_tree_id: None
            }
        );
    }

    // R3.43 test 7: a passkey-approved key signs one evidence object. The
    // same object again is an idempotent add; another, in any repository,
    // adds nothing and names the one the key signed.
    #[test]
    fn a_spent_key_signs_nothing_else() {
        let db = Db::open_in_memory().unwrap();
        let first_repo = repo("aaaa000000000001", "/src/app");
        let second_repo = repo("aaaa000000000002", "/src/mirror");
        db.insert_repository(&first_repo).unwrap();
        db.insert_repository(&second_repo).unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO identities(id, name, kind, created_at) VALUES ('idn_1', 'alice', 'person', 1);
                 INSERT INTO identity_authorities(id, algorithm, public_key, host, created_at)
                   VALUES ('a1', 'ed25519', x'00', 'host', 1);
                 INSERT INTO sessions(id, identity_id, actor, created_at, channel)
                   VALUES ('ses_1', 'idn_1', 'human', 1, 'web');
                 INSERT INTO session_keys(key_id, session_id, identity_id, authority_id, actor,
                     presence, custody, certificate, not_before, not_after, issued_at)
                   VALUES ('k1', 'ses_1', 'idn_1', 'a1', 'human', 'user_verified', 'client',
                     x'00', 1, 2, 1);",
            )
        })
        .unwrap();
        let add = |repo_id, id: &str| {
            db.add_evidence(&key("k1"), &row(repo_id, id, 100), None, &[], true, None)
                .unwrap()
        };
        assert!(matches!(
            add(first_repo.id, "e1"),
            AddedEvidence::Added { inserted, .. } if inserted.created
        ));
        assert!(matches!(
            add(first_repo.id, "e1"),
            AddedEvidence::Added { inserted, .. } if !inserted.created
        ));
        for (repo_id, id) in [(first_repo.id, "e2"), (second_repo.id, "e1")] {
            assert_eq!(
                add(repo_id, id),
                AddedEvidence::Spent {
                    repo_id: "aaaa000000000001".to_owned(),
                    evidence_id: "e1".to_owned(),
                },
                "{repo_id} {id}"
            );
        }
        assert_eq!(db.evidence_counts().unwrap().0, 1);
    }

    // R3.01 review F6: re-adding a verified row over a changed one repairs
    // it, and a row whose key is missing or whose times are not integers
    // still reads.
    #[test]
    fn changed_rows_read_and_are_repaired() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let genuine = row(record.id, "e1", 100);
        db.insert_evidence(&key("k1"), &genuine, None).unwrap();
        db.with(|conn| {
            conn.execute(
                "UPDATE evidence SET result = 'fail', kind = 'build', started_at = 'soon'",
                [],
            )?;
            conn.execute("UPDATE evidence_keys SET public_key = x'00'", [])
        })
        .unwrap();
        let changed = db.evidence_by_id(record.id, "e1").unwrap().unwrap();
        assert_eq!(changed.row.kind, "build");
        assert_eq!(changed.row.started_at, Timestamp(0), "read leniently");
        let again = db.insert_evidence(&key("k1"), &genuine, None).unwrap();
        assert!(!again.created);
        let repaired = db.evidence_by_id(record.id, "e1").unwrap().unwrap();
        assert_eq!(repaired.row, genuine);
        assert_eq!(repaired.public_key, Some(vec![1, 2, 3]));
        // A key id that names no key still lists, with no key.
        db.with(|conn| {
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF; UPDATE evidence SET key_id = 'gone'; PRAGMA foreign_keys = ON;",
            )
        })
        .unwrap();
        let listed = db
            .list_evidence(record.id, &EvidenceFilter::default(), None, 10)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].public_key, None);
    }

    // R3.01 review F5: a prefix lookup searches the primary key; it does
    // not scan the repository's rows.
    #[test]
    fn prefix_lookups_use_the_key() {
        let db = Db::open_in_memory().unwrap();
        let plan: Vec<String> = db
            .with(|conn| {
                let mut stmt = conn.prepare(&format!(
                    "EXPLAIN QUERY PLAN SELECT {COLUMNS} FROM {FROM}
                     WHERE e.repo_id = ?1 AND e.id GLOB ?2"
                ))?;
                stmt.query_map(params!["r", "abcd*"], |row| row.get::<_, String>(3))?
                    .collect()
            })
            .unwrap();
        let first = &plan[0];
        assert!(
            first.contains("SEARCH e USING PRIMARY KEY (repo_id=? AND id>? AND id<?)"),
            "{plan:?}"
        );
    }

    #[test]
    fn prefixes_find_one_or_say_which() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        for id in ["abcd01", "abcd02", "ffff01"] {
            db.insert_evidence(&key("k1"), &row(record.id, id, 1), None)
                .unwrap();
        }
        assert_eq!(
            db.evidence_by_prefix(record.id, "ffff").unwrap().row.id,
            "ffff01"
        );
        let error = db.evidence_by_prefix(record.id, "abcd").unwrap_err();
        assert!(
            matches!(&error, DbError::Ambiguous { candidates, .. } if candidates.len() == 2),
            "{error:?}"
        );
        let other = "aaaa000000000002".parse().unwrap();
        assert!(matches!(
            db.evidence_by_prefix(other, "ffff"),
            Err(DbError::NotFound { .. })
        ));
    }

    #[test]
    fn listings_filter_and_page_newest_first() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        for n in 0..10_i64 {
            let mut evidence = row(record.id, &format!("e{n:02}"), 100 + n / 2);
            evidence.kind = if n % 2 == 0 { "test" } else { "lint" }.into();
            evidence.result = if n < 5 { "pass" } else { "fail" }.into();
            db.insert_evidence(&key("k1"), &evidence, None).unwrap();
        }
        let all = EvidenceFilter::default();
        let mut seen = Vec::new();
        let mut cursor: Option<(Timestamp, String)> = None;
        loop {
            let page = db
                .list_evidence(
                    record.id,
                    &all,
                    cursor.as_ref().map(|(at, id)| (*at, id.as_str())),
                    3,
                )
                .unwrap();
            let Some(last) = page.last() else { break };
            cursor = Some((last.row.added_at, last.row.id.clone()));
            seen.extend(page.into_iter().map(|found| found.row.id));
        }
        assert_eq!(
            seen,
            [
                "e08", "e09", "e06", "e07", "e04", "e05", "e02", "e03", "e00", "e01"
            ]
        );
        let tests_failed = EvidenceFilter {
            kinds: vec!["test".into()],
            results: vec!["fail".into()],
            ..EvidenceFilter::default()
        };
        let ids: Vec<String> = db
            .list_evidence(record.id, &tests_failed, None, 100)
            .unwrap()
            .into_iter()
            .map(|found| found.row.id)
            .collect();
        assert_eq!(ids, ["e08", "e06"]);
    }

    /// An old tree id counts only for `gitTree` evidence: another kind of digest under the
    /// same text names something else (ADR 0128 decision 16).
    #[test]
    fn an_old_tree_id_names_git_tree_evidence_only() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        for (id, digest) in [("e1", "gitTree"), ("e2", "reefTree")] {
            let mut evidence = row(record.id, id, 100);
            digest.clone_into(&mut evidence.digest);
            db.insert_evidence(&key("k1"), &evidence, None).unwrap();
        }
        let filter = EvidenceFilter {
            tree_id: Some("now".into()),
            tree_git_ids: vec!["t1".into()],
            ..EvidenceFilter::default()
        };
        let ids: Vec<String> = db
            .list_evidence(record.id, &filter, None, 100)
            .unwrap()
            .into_iter()
            .map(|found| found.row.id)
            .collect();
        assert_eq!(ids, ["e1"]);
    }
}
