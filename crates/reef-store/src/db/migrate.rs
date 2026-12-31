//! The migration runner (ADR 0129 decision 3): each file in its own
//! transaction under the migration lock, recorded with its digest.

use std::collections::BTreeMap;
use std::time::SystemTime;

use reef_error::{Classify, ErrorKind};
use tokio_postgres::GenericClient;

use super::{Database, DbError, commit};
use crate::locks::{LOCK_SPACE, MIGRATION_LOCK};

/// Every migration this build knows, in order.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_store", include_str!("migrations/0001_store.sql")),
    ("0002_objects", include_str!("migrations/0002_objects.sql")),
];

/// No timeouts (ADR 0129 amendment): a replica waits for the one ahead of it
/// however long its migration takes.
const SETTINGS: &str = "-c statement_timeout=0 -c lock_timeout=0 \
     -c idle_in_transaction_session_timeout=0";

/// Why the database's schema cannot be brought up to date.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// A later build has migrated it.
    #[error("the database is newer than this reef-store: it holds migration {0}")]
    Newer(i32),
    /// A migration applied to it is not the file this build holds.
    #[error("migration {0} was applied from a file that differs from this build's")]
    Edited(&'static str),
    /// It has not been brought up to date, and this replica does not do that.
    #[error(
        "the database lacks migration {0}: run `reef-store migrate`, or set \
         database.migrate_on_start = true"
    )]
    Missing(&'static str),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

impl Classify for MigrateError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Newer(_) | Self::Edited(_) => ErrorKind::Unsupported,
            Self::Missing(_) => ErrorKind::Conflict,
            Self::Db(error) => error.kind(),
        }
    }
}

impl From<tokio_postgres::Error> for MigrateError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Db(error.into())
    }
}

fn version(name: &str) -> i32 {
    name.split('_')
        .next()
        .and_then(|number| number.parse().ok())
        .unwrap_or(i32::MAX)
}

fn digest(sql: &str) -> String {
    blake3::hash(sql.as_bytes()).to_hex().to_string()
}

/// The migrations a migrated database records, each version's digest. It
/// refuses a database a later build migrated, and one where an applied
/// migration is not the file this build holds.
pub(crate) async fn check(
    client: &impl GenericClient,
) -> Result<BTreeMap<i32, String>, MigrateError> {
    let recorded: BTreeMap<i32, String> = client
        .query("SELECT version, digest FROM schema_migrations", &[])
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    if let Some(unknown) = recorded
        .keys()
        .find(|found| MIGRATIONS.iter().all(|(name, _)| version(name) != **found))
    {
        return Err(MigrateError::Newer(*unknown));
    }
    if let Some((name, _)) = MIGRATIONS.iter().find(|(name, sql)| {
        recorded
            .get(&version(name))
            .is_some_and(|found| *found != digest(sql))
    }) {
        return Err(MigrateError::Edited(name));
    }
    Ok(recorded)
}

/// Refuses a database that lacks a migration this build lists, as [`check`]
/// refuses one that has another's. For a replica that does not migrate.
pub(crate) async fn require_all(client: &impl GenericClient) -> Result<(), MigrateError> {
    let recorded = check(client).await?;
    match MIGRATIONS
        .iter()
        .find(|(name, _)| !recorded.contains_key(&version(name)))
    {
        Some((name, _)) => Err(MigrateError::Missing(name)),
        None => Ok(()),
    }
}

/// Whether every migration this build lists is applied. A database that a
/// later build has migrated further still answers yes.
pub(crate) async fn all_applied(client: &impl GenericClient) -> Result<bool, DbError> {
    let versions: Vec<i32> = MIGRATIONS.iter().map(|(name, _)| version(name)).collect();
    let applied: i64 = client
        .query_one(
            "SELECT count(*) FROM schema_migrations WHERE version = ANY($1)",
            &[&versions],
        )
        .await?
        .get(0);
    Ok(usize::try_from(applied) == Ok(versions.len()))
}

/// Applies the migrations the database lacks, and returns how many.
pub(crate) async fn run(database: &Database, now: SystemTime) -> Result<usize, MigrateError> {
    let mut session = database.session(SETTINGS).await?;
    let mut applied = 0;
    loop {
        let tx = session.transaction().await?;
        tx.execute(
            "SELECT pg_advisory_xact_lock($1, $2)",
            &[&LOCK_SPACE, &MIGRATION_LOCK],
        )
        .await?;
        // Under the lock: two replicas creating one table race otherwise.
        tx.batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version    int PRIMARY KEY,
                 name       text NOT NULL,
                 digest     text NOT NULL,
                 applied_at timestamptz NOT NULL
             )",
        )
        .await?;
        let recorded = check(&tx).await?;
        let Some((name, sql)) = MIGRATIONS
            .iter()
            .find(|(name, _)| !recorded.contains_key(&version(name)))
        else {
            return Ok(applied);
        };
        tx.batch_execute(sql).await?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, digest, applied_at)
             VALUES ($1, $2, $3, $4)",
            &[&version(name), name, &digest(sql), &now],
        )
        .await?;
        commit(tx).await?;
        tracing::info!(migration = name, "applied a migration");
        applied += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// blake3 of each migration, in order. A file that is merged never
    /// changes: a change is a new file, and a new digest here.
    const MIGRATION_DIGESTS: &[&str] = &[
        "f701fb3ebb6577f0b597da486a45d42935fd4fa71db3e13f638a732be7487437",
        "aff201fda4cb34fcc461fdd1625fce44d21d234142606814b42906e97f995623",
    ];

    #[test]
    fn merged_migrations_are_unchanged() {
        let found: Vec<String> = MIGRATIONS.iter().map(|(_, sql)| digest(sql)).collect();
        assert_eq!(found, MIGRATION_DIGESTS);
        let versions: Vec<i32> = MIGRATIONS.iter().map(|(name, _)| version(name)).collect();
        assert!(versions.is_sorted_by(|a, b| a < b), "{versions:?}");
        assert!(
            versions.iter().all(|v| (1..=9).contains(v)),
            "R4.02's numbers"
        );
    }
}
