//! What the ledger reads: the chain at each position, the mark of what is
//! keyed, and the block a conflict sets.

use std::time::SystemTime;

use reef_store_core::names::{RepoId, parse_object_id};
use tokio_postgres::GenericClient;

use super::DbError;

/// Which of a repository's two sequences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Log,
    Attestations,
}

impl Kind {
    /// Its part of a ledger key.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Attestations => "att",
        }
    }

    /// `repositories.blocked_kind`.
    fn number(self) -> i16 {
        match self {
            Self::Log => 1,
            Self::Attestations => 2,
        }
    }
}

/// A position this database has seen keyed, and the chain it had there: the
/// last one set, which may be below an earlier one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) sequence: u64,
    pub(crate) chain: Option<[u8; 32]>,
}

/// What one statement says of a repository's ledger.
#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    pub(crate) mark: Mark,
    /// The chain the database holds at the mark now.
    pub(crate) chain_at_mark: Option<[u8; 32]>,
    pub(crate) blocked: bool,
}

fn chain_from_bytes(bytes: Option<Vec<u8>>) -> Result<Option<[u8; 32]>, DbError> {
    bytes
        .map(|bytes| {
            bytes
                .try_into()
                .map_err(|_| DbError::Corrupt("a chain is not 32 bytes".to_owned()))
        })
        .transpose()
}

/// An operation's id is its chain in hex.
fn chain_from_hex(hex: Option<String>) -> Result<Option<[u8; 32]>, DbError> {
    hex.map(|hex| {
        parse_object_id(&hex)
            .map(|id| *id.as_bytes())
            .ok_or_else(|| DbError::Corrupt("an operation id is not a chain".to_owned()))
    })
    .transpose()
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn unsigned(value: i64) -> Result<u64, DbError> {
    u64::try_from(value).map_err(|_| DbError::Corrupt("a negative sequence".to_owned()))
}

/// The mark, the chain at it and the block; `None` for no such repository.
pub(crate) async fn state(
    client: &impl GenericClient,
    repo: RepoId,
    kind: Kind,
) -> Result<Option<State>, DbError> {
    let query = match kind {
        Kind::Log => {
            "SELECT h.log_sequence, h.log_chain, r.blocked_at IS NOT NULL, o.id
             FROM ledger_heads h
             JOIN repositories r USING (repo_id)
             LEFT JOIN operations o ON o.repo_id = h.repo_id AND o.sequence = h.log_sequence
             WHERE h.repo_id = $1"
        }
        Kind::Attestations => {
            "SELECT h.attestation_sequence, h.attestation_chain, r.blocked_at IS NOT NULL, a.chain
             FROM ledger_heads h
             JOIN repositories r USING (repo_id)
             LEFT JOIN attestation_log a
                    ON a.repo_id = h.repo_id AND a.sequence = h.attestation_sequence
             WHERE h.repo_id = $1"
        }
    };
    let Some(found) = client.query_opt(query, &[&repo.as_i64()]).await? else {
        return Ok(None);
    };
    Ok(Some(State {
        mark: Mark {
            sequence: unsigned(found.get(0))?,
            chain: chain_from_bytes(found.get(1))?,
        },
        chain_at_mark: match kind {
            Kind::Log => chain_from_hex(found.get(3))?,
            Kind::Attestations => chain_from_bytes(found.get(3))?,
        },
        blocked: found.get(2),
    }))
}

/// Locks the repository's ledger row against deletion until the transaction
/// ends. The lock is written to the log, so the commit waits for a synchronous
/// standby even where the transaction only read.
pub(crate) async fn lock_head(client: &impl GenericClient, repo: RepoId) -> Result<(), DbError> {
    client
        .execute(
            "SELECT FROM ledger_heads WHERE repo_id = $1 FOR KEY SHARE",
            &[&repo.as_i64()],
        )
        .await?;
    Ok(())
}

/// The positions in `(after, through]` the database holds, with the chain at
/// each, in ascending order.
pub(crate) async fn chains(
    client: &impl GenericClient,
    repo: RepoId,
    kind: Kind,
    after: u64,
    through: u64,
) -> Result<Vec<(u64, [u8; 32])>, DbError> {
    let found = client
        .query(
            &format!(
                "{} WHERE repo_id = $1 AND sequence > $2 AND sequence <= $3 ORDER BY 1",
                positions(kind)
            ),
            &[&repo.as_i64(), &signed(after), &signed(through)],
        )
        .await?;
    found.iter().map(|row| position(row, kind)).collect()
}

fn positions(kind: Kind) -> &'static str {
    match kind {
        Kind::Log => "SELECT sequence, id FROM operations",
        Kind::Attestations => "SELECT sequence, chain FROM attestation_log",
    }
}

fn position(row: &tokio_postgres::Row, kind: Kind) -> Result<(u64, [u8; 32]), DbError> {
    let chain = match kind {
        Kind::Log => chain_from_hex(row.get(1))?,
        Kind::Attestations => chain_from_bytes(row.get(1))?,
    };
    let chain = chain.ok_or_else(|| DbError::Corrupt("a missing chain".to_owned()))?;
    Ok((unsigned(row.get(0))?, chain))
}

/// Up to `limit` positions at or below `through`, the highest first.
pub(crate) async fn below(
    client: &impl GenericClient,
    repo: RepoId,
    kind: Kind,
    through: u64,
    limit: i64,
) -> Result<Vec<(u64, [u8; 32])>, DbError> {
    let found = client
        .query(
            &format!(
                "{} WHERE repo_id = $1 AND sequence <= $2 ORDER BY 1 DESC LIMIT $3",
                positions(kind)
            ),
            &[&repo.as_i64(), &signed(through), &limit],
        )
        .await?;
    found.iter().map(|row| position(row, kind)).collect()
}

/// Moves the mark from `from` to `to`, up or down, unless another caller has
/// moved it since `from` was read.
pub(crate) async fn set_mark(
    client: &impl GenericClient,
    repo: RepoId,
    kind: Kind,
    from: Mark,
    to: Mark,
) -> Result<(), DbError> {
    let (sequence, chain) = match kind {
        Kind::Log => ("log_sequence", "log_chain"),
        Kind::Attestations => ("attestation_sequence", "attestation_chain"),
    };
    let bytes = |mark: Mark| mark.chain.map(|chain| chain.to_vec());
    client
        .execute(
            &format!(
                "UPDATE ledger_heads SET {sequence} = $2, {chain} = $3
                 WHERE repo_id = $1 AND {sequence} = $4 AND {chain} IS NOT DISTINCT FROM $5"
            ),
            &[
                &repo.as_i64(),
                &signed(to.sequence),
                &bytes(to),
                &signed(from.sequence),
                &bytes(from),
            ],
        )
        .await?;
    Ok(())
}

/// Blocks the repository, unless it is blocked already.
pub(crate) async fn block(
    client: &impl GenericClient,
    repo: RepoId,
    kind: Kind,
    epoch: u64,
    sequence: u64,
    now: SystemTime,
) -> Result<(), DbError> {
    client
        .execute(
            "UPDATE repositories
             SET blocked_at = $2, blocked_kind = $3, blocked_epoch = $4, blocked_sequence = $5
             WHERE repo_id = $1 AND blocked_at IS NULL",
            &[
                &repo.as_i64(),
                &now,
                &kind.number(),
                &signed(epoch),
                &signed(sequence),
            ],
        )
        .await?;
    Ok(())
}
