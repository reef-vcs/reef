//! `repo_usage`: the exact counters of what a repository holds that no ref
//! reaches, in 16 stripes so that writers do not queue on one row (ADR 0129
//! decision 10).

use reef_store_core::names::RepoId;
use tokio_postgres::GenericClient;

use super::DbError;
use crate::config::QuotaConfig;

/// A change to the counters, or what they sum to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) objects: i64,
    pub(crate) bytes: i64,
    pub(crate) edge_bytes: i64,
    pub(crate) partial_bytes: i64,
}

/// The stripe a token's calls count in.
pub(crate) fn stripe_of(token_id: &str) -> i16 {
    i16::from(blake3::hash(token_id.as_bytes()).as_bytes()[0] % 16)
}

/// Adds `by` to `repo`'s stripe `stripe`. A transaction does it last: the row
/// is shared by callers.
pub(crate) async fn add(
    client: &impl GenericClient,
    repo: RepoId,
    stripe: i16,
    by: Usage,
) -> Result<(), DbError> {
    if by == Usage::default() {
        return Ok(());
    }
    client
        .execute(
            "UPDATE repo_usage SET
                 unanchored_objects = unanchored_objects + $3,
                 unanchored_bytes = unanchored_bytes + $4,
                 unanchored_edge_bytes = unanchored_edge_bytes + $5,
                 partial_bytes = partial_bytes + $6
             WHERE repo_id = $1 AND stripe = $2",
            &[
                &repo.as_i64(),
                &stripe,
                &by.objects,
                &by.bytes,
                &by.edge_bytes,
                &by.partial_bytes,
            ],
        )
        .await?;
    Ok(())
}

/// The quota `repo` is at or over, by the name `RESOURCE_EXHAUSTED` carries;
/// `None` while it is under all four. Expired staging bookmarks count, and so
/// do the bytes of segments still pending, which the bucket may hold; the
/// repository's own limits stand in for the configured ones. A call that is
/// only `finishing` uploads, asking what is held or sending a last part, is not
/// held to `partial_bytes`.
pub(crate) async fn over_quota(
    client: &impl GenericClient,
    repo: RepoId,
    quota: &QuotaConfig,
    finishing: bool,
) -> Result<Option<&'static str>, DbError> {
    let limit = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let row = client
        .query_one(
            "WITH used AS (
                 SELECT sum(unanchored_objects) AS objects, sum(unanchored_bytes) AS bytes,
                        sum(unanchored_edge_bytes) AS edge_bytes,
                        sum(partial_bytes) AS partial_bytes
                 FROM repo_usage WHERE repo_id = $1
             ), abandoned AS (
                 SELECT COALESCE(sum(objects), 0) AS objects, COALESCE(sum(bytes), 0) AS bytes,
                        COALESCE(sum(edge_bytes), 0) AS edge_bytes
                 FROM staging_pushes WHERE repo_id = $1 AND expired_at IS NOT NULL
             ), pending AS (
                 SELECT COALESCE(sum(bytes), 0) AS bytes
                 FROM segments WHERE repo_id = $1 AND state = 0
             )
             SELECT used.objects + abandoned.objects >= COALESCE(r.quota_unanchored_objects, $2),
                    used.bytes + abandoned.bytes + pending.bytes
                        >= COALESCE(r.quota_unanchored_bytes, $3),
                    used.edge_bytes + abandoned.edge_bytes
                        >= COALESCE(r.quota_unanchored_edge_bytes, $4),
                    used.partial_bytes >= $5::int8
             FROM repositories r, used, abandoned, pending WHERE r.repo_id = $1",
            &[
                &repo.as_i64(),
                &limit(quota.unanchored_objects),
                &limit(quota.unanchored_bytes),
                &limit(quota.unanchored_edge_bytes),
                &limit(quota.partial_bytes),
            ],
        )
        .await?;
    let names = [
        "unanchored_objects",
        "unanchored_bytes",
        "unanchored_edge_bytes",
        "partial_bytes",
    ];
    Ok(names
        .into_iter()
        .enumerate()
        .find(|(at, name)| {
            row.get::<_, Option<bool>>(*at) == Some(true)
                && !(finishing && *name == "partial_bytes")
        })
        .map(|(_, name)| name))
}
