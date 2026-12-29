//! `store_meta`: the one row that says which store this database is, who owns
//! the bucket and what the store's epoch is.

use std::time::SystemTime;

use tokio_postgres::GenericClient;

use super::DbError;
use crate::owner::record::{Id, Pending, Row};
use crate::owner::{Reading, Server};

/// The row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    pub(crate) row: Row,
    /// The store's floor epoch.
    pub(crate) epoch: u64,
    /// The server that answered.
    pub(crate) server: Server,
}

impl Meta {
    /// What this read says of the fence.
    pub(crate) fn reading(&self) -> Reading {
        Reading {
            server: self.server,
            generation: self.row.generation,
            pending: self.row.pending.is_some(),
        }
    }
}

fn id(bytes: &[u8]) -> Result<Id, DbError> {
    Id::from_bytes(bytes).ok_or_else(|| DbError::Corrupt("store_meta: an id".to_owned()))
}

fn counter(value: i64) -> Result<u64, DbError> {
    u64::try_from(value).map_err(|_| DbError::Corrupt("store_meta: a negative counter".to_owned()))
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn server(found: &tokio_postgres::Row, column: usize) -> Result<Server, DbError> {
    Ok(Server(found.try_get(column)?))
}

/// The row, read in one statement; `None` before `init` writes it.
pub(crate) async fn read(client: &impl GenericClient) -> Result<Option<Meta>, DbError> {
    let found = client
        .query_opt(
            "SELECT store_id, owner_id, owner_generation, owner_pending_generation,
                    owner_pending_write_id, epoch, pg_postmaster_start_time()
             FROM store_meta WHERE id = 1",
            &[],
        )
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let pending = match (
        found.get::<_, Option<i64>>(3),
        found.get::<_, Option<Vec<u8>>>(4),
    ) {
        (Some(generation), Some(write_id)) => Some(Pending {
            generation: counter(generation)?,
            write_id: id(&write_id)?,
        }),
        _ => None,
    };
    Ok(Some(Meta {
        row: Row {
            store_id: id(found.get(0))?,
            owner_id: id(found.get(1))?,
            generation: counter(found.get(2))?,
            pending,
        },
        epoch: counter(found.get(5))?,
        server: server(&found, 6)?,
    }))
}

/// The row `init` starts from: generation 0, with the first record's pair
/// pending.
pub(crate) async fn insert(
    client: &impl GenericClient,
    store_id: Id,
    owner_id: Id,
    pending: Pending,
    retention_secs: i64,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO store_meta (id, store_id, owner_id, owner_generation,
                 owner_pending_generation, owner_pending_write_id, epoch,
                 retention_window_secs, created_at)
             VALUES (1, $1, $2, 0, $3, $4, 1, $5, $6)",
            &[
                &&store_id.0[..],
                &&owner_id.0[..],
                &signed(pending.generation),
                &&pending.write_id.0[..],
                &retention_secs,
                &now,
            ],
        )
        .await?;
    Ok(())
}

/// Commits `pending` as the pair of the next generation, if the generation is
/// still the one before it and the pair's `write_id` is still `seen`.
pub(crate) async fn prepare(
    client: &impl GenericClient,
    owner_id: Id,
    pending: Pending,
    seen: Option<Id>,
) -> Result<bool, DbError> {
    let seen = seen.map(|id| id.0.to_vec());
    let changed = client
        .execute(
            "UPDATE store_meta
             SET owner_pending_generation = $1, owner_pending_write_id = $2,
                 owner_pending_owner_id = NULL
             WHERE id = 1 AND owner_id = $3 AND owner_generation = $1::bigint - 1
               AND owner_pending_write_id IS NOT DISTINCT FROM $4",
            &[
                &signed(pending.generation),
                &&pending.write_id.0[..],
                &&owner_id.0[..],
                &seen,
            ],
        )
        .await?;
    Ok(changed == 1)
}

/// Commits the pending pair's generation and clears the pair, if it is still
/// the pair pending: the server that did, or `None`.
pub(crate) async fn finish(
    client: &impl GenericClient,
    owner_id: Id,
    pending: Pending,
) -> Result<Option<Server>, DbError> {
    let changed = client
        .query_opt(
            "UPDATE store_meta
             SET owner_generation = $1, owner_pending_generation = NULL,
                 owner_pending_write_id = NULL
             WHERE id = 1 AND owner_id = $2 AND owner_generation = $1::bigint - 1
               AND owner_pending_generation = $1 AND owner_pending_write_id = $3
             RETURNING pg_postmaster_start_time()",
            &[
                &signed(pending.generation),
                &&owner_id.0[..],
                &&pending.write_id.0[..],
            ],
        )
        .await?;
    changed.map(|row| server(&row, 0)).transpose()
}
