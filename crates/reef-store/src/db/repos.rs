//! `repositories` and the rows a repository begins with.

use std::time::SystemTime;

use prost::Message as _;
use reef_api::store::v1;
use reef_store_core::names::{RepoId, RepositoryRef, hex_of, is_repository_name, repository_ref};
use tokio_postgres::GenericClient;

use super::DbError;

/// A repository, with its heads, read in one statement.
#[derive(Clone, Debug)]
pub(crate) struct Repository {
    pub(crate) id: RepoId,
    pub(crate) name: String,
    pub(crate) object_format: u32,
    pub(crate) default_bookmark: String,
    pub(crate) created_at: SystemTime,
    pub(crate) epoch: u64,
    pub(crate) head_sequence: u64,
    pub(crate) attestation_sequence: u64,
    pub(crate) blocked: bool,
}

/// The repository `reference` names, by id or by name.
pub(crate) async fn find(
    client: &impl GenericClient,
    reference: RepositoryRef<'_>,
) -> Result<Option<Repository>, DbError> {
    match reference {
        RepositoryRef::Id(wanted) => one(client, Some(wanted.as_i64()), None).await,
        RepositoryRef::Name(name) => one(client, None, Some(name)).await,
    }
}

/// The repository `text` names: the one with that id, else the one with that
/// name, in one statement, so that finding nothing costs what finding one
/// does. Text that is no repository name names nothing, and Postgres takes no
/// NUL, so it is never asked.
pub(crate) async fn named(
    client: &impl GenericClient,
    text: &str,
) -> Result<Option<Repository>, DbError> {
    let id = match repository_ref(text) {
        RepositoryRef::Id(id) => Some(id.as_i64()),
        RepositoryRef::Name(_) => None,
    };
    let name = is_repository_name(text).then_some(text);
    if id.is_none() && name.is_none() {
        return Ok(None);
    }
    one(client, id, name).await
}

/// The repository with id `id`, else the one named `name`. A `None` matches
/// nothing.
async fn one(
    client: &impl GenericClient,
    id: Option<i64>,
    name: Option<&str>,
) -> Result<Option<Repository>, DbError> {
    let found = client
        .query_opt(
            "SELECT repo_id, name, object_format, default_bookmark, created_at, epoch,
                    head_sequence, attestation_sequence, blocked_at IS NOT NULL
             FROM repositories
             JOIN log_heads USING (repo_id)
             JOIN attestation_heads USING (repo_id)
             WHERE repo_id = $1 OR name = $2
             ORDER BY COALESCE(repo_id = $1, false) DESC
             LIMIT 1",
            &[&id, &name],
        )
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let counter = |value: i64| {
        u64::try_from(value).map_err(|_| DbError::Corrupt("a negative sequence".to_owned()))
    };
    Ok(Some(Repository {
        id: RepoId::from_i64(found.get(0)),
        name: found.get(1),
        object_format: u32::try_from(found.get::<_, i32>(2))
            .map_err(|_| DbError::Corrupt("a negative object format".to_owned()))?,
        default_bookmark: found.get(3),
        created_at: found.get(4),
        epoch: counter(found.get(5))?,
        head_sequence: counter(found.get(6))?,
        attestation_sequence: counter(found.get(7))?,
        blocked: found.get(8),
    }))
}

/// What a new repository is inserted with.
pub(crate) struct New<'a> {
    pub(crate) id: RepoId,
    pub(crate) name: &'a str,
    pub(crate) default_bookmark: &'a str,
    pub(crate) epoch: u64,
    /// The `REPOSITORY` operation at sequence 1, and the chain at it.
    pub(crate) operation: &'a v1::StoreOperation,
    pub(crate) chain: [u8; 32],
    pub(crate) now: SystemTime,
}

/// Inserts a repository and every row it begins with, in one statement per
/// table; `false`, with nothing written, when the name is taken. A taken id is
/// a unique violation.
pub(crate) async fn insert(client: &impl GenericClient, new: &New<'_>) -> Result<bool, DbError> {
    let id = new.id.as_i64();
    let epoch = i64::try_from(new.epoch).unwrap_or(i64::MAX);
    let inserted = client
        .execute(
            "INSERT INTO repositories
                 (repo_id, name, object_format, default_bookmark, created_at, epoch)
             VALUES ($1, $2, 1, $3, $4, $5)
             ON CONFLICT (name) DO NOTHING",
            &[&id, &new.name, &new.default_bookmark, &new.now, &epoch],
        )
        .await?;
    if inserted == 0 {
        return Ok(false);
    }
    let chain = &new.chain[..];
    client
        .execute(
            "INSERT INTO log_heads (repo_id, head_sequence, chain) VALUES ($1, 1, $2)",
            &[&id, &chain],
        )
        .await?;
    client
        .execute(
            "INSERT INTO attestation_heads (repo_id, attestation_sequence, chain)
             VALUES ($1, 0, $2)",
            &[&id, &&[0_u8; 32][..]],
        )
        .await?;
    client
        .execute("INSERT INTO ledger_heads (repo_id) VALUES ($1)", &[&id])
        .await?;
    client
        .execute(
            "INSERT INTO repo_usage (repo_id, stripe)
             SELECT $1, stripe FROM generate_series(0, 15) AS stripe",
            &[&id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO gc_state (repo_id, next_run_at, next_orphans_at) VALUES ($1, $2, $2)",
            &[&id, &new.now],
        )
        .await?;
    let kind = i16::try_from(new.operation.kind)
        .map_err(|_| DbError::Corrupt("an operation kind".to_owned()))?;
    client
        .execute(
            "INSERT INTO operations (repo_id, sequence, id, kind, recorded_at, body)
             VALUES ($1, 1, $2, $3, $4, $5)",
            &[
                &id,
                &hex_of(&new.chain),
                &kind,
                &new.now,
                &new.operation.encode_to_vec(),
            ],
        )
        .await?;
    Ok(true)
}
