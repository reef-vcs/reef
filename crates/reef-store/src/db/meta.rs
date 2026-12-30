//! `store_meta`: the one row that says which store this database is, who owns
//! the bucket and what the store's epoch is.

use std::time::SystemTime;

use tokio_postgres::GenericClient;

use super::DbError;
use crate::owner::record::{Id, Row};

/// The row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    pub(crate) row: Row,
    /// The store's floor epoch.
    pub(crate) epoch: u64,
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

/// The row, read in one statement; `None` before `init` writes it.
pub(crate) async fn read(client: &impl GenericClient) -> Result<Option<Meta>, DbError> {
    let found = client
        .query_opt(
            "SELECT store_id, owner_id, owner_generation, owner_write_id, epoch
             FROM store_meta WHERE id = 1",
            &[],
        )
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    Ok(Some(Meta {
        row: Row {
            store_id: id(found.get(0))?,
            owner_id: id(found.get(1))?,
            generation: counter(found.get(2))?,
            write_id: id(found.get(3))?,
        },
        epoch: counter(found.get(4))?,
    }))
}

/// The row `init` starts from.
pub(crate) async fn insert(
    client: &impl GenericClient,
    row: Row,
    retention_secs: i64,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO store_meta (id, store_id, owner_id, owner_generation, owner_write_id,
                 epoch, retention_window_secs, created_at)
             VALUES (1, $1, $2, $3, $4, 1, $5, $6)",
            &[
                &&row.store_id.0[..],
                &&row.owner_id.0[..],
                &signed(row.generation),
                &&row.write_id.0[..],
                &retention_secs,
                &now,
            ],
        )
        .await?;
    Ok(())
}

/// Moves the row from `from` to `generation` and `write_id`, which may be what
/// it holds already: the commit's acknowledgement is what the beat needs.
pub(crate) async fn advance(
    client: &impl GenericClient,
    from: Row,
    generation: u64,
    write_id: Id,
) -> Result<bool, DbError> {
    let changed = client
        .execute(
            "UPDATE store_meta SET owner_generation = $1, owner_write_id = $2
             WHERE id = 1 AND owner_id = $3 AND owner_generation = $4 AND owner_write_id = $5",
            &[
                &signed(generation),
                &&write_id.0[..],
                &&from.owner_id.0[..],
                &signed(from.generation),
                &&from.write_id.0[..],
            ],
        )
        .await?;
    Ok(changed == 1)
}
