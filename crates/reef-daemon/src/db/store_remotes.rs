//! The daemon's record of a store remote (`store_remotes`, ADR 0128 decision 12). The URL and
//! pin it was made for, the ids of the staging bookmarks its pushes made, and the commits its
//! pushes sent and have not recorded (R4.03), live in `meta`.

use reef_client::remote::RemoteUrl;
use reef_objects::ObjectId;
use reef_pack::ObjectCache;
use reef_sync::{Position, PushId, RefKey, StoreRemote};
use rusqlite::{OptionalExtension as _, Row, params};
use serde::{Deserialize, Serialize};

use super::{Db, DbError, store_attestations};
use crate::model::{RepoId, Timestamp};

/// The `meta` key of a staging id is this, the repository, `:` and the id's 16 hex digits.
const STAGING_PREFIX: &str = "push_staging:";
/// The `meta` key of a remote's endpoint is this, the repository, `:` and the remote's name.
const ENDPOINT_PREFIX: &str = "store_endpoint:";

/// The `meta` key of a ref's sent commits is this, the repository, `:` and the remote and ref
/// as a JSON pair.
const SENT_PREFIX: &str = "push_sent:";
/// The most commits remembered per ref.
const SENT_LIMIT: usize = 16;

/// Why nothing more is pushed to a remote (ADR 0127 decision 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreStop {
    /// The store showed less than it already had, in one epoch.
    RolledBack,
    /// The store is at a newer epoch: it was restored from a backup.
    Restored,
    /// The store answered for another repository than the one asked for.
    WrongRepository,
}

impl StoreStop {
    /// The reason as `store_remotes.stopped` holds it.
    pub fn as_str(self) -> &'static str {
        match self {
            StoreStop::RolledBack => "STORE_ROLLED_BACK",
            StoreStop::Restored => "STORE_RESTORED",
            StoreStop::WrongRepository => "WRONG_REPOSITORY",
        }
    }
}

impl std::fmt::Display for StoreStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StoreStop::RolledBack => "the store went back to an earlier state (STORE_ROLLED_BACK)",
            StoreStop::Restored => "the store was restored from a backup (STORE_RESTORED)",
            StoreStop::WrongRepository => {
                "the store answered for another repository (WRONG_REPOSITORY)"
            }
        })
    }
}

/// The store remote `name` of `repo`, read on `conn`.
pub(super) fn row_in(
    conn: &rusqlite::Connection,
    repo: RepoId,
    name: &str,
) -> rusqlite::Result<Option<StoreRemoteRow>> {
    let endpoint = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [format!("{}{name}", endpoint_prefix(repo))],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|value| serde_json::from_str::<Endpoint>(&value).ok())
        .and_then(|endpoint| {
            Some(StoreRemote {
                url: RemoteUrl::parse(&endpoint.url)?,
                pin: endpoint.pin,
            })
        });
    conn.query_row(
        "SELECT store_repository_id, epoch, seen_sequence, stopped
         FROM store_remotes WHERE repo_id = ?1 AND name = ?2",
        params![repo, name],
        |row| {
            let stopped: Option<String> = row.get(3)?;
            Ok(StoreRemoteRow {
                endpoint,
                store_repository_id: row.get(0)?,
                position: Position {
                    epoch: unsigned(row, 1)?,
                    sequence: unsigned(row, 2)?,
                },
                // Any reason this daemon does not know still stops.
                stopped: stopped.map(|why| {
                    [StoreStop::Restored, StoreStop::WrongRepository]
                        .into_iter()
                        .find(|known| why == known.as_str())
                        .unwrap_or(StoreStop::RolledBack)
                }),
            })
        },
    )
    .optional()
}

/// What the daemon saved of one store remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreRemoteRow {
    /// The URL and pin the row was made for. `None`: none was recorded, and nothing is sent.
    pub endpoint: Option<StoreRemote>,
    /// The store's id of the repository.
    pub store_repository_id: String,
    /// The store's epoch last accepted, and the highest sequence seen in it.
    pub position: Position,
    /// Set once the store is found to have gone back or been restored.
    pub stopped: Option<StoreStop>,
}

impl StoreRemoteRow {
    /// Whether this row, read now, is not stopped and still names the store `of` did: the
    /// same URL and pin, repository and epoch. What was read or sent under `of` may then be
    /// written under this row.
    pub(crate) fn stands_for(&self, of: &StoreRemoteRow) -> bool {
        self.stopped.is_none()
            && self.endpoint == of.endpoint
            && self.store_repository_id == of.store_repository_id
            && self.position.epoch == of.position.epoch
    }
}

/// A [`StoreRemote`] as `meta` holds it.
#[derive(Serialize, Deserialize)]
struct Endpoint {
    url: String,
    pin: Option<String>,
}

/// The ref one staging id belongs to, and when the id was made.
#[derive(Serialize, Deserialize)]
struct Staged {
    remote: String,
    r#ref: String,
    made_at: i64,
}

/// A commit a push sent, and where the view then had the remote's ref, as ids' bytes.
#[derive(Serialize, Deserialize)]
struct Sent {
    commit: Vec<u8>,
    from: Option<Vec<u8>>,
}

fn sent_prefix(repo: RepoId) -> String {
    format!("{SENT_PREFIX}{}:", repo.as_hex())
}

fn sent_key(repo: RepoId, remote: &str, key: &RefKey) -> String {
    format!(
        "{}{}",
        sent_prefix(repo),
        serde_json::json!([remote, key.label()])
    )
}

/// The commits saved under `key`, oldest first.
fn sent_in(conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<Vec<Sent>> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

fn repo_prefix(repo: RepoId) -> String {
    format!("{STAGING_PREFIX}{}:", repo.as_hex())
}

fn endpoint_prefix(repo: RepoId) -> String {
    format!("{ENDPOINT_PREFIX}{}:", repo.as_hex())
}

fn staging_key(repo: RepoId, id: PushId) -> String {
    format!("{}{:016x}", repo_prefix(repo), id.0)
}

/// Removes the `meta` rows whose key starts with `prefix`.
fn delete_prefix(conn: &rusqlite::Connection, prefix: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1",
        [prefix],
    )
    .map(drop)
}

/// Removes what `meta` holds of `repo`'s store remotes, with the rest of its rows.
pub(super) fn delete_store_meta_of(
    conn: &rusqlite::Connection,
    repo: RepoId,
) -> rusqlite::Result<()> {
    delete_prefix(conn, &repo_prefix(repo))?;
    delete_prefix(conn, &sent_prefix(repo))?;
    delete_prefix(conn, &endpoint_prefix(repo))?;
    for prefix in store_attestations::repository_prefixes(repo) {
        delete_prefix(conn, &prefix)?;
    }
    Ok(())
}

/// The ids saved for `label` of `remote` in `repo`, with when each was made, oldest first.
fn staged(
    conn: &rusqlite::Connection,
    repo: RepoId,
    remote: &str,
    label: &str,
) -> rusqlite::Result<Vec<(i64, PushId)>> {
    let mut statement = conn.prepare(
        "SELECT substr(key, length(?1) + 1), value FROM meta
         WHERE substr(key, 1, length(?1)) = ?1",
    )?;
    let rows = statement.query_map([repo_prefix(repo)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut ids = Vec::new();
    for row in rows {
        let (id, value) = row?;
        let (Ok(id), Ok(staged)) = (
            u64::from_str_radix(&id, 16),
            serde_json::from_str::<Staged>(&value),
        ) else {
            continue;
        };
        if staged.remote == remote && staged.r#ref == label {
            ids.push((staged.made_at, PushId(id)));
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

fn unsigned(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn signed(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

impl Db {
    /// Records the store remote `name` of `repo`: the URL and pin it was made for, the store's
    /// id of the repository, and the position the store answered.
    ///
    /// It first clears every mark in `cache`, the repository's: they speak of a store that
    /// held the objects under another row, or under none, and nothing would check them
    /// against this one. A crash in between leaves cleared marks and no row.
    pub fn insert_store_remote(
        &self,
        cache: &ObjectCache,
        repo: RepoId,
        name: &str,
        endpoint: &StoreRemote,
        store_repository_id: &str,
        position: Position,
    ) -> Result<(), DbError> {
        let endpoint = serde_json::json!(Endpoint {
            url: endpoint.url.origin(),
            pin: endpoint.pin.clone(),
        });
        cache.clear_on_store()?;
        self.in_transaction(|tx| {
            // What was owed under an earlier row of this name was owed to another store.
            store_attestations::forget_in(tx, repo, name)?;
            tx.execute(
                "INSERT INTO store_remotes(repo_id, name, store_repository_id, epoch,
                   seen_sequence, applied_sequence, attestation_sequence)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)",
                params![
                    repo,
                    name,
                    store_repository_id,
                    signed(position.epoch)?,
                    signed(position.sequence)?,
                ],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![
                    format!("{}{name}", endpoint_prefix(repo)),
                    endpoint.to_string()
                ],
            )?;
            Ok(())
        })
    }

    /// The store remote `name` of `repo`, if there is one.
    pub fn store_remote(
        &self,
        repo: RepoId,
        name: &str,
    ) -> Result<Option<StoreRemoteRow>, DbError> {
        self.with(|conn| row_in(conn, repo, name))
    }

    /// Raises the saved sequence to `position`'s, in one statement that requires the same epoch
    /// and a remote that is not stopped. `false`: no row met both, and nothing changed.
    pub fn advance_store_position(
        &self,
        repo: RepoId,
        name: &str,
        position: Position,
    ) -> Result<bool, DbError> {
        self.with(|conn| {
            let rows = conn.execute(
                "UPDATE store_remotes SET seen_sequence = max(seen_sequence, ?4)
                 WHERE repo_id = ?1 AND name = ?2 AND epoch = ?3 AND stopped IS NULL",
                params![
                    repo,
                    name,
                    signed(position.epoch)?,
                    signed(position.sequence)?
                ],
            )?;
            Ok(rows == 1)
        })
    }

    /// Stops the remote `name` of `repo`, and drops what it was owed and given. The first
    /// reason saved is kept. The caller has cleared the repository's `on_store` marks.
    pub(crate) fn stop_store_remote(
        &self,
        repo: RepoId,
        name: &str,
        why: StoreStop,
    ) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            tx.execute(
                "UPDATE store_remotes SET stopped = ?3
                 WHERE repo_id = ?1 AND name = ?2 AND stopped IS NULL",
                params![repo, name, why.as_str()],
            )?;
            Ok(store_attestations::forget_in(tx, repo, name)?)
        })
    }

    /// The commits pushes of `key` of `remote` sent while the view had the remote's ref at
    /// `from`, oldest first. A recorded push moves the view, so these are the ones the store
    /// may have under the ref without this repository knowing.
    pub fn sent_commits(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
        from: Option<ObjectId>,
    ) -> Result<Vec<ObjectId>, DbError> {
        let key = sent_key(repo, remote, key);
        let sent = self.with(|conn| sent_in(conn, &key))?;
        let from = from.map(|id| id.as_bytes().to_vec());
        Ok(sent
            .into_iter()
            .filter(|sent| sent.from == from)
            .filter_map(|sent| ObjectId::from_bytes(&sent.commit).ok())
            .collect())
    }

    /// Saves `commit` as sent for `key` of `remote`, the newest of at most 16.
    pub fn save_sent_commit(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
        from: Option<ObjectId>,
        commit: ObjectId,
    ) -> Result<(), DbError> {
        let key = sent_key(repo, remote, key);
        let commit = commit.as_bytes().to_vec();
        let from = from.map(|id| id.as_bytes().to_vec());
        self.in_transaction(|tx| {
            let mut sent = sent_in(tx, &key)?;
            sent.retain(|sent| sent.commit != commit);
            sent.push(Sent { commit, from });
            sent.drain(..sent.len().saturating_sub(SENT_LIMIT));
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![key, serde_json::json!(sent).to_string()],
            )?;
            Ok(())
        })
    }

    /// Forgets the commits sent for `key` of `remote`: one is recorded.
    pub(crate) fn forget_sent_commits(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
    ) -> Result<(), DbError> {
        let key = sent_key(repo, remote, key);
        self.with(|conn| {
            conn.execute("DELETE FROM meta WHERE key = ?1", [key])
                .map(drop)
        })
    }

    /// The staging ids saved for `key` of `remote`, oldest first.
    pub fn staging_ids(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
    ) -> Result<Vec<PushId>, DbError> {
        let label = key.label();
        let ids = self.with(|conn| staged(conn, repo, remote, &label))?;
        Ok(ids.into_iter().map(|(_, id)| id).collect())
    }

    /// Forgets the ids of `key` of `remote` made before `before`.
    pub(crate) fn drop_staging_ids_before(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
        before: Timestamp,
    ) -> Result<(), DbError> {
        let label = key.label();
        let mut ids = self.with(|conn| staged(conn, repo, remote, &label))?;
        ids.retain(|&(made_at, _)| made_at < before.0);
        let ids: Vec<PushId> = ids.into_iter().map(|(_, id)| id).collect();
        self.forget_staging_ids(repo, &ids)
    }

    /// Saves `id` for `key` of `remote`, made at `made_at`.
    pub fn save_staging_id(
        &self,
        repo: RepoId,
        remote: &str,
        key: &RefKey,
        id: PushId,
        made_at: Timestamp,
    ) -> Result<(), DbError> {
        let value = serde_json::json!(Staged {
            remote: remote.to_owned(),
            r#ref: key.label(),
            made_at: made_at.0,
        });
        self.set_meta(&staging_key(repo, id), &value.to_string())
    }

    /// Forgets `ids` of `repo`.
    pub(crate) fn forget_staging_ids(&self, repo: RepoId, ids: &[PushId]) -> Result<(), DbError> {
        self.in_transaction(|tx| {
            for &id in ids {
                tx.execute("DELETE FROM meta WHERE key = ?1", [staging_key(repo, id)])?;
            }
            Ok(())
        })
    }

    /// Removes every repository's staging ids and sent commits: a restored state directory
    /// must not stage under the ids of the one it was copied from, or move a ref from a
    /// commit that one sent. The heads attestations were owed up to go too, so that the next
    /// push owes everything again.
    pub(crate) fn clear_push_records(&self) -> Result<(), DbError> {
        self.with(|conn| {
            delete_prefix(conn, STAGING_PREFIX)?;
            delete_prefix(conn, SENT_PREFIX)
        })
    }
}
