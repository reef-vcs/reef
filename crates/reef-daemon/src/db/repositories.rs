//! Queries on `repositories`.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension as _, Row, Transaction, params};

use super::{Db, DbError, PREFIX_LOOKUP_LIMIT, normalize_prefix, path_text, unique_match};
use crate::model::{RepoId, RepositoryRecord};

const WHAT: &str = "repository";

const COLUMNS: &str = "id, root, jj_repo_path, colocated, registered_at, tracked_files";

fn from_row(row: &Row<'_>) -> rusqlite::Result<RepositoryRecord> {
    Ok(RepositoryRecord {
        id: row.get(0)?,
        root: PathBuf::from(row.get::<_, String>(1)?),
        jj_repo_path: PathBuf::from(row.get::<_, String>(2)?),
        colocated: row.get(3)?,
        registered_at: row.get(4)?,
        tracked_files: row
            .get::<_, Option<i64>>(5)?
            .map(|count| u64::try_from(count).unwrap_or(0)),
    })
}

/// A count as SQLite stores it, saturating.
fn count_sql(count: Option<u64>) -> Option<i64> {
    count.map(|count| i64::try_from(count).unwrap_or(i64::MAX))
}

impl Db {
    /// Registers a repository. [`DbError::AlreadyExists`] if its root or id
    /// is already registered.
    pub fn insert_repository(&self, r: &RepositoryRecord) -> Result<(), DbError> {
        self.insert_repository_then(r, || {})
    }

    /// [`Db::insert_repository`], running `committed` before any other call
    /// can read the row. `committed` must not call a `Db` method.
    pub(crate) fn insert_repository_then(
        &self,
        r: &RepositoryRecord,
        committed: impl FnOnce(),
    ) -> Result<(), DbError> {
        let root = path_text(&r.root)?;
        let jj_repo_path = path_text(&r.jj_repo_path)?;
        let insert = |tx: &Transaction<'_>| {
            let taken = |sql: &str, value: &str| {
                tx.query_row(sql, [value], |_| Ok(()))
                    .optional()
                    .map(|found| found.is_some())
            };
            if taken("SELECT 1 FROM repositories WHERE root = ?1", root)? {
                return Err(DbError::AlreadyExists {
                    what: WHAT,
                    id: root.to_owned(),
                });
            }
            if taken("SELECT 1 FROM repositories WHERE id = ?1", &r.id.as_hex())? {
                return Err(DbError::AlreadyExists {
                    what: WHAT,
                    id: r.id.as_hex(),
                });
            }
            tx.execute(
                "INSERT INTO repositories(id, root, jj_repo_path, colocated, registered_at,
                                          tracked_files)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    r.id,
                    root,
                    jj_repo_path,
                    r.colocated,
                    r.registered_at,
                    count_sql(r.tracked_files)
                ],
            )?;
            Ok(())
        };
        self.in_transaction_then(insert, committed)
    }

    /// Records the repository's tracked file count (R1.14).
    pub fn set_repository_tracked_files(&self, id: RepoId, count: u64) -> Result<(), DbError> {
        let changed = self.with(|conn| {
            conn.execute(
                "UPDATE repositories SET tracked_files = ?2 WHERE id = ?1",
                params![id, count_sql(Some(count))],
            )
        })?;
        if changed == 0 {
            return Err(DbError::NotFound {
                what: WHAT,
                id: id.as_hex(),
            });
        }
        Ok(())
    }

    /// Moves a repository to `root` with its `.jj/repo` at `jj_repo_path`
    /// (both canonical): a restore to a new root (R1.18).
    pub fn set_repository_paths(
        &self,
        id: RepoId,
        root: &Path,
        jj_repo_path: &Path,
    ) -> Result<(), DbError> {
        let (root, jj_repo_path) = (path_text(root)?, path_text(jj_repo_path)?);
        let changed = self.with(|conn| {
            conn.execute(
                "UPDATE repositories SET root = ?2, jj_repo_path = ?3 WHERE id = ?1",
                params![id, root, jj_repo_path],
            )
        })?;
        if changed == 0 {
            return Err(DbError::NotFound {
                what: WHAT,
                id: id.as_hex(),
            });
        }
        Ok(())
    }

    /// The repository with this id.
    pub fn repository(&self, id: RepoId) -> Result<RepositoryRecord, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM repositories WHERE id = ?1"),
                [id],
                from_row,
            )
            .optional()
        })?
        .ok_or_else(|| DbError::NotFound {
            what: WHAT,
            id: id.as_hex(),
        })
    }

    /// The one repository whose id starts with `prefix` (at least four hex
    /// characters, either case).
    pub fn repository_by_prefix(&self, prefix: &str) -> Result<RepositoryRecord, DbError> {
        let pattern = format!("{}*", normalize_prefix(WHAT, prefix)?);
        let matches = self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM repositories WHERE id GLOB ?1 ORDER BY id LIMIT {PREFIX_LOOKUP_LIMIT}"
            ))?;
            stmt.query_map([pattern], from_row)?.collect()
        })?;
        unique_match(WHAT, prefix, matches, |record| record.id.as_hex())
    }

    /// The registered repository whose root contains `path`, comparing whole
    /// path components; the longest root wins when roots nest. `path` is
    /// compared as given, so the caller canonicalizes it.
    pub fn repository_containing(&self, path: &Path) -> Result<Option<RepositoryRecord>, DbError> {
        Ok(self
            .repositories()?
            .into_iter()
            .filter(|repo| path.starts_with(&repo.root))
            .max_by_key(|repo| repo.root.components().count()))
    }

    /// Every registered repository, oldest registration first.
    pub fn repositories(&self) -> Result<Vec<RepositoryRecord>, DbError> {
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM repositories ORDER BY registered_at, id"
            ))?;
            stmt.query_map([], from_row)?.collect()
        })
    }

    /// Forgets a repository with its workspace and lease rows, which the
    /// foreign keys require, its base cache rows, whose directories go
    /// with the repository's state directory, and its evidence and evidence
    /// links (R3.01; the keys that signed them stay, machine-wide), and its
    /// artifact index rows (R3.02), whose files go with the repository's
    /// state directory. Its `reclaims` rows are kept:
    /// they are the audit log R1.17 keeps, and `reclaims.repo_id` has no
    /// foreign key.
    /// [`DbError::Conflict`] while any of its workspaces is `active` or
    /// `releasing`, since those still have a directory on disk.
    pub fn delete_repository(&self, id: RepoId) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            let exists = tx
                .query_row("SELECT 1 FROM repositories WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .is_some();
            if !exists {
                return Err(DbError::NotFound {
                    what: WHAT,
                    id: id.as_hex(),
                });
            }
            let live: i64 = tx.query_row(
                "SELECT count(*) FROM workspaces
                 WHERE repo_id = ?1 AND state IN ('active', 'releasing')",
                [id],
                |row| row.get(0),
            )?;
            if live > 0 {
                return Err(DbError::Conflict {
                    what: WHAT,
                    id: id.as_hex(),
                    reason: "has active workspaces",
                });
            }
            // Leases and workspaces reference each other; break the cycle first.
            tx.execute(
                "UPDATE workspaces SET lease_id = NULL WHERE repo_id = ?1",
                [id],
            )?;
            tx.execute("DELETE FROM leases WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM workspace_base_moves WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM workspaces WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM workspace_disk WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM base_cache WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM evidence_artifacts WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM artifacts WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM evidence_links WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM evidence WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM provenance WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM provenance_sessions WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM job_evidence WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM compute_charges WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM jobs WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM lifecycle_transitions WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM lifecycle WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM undo_dependents WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM undo_records WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM reverts WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM web_touches WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_requests WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_evidence WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_changes WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_policies WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landings WHERE repo_id = ?1", [id])?;
            // Phase 4 tables that reference repositories (migration 0056).
            tx.execute("DELETE FROM attestation_witnesses WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM store_remotes WHERE repo_id = ?1", [id])?;
            super::store_remotes::delete_store_meta_of(tx, id)?;
            tx.execute("DELETE FROM destination_pushes WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM push_attempts WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_batch_trials WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_batch_members WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM landing_batches WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM webhook_deliveries WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM comment_events WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM comments WHERE repo_id = ?1", [id])?;
            tx.execute(
                "DELETE FROM conflict_assignment_events WHERE repo_id = ?1",
                [id],
            )?;
            tx.execute("DELETE FROM conflict_assignments WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM inbox_marks WHERE repo_id = ?1", [id])?;
            tx.execute("DELETE FROM inbox_raises WHERE repo_id = ?1", [id])?;
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                [super::conflict_assignments::seq_key(id)],
            )?;
            tx.execute("DELETE FROM repositories WHERE id = ?1", [id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use reef_lib::error::{Classify as _, ErrorKind};

    use super::*;
    use crate::model::Timestamp;

    /// A repository record with this id and root.
    pub(crate) fn repo(id: &str, root: &str) -> RepositoryRecord {
        RepositoryRecord {
            id: id.parse().unwrap(),
            root: root.into(),
            jj_repo_path: Path::new(root).join(".jj/repo"),
            colocated: false,
            registered_at: Timestamp(1_000),
            tracked_files: None,
        }
    }

    #[test]
    fn insert_and_fetch() {
        let db = Db::open_in_memory().unwrap();
        let mut record = repo("aaaa000000000001", "/src/app");
        record.colocated = true;
        db.insert_repository(&record).unwrap();
        assert_eq!(db.repository(record.id).unwrap(), record);
        assert_eq!(db.repositories().unwrap(), vec![record.clone()]);

        let missing = db.repository("aaaa000000000002".parse().unwrap());
        assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn tracked_files_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        assert_eq!(db.repository(record.id).unwrap().tracked_files, None);
        db.set_repository_tracked_files(record.id, 50_000).unwrap();
        assert_eq!(
            db.repository(record.id).unwrap().tracked_files,
            Some(50_000)
        );
        let missing = db.set_repository_tracked_files("aaaa000000000002".parse().unwrap(), 1);
        assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn root_and_id_collisions_already_exist() {
        let db = Db::open_in_memory().unwrap();
        db.insert_repository(&repo("aaaa000000000001", "/src/app"))
            .unwrap();
        let same_root = db.insert_repository(&repo("aaaa000000000002", "/src/app"));
        assert_eq!(same_root.unwrap_err().kind(), ErrorKind::AlreadyExists);
        let same_id = db.insert_repository(&repo("aaaa000000000001", "/src/other"));
        assert_eq!(same_id.unwrap_err().kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn prefix_lookup() {
        let db = Db::open_in_memory().unwrap();
        db.insert_repository(&repo("abcd000000000001", "/src/one"))
            .unwrap();
        db.insert_repository(&repo("abcd000000000002", "/src/two"))
            .unwrap();
        db.insert_repository(&repo("ef01000000000003", "/src/three"))
            .unwrap();

        assert_eq!(
            db.repository_by_prefix("EF01").unwrap().root,
            Path::new("/src/three")
        );
        assert_eq!(
            db.repository_by_prefix("abcd0000000000")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidArgument,
            "ambiguous"
        );
        assert!(matches!(
            db.repository_by_prefix("abcd").unwrap_err(),
            DbError::Ambiguous { .. }
        ));
        assert_eq!(
            db.repository_by_prefix("abcd000000000002").unwrap().root,
            Path::new("/src/two")
        );
        assert_eq!(
            db.repository_by_prefix("abc").unwrap_err().kind(),
            ErrorKind::InvalidArgument,
            "too short"
        );
        assert_eq!(
            db.repository_by_prefix("9999").unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn containing_picks_the_longest_root() {
        let db = Db::open_in_memory().unwrap();
        db.insert_repository(&repo("aaaa000000000001", "/src/app"))
            .unwrap();
        db.insert_repository(&repo("aaaa000000000002", "/src/app/vendor/lib"))
            .unwrap();
        let containing = |path: &str| {
            db.repository_containing(Path::new(path))
                .unwrap()
                .map(|repo| repo.id.as_hex())
        };
        assert_eq!(
            containing("/src/app/src/main.rs").unwrap(),
            "aaaa000000000001"
        );
        assert_eq!(containing("/src/app").unwrap(), "aaaa000000000001");
        assert_eq!(
            containing("/src/app/vendor/lib/x").unwrap(),
            "aaaa000000000002"
        );
        assert_eq!(
            containing("/src/application"),
            None,
            "whole components only"
        );
        assert_eq!(containing("/elsewhere"), None);
    }

    #[test]
    fn delete_refuses_while_a_workspace_is_live() {
        use crate::db::workspaces::tests::workspace;
        use crate::model::{ReclaimReason, ReclaimRecord, WorkspaceState};

        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        let ws = workspace(record.id, "bbbb000000000001", "/state/ws/one");
        db.insert_workspace(&ws).unwrap();

        let error = db.delete_repository(record.id).unwrap_err();
        assert!(matches!(error, DbError::Conflict { .. }), "{error:?}");
        assert_eq!(error.kind(), ErrorKind::Conflict);

        db.set_workspace_state(ws.id, WorkspaceState::Reclaimed)
            .unwrap();
        db.insert_reclaim(&ReclaimRecord {
            id: 0,
            repo_id: record.id,
            workspace_id: ws.id,
            reason: ReclaimReason::Expired,
            final_op_id: None,
            snapshot_taken: false,
            freed_bytes: None,
            at: Timestamp(3_000),
            detail: None,
        })
        .unwrap();
        db.insert_base(&crate::model::BaseCacheRecord {
            repo_id: record.id,
            tree_id: "0a".into(),
            path: "/state/repos/aaaa000000000001/bases/0a".into(),
            bytes: 1,
            files: 1,
            created_at: Timestamp(0),
            last_used_at: Timestamp(0),
        })
        .unwrap();
        db.delete_repository(record.id).unwrap();
        assert!(db.bases(record.id).unwrap().is_empty(), "base rows go too");
        assert_eq!(
            db.reclaims(Some(record.id), 10).unwrap().len(),
            1,
            "the reclaim log outlives the repository"
        );
        assert_eq!(
            db.repository(record.id).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(db.workspace(ws.id).unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(
            db.delete_repository(record.id).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    // R4.01 PR 1 review: a repository with landing requests (and the Phase 4
    // rows that reference it) is forgotten with them, not refused by the
    // foreign keys of migration 0056.
    #[test]
    fn delete_drops_landing_requests_and_store_rows() {
        let db = Db::open_in_memory().unwrap();
        let record = repo("aaaa000000000001", "/src/app");
        db.insert_repository(&record).unwrap();
        db.record_landing_request(&crate::db::LandingRequestRow {
            caller: String::new(),
            request_id: "request-0000000001".to_owned(),
            repo_id: record.id,
            workspace: String::new(),
            revision: "@".to_owned(),
            commit_id: "c".repeat(64),
            landing_id: "lnd_0000000000000001".to_owned(),
            created_at: Timestamp::now(),
        })
        .unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO store_remotes(repo_id, name, store_repository_id, epoch,
                   seen_sequence, applied_sequence, attestation_sequence)
                 VALUES (?1, 'origin', '0123456789abcdef', 1, 0, 0, 0)",
                [record.id],
            )?;
            conn.execute(
                "INSERT INTO attestation_witnesses(repo_id, attestation_id, key_id,
                   witnessed_on, envelope, public_key)
                 VALUES (?1, 'att', 'key', 1, x'00', x'00')",
                [record.id],
            )?;
            Ok(())
        })
        .unwrap();
        db.delete_repository(record.id).unwrap();
        assert_eq!(db.landing_request("", "request-0000000001").unwrap(), None);
        db.with(|conn| {
            let remotes: i64 =
                conn.query_row("SELECT count(*) FROM store_remotes", [], |row| row.get(0))?;
            let witnesses: i64 =
                conn.query_row("SELECT count(*) FROM attestation_witnesses", [], |row| {
                    row.get(0)
                })?;
            assert_eq!((remotes, witnesses), (0, 0));
            Ok(())
        })
        .unwrap();
    }
}
