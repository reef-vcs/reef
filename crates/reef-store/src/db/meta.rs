//! `store_meta`: the one row that says which store this database is, who owns
//! the bucket and what the store's epoch is.

use std::time::SystemTime;

use tokio_postgres::GenericClient;
use tokio_postgres::types::ToSql;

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

/// The row, read in one statement with the identity of the database that
/// answers; `None` before `init` writes it. `system_identifier` is
/// `ownership.system_identifier`, for a role that may not ask the server.
pub(crate) async fn read(
    client: &impl GenericClient,
    system_identifier: Option<u64>,
) -> Result<Option<Meta>, DbError> {
    let configured = system_identifier.map(u64::cast_signed);
    let mut parameters: Vec<&(dyn ToSql + Sync)> = Vec::new();
    // Naming the function needs the right to call it, so it is named only
    // where it is asked.
    let identifier = if let Some(configured) = &configured {
        parameters.push(configured);
        "$1::int8"
    } else {
        "(SELECT system_identifier FROM pg_control_system())"
    };
    let found = client
        .query_opt(
            &format!(
                "SELECT store_id, owner_id, owner_generation, owner_write_id, epoch,
                     {identifier},
                     (SELECT oid FROM pg_database WHERE datname = current_database())
                 FROM store_meta WHERE id = 1"
            ),
            &parameters,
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
            system_identifier: found.get::<_, i64>(5).cast_unsigned(),
            database_oid: found.get(6),
        },
        epoch: counter(found.get(4))?,
    }))
}

/// The row `init` starts from, at generation 1.
pub(crate) async fn insert(
    client: &impl GenericClient,
    [store_id, owner_id, write_id]: [Id; 3],
    retention_secs: i64,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "INSERT INTO store_meta (id, store_id, owner_id, owner_generation, owner_write_id,
                 epoch, retention_window_secs, created_at)
             VALUES (1, $1, $2, 1, $3, 1, $4, $5)",
            &[
                &&store_id.0[..],
                &&owner_id.0[..],
                &&write_id.0[..],
                &retention_secs,
                &now,
            ],
        )
        .await?;
    Ok(())
}

/// Writes the row as it is, so that the commit of `client`'s transaction waits
/// for every standby it has to, for this and for all that was committed before.
pub(crate) async fn write_again(client: &impl GenericClient) -> Result<(), DbError> {
    client
        .execute(
            "UPDATE store_meta SET store_id = store_id WHERE id = 1",
            &[],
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
