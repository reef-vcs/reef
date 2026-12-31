//! The ledger (ADR 0129 decision 8, G1): before a position is shown, the
//! bucket holds, under the repository's epoch, the chain at it and at every
//! position below it.
//!
//! `ledger_heads` marks a position this database has seen keyed, and the chain
//! it had there. It is the last one an ensure set, not the highest: it moves
//! down after a rollback. A chain at the mark that no longer matches says the
//! database's history moved under the mark, and then nothing below the mark is
//! taken on trust: the keys are read back down to the last one that agrees.

use std::sync::Arc;
use std::time::SystemTime;

use futures::{StreamExt as _, stream};
use hyper::body::Bytes;
use reef_store_core::names::RepoId;

use crate::bucket::{Attempts, BucketError, Client, Condition, Key, Owned};
use crate::db::ledger::{self, Kind, Mark};
use crate::db::{DbError, Pool, commit};
use crate::owner::{Held, Owner, Writes};

/// Positions read from the database at a time.
const WINDOW: u64 = 1000;
/// The same, walking down.
const BELOW: i64 = 64;
/// PUTs of one ensure in flight.
const IN_FLIGHT: usize = 16;

/// Why a position may not be shown.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LedgerError {
    /// The bucket holds another history here, or did before.
    #[error("the repository is blocked: the ledger holds another history")]
    Blocked,
    /// A key is missing and this replica may not write it.
    #[error("a position is not in the ledger, and this replica is not the bucket's owner")]
    NotOwner,
    /// The database lost a position between the read of the head and its
    /// keying, so nothing was keyed there.
    #[error("the database no longer holds every position up to the one asked for")]
    Moved,
    #[error(transparent)]
    Bucket(#[from] BucketError),
    #[error(transparent)]
    Db(#[from] DbError),
}

/// What a key holds, against the chain the database has at its position.
enum Read {
    Same,
    Other,
    Missing,
}

pub(crate) struct Ledger {
    pool: Pool,
    writes: Arc<Writes>,
    bucket: Arc<Client>,
    prefix: String,
    owner: Arc<Owner>,
}

/// `{prefix}l/{repo}/{log|att}/{epoch}/{sequence}`, so that keys sort by
/// epoch and then by sequence.
fn key_name(prefix: &str, repo: RepoId, kind: Kind, epoch: u64, sequence: u64) -> String {
    format!(
        "{prefix}l/{repo}/{}/{epoch:016x}/{sequence:016x}",
        kind.as_str()
    )
}

impl Ledger {
    pub(crate) fn new(
        pool: Pool,
        writes: Arc<Writes>,
        bucket: Arc<Client>,
        prefix: String,
        owner: Arc<Owner>,
    ) -> Self {
        Self {
            pool,
            writes,
            bucket,
            prefix,
            owner,
        }
    }

    /// Makes sure every position of `kind` up to `position` is keyed under
    /// `epoch`, or says why `position` may not be shown.
    pub(crate) async fn ensure(
        &self,
        repo: RepoId,
        kind: Kind,
        epoch: u64,
        position: u64,
        now: SystemTime,
    ) -> Result<(), LedgerError> {
        if position == 0 {
            return Ok(());
        }
        let state = self.pool.in_time(async {
            let client = self.pool.get().await?;
            let state = ledger::state(&*client, repo, kind).await;
            client.answered();
            state
        });
        let state = state
            .await?
            .ok_or_else(|| DbError::Corrupt("a repository has no ledger row".to_owned()))?;
        if state.blocked {
            return Err(LedgerError::Blocked);
        }
        let mut ensure = Ensure {
            ledger: self,
            held: self.owner.held(),
            repo,
            kind,
            epoch,
            now,
            saved: state.mark,
        };
        let agrees = state.mark.chain == state.chain_at_mark;
        if agrees && state.mark.sequence >= position {
            return Ok(());
        }
        let from = if agrees {
            state.mark
        } else {
            ensure
                .agreeing_at_or_below(state.mark.sequence.min(position))
                .await?
        };
        let (keyed, outcome) = ensure.key(from, position).await;
        // What the last window keyed before it stopped.
        ensure.save(keyed).await;
        outcome?;
        // The database may have lost rows since the head was read, and a
        // position is shown only once it is keyed.
        if keyed.sequence != position {
            tracing::warn!(
                repository_id = %repo,
                kind = kind.as_str(),
                epoch,
                sequence = position,
                "the database no longer holds every position up to this one"
            );
            return Err(LedgerError::Moved);
        }
        Ok(())
    }
}

/// Which positions to read.
#[derive(Clone, Copy)]
enum Span {
    /// Those in `(after, through]`, ascending.
    Window(u64, u64),
    /// Up to [`BELOW`] at or below this one, the highest first.
    Below(u64),
}

async fn chains_of(
    client: &impl tokio_postgres::GenericClient,
    repo: RepoId,
    kind: Kind,
    span: Span,
) -> Result<Vec<(u64, [u8; 32])>, DbError> {
    match span {
        Span::Window(after, through) => ledger::chains(client, repo, kind, after, through).await,
        Span::Below(through) => ledger::below(client, repo, kind, through, BELOW).await,
    }
}

/// The chains of `span`, committed, from a transaction whose row covers
/// `held`; `None` where it does not.
async fn committed_chains(
    client: &mut tokio_postgres::Client,
    owner: &Owner,
    held: &Held,
    repo: RepoId,
    kind: Kind,
    span: Span,
) -> Result<Option<Vec<(u64, [u8; 32])>>, DbError> {
    let tx = client.transaction().await?;
    ledger::lock_head(&tx, repo).await?;
    let row = owner.read_row(&tx).await?.map(|meta| meta.row);
    if !row.is_some_and(|row| owner.covers(held, &row)) {
        return Ok(None);
    }
    let chains = chains_of(&tx, repo, kind, span).await?;
    commit(tx).await?;
    Ok(Some(chains))
}

/// One ensure's repository, kind and epoch.
struct Ensure<'a> {
    ledger: &'a Ledger,
    /// The record the keys are written under, taken again before each read of
    /// positions; `None` for a replica that only reads them.
    held: Option<Held>,
    repo: RepoId,
    kind: Kind,
    epoch: u64,
    now: SystemTime,
    /// The mark as the database had it, or as this call last set it.
    saved: Mark,
}

impl Ensure<'_> {
    fn may_write(&self) -> bool {
        self.held
            .as_ref()
            .is_some_and(|held| self.ledger.owner.still(held))
    }

    /// Records that everything up to `keyed` is keyed, so that a call that
    /// stops after this does not leave the next one to start over. The keys
    /// are in the bucket and the mark only saves work, so a mark that is not
    /// set holds nothing back.
    ///
    /// Only the owner's database records it: `keyed` was read from a row that
    /// covered the record of the lease in `held`, which has to last still. The
    /// mark moves only from the value this call last saw.
    async fn save(&mut self, keyed: Mark) {
        if keyed == self.saved || !self.may_write() {
            return;
        }
        let (repo, kind, from) = (self.repo, self.kind, self.saved);
        self.saved = keyed;
        let marked = self.ledger.writes.run(move |client| async move {
            let marked = ledger::set_mark(&*client, repo, kind, from, keyed).await;
            client.answered();
            marked
        });
        if let Err(error) = self.ledger.pool.in_time(async { marked.await? }).await {
            tracing::warn!(repository_id = %repo, error = %error, "the ledger mark was not set");
        }
    }

    fn key_at(&self, sequence: u64) -> Result<Key, BucketError> {
        let name = key_name(
            &self.ledger.prefix,
            self.repo,
            self.kind,
            self.epoch,
            sequence,
        );
        Key::new(name).ok_or_else(|| BucketError::Setup("a ledger key cannot be named".to_owned()))
    }

    async fn read(&self, sequence: u64, chain: [u8; 32]) -> Result<Read, BucketError> {
        let found = self
            .ledger
            .bucket
            .get(&self.key_at(sequence)?, None)
            .await?;
        Ok(match found {
            Some((body, _)) if body[..] == chain => Read::Same,
            Some(_) => Read::Other,
            None => Read::Missing,
        })
    }

    /// Records that the bucket holds another history at `sequence`.
    async fn conflict(&self, sequence: u64) -> LedgerError {
        // Without a lease nothing has judged the server the rows came from,
        // and a block stays until `repo-reset`.
        if !self.may_write() {
            return LedgerError::NotOwner;
        }
        tracing::error!(
            repository_id = %self.repo,
            kind = self.kind.as_str(),
            epoch = self.epoch,
            sequence,
            "the ledger holds another history; the repository is blocked"
        );
        let (repo, kind, epoch, now) = (self.repo, self.kind, self.epoch, self.now);
        let blocked = self.ledger.writes.run(|client| async move {
            let blocked = ledger::block(&*client, repo, kind, epoch, sequence, now).await;
            client.answered();
            blocked
        });
        match self.ledger.pool.in_time(async { blocked.await? }).await {
            Ok(()) => LedgerError::Blocked,
            Err(error) => error.into(),
        }
    }

    /// The highest position at or below `through` whose key agrees with the
    /// database, as a mark; the empty mark when none does.
    async fn agreeing_at_or_below(&mut self, through: u64) -> Result<Mark, LedgerError> {
        let mut through = through;
        while through > 0 {
            let positions = self.positions(Span::Below(through)).await?;
            let Some((lowest, _)) = positions.last().copied() else {
                break;
            };
            for (sequence, chain) in positions {
                match self.read(sequence, chain).await? {
                    Read::Same => {
                        return Ok(Mark {
                            sequence,
                            chain: Some(chain),
                        });
                    }
                    Read::Other => return Err(self.conflict(sequence).await),
                    Read::Missing => {}
                }
            }
            through = lowest - 1;
        }
        Ok(Mark::default())
    }

    /// The database's chain at each position of `span`. A replica with a lease
    /// reads them from a row that covers the record it heard last, and commits
    /// the read before anything is made of it: a key written, or a key that
    /// differs taken for another history. A database of the same identity may
    /// have beaten since the call began, and then its rows no longer cover the
    /// record.
    async fn positions(&mut self, span: Span) -> Result<Vec<(u64, [u8; 32])>, LedgerError> {
        let (repo, kind) = (self.repo, self.kind);
        self.held = self.ledger.owner.held();
        let Some(held) = self.held.clone() else {
            let chains = self.ledger.pool.in_time(async {
                let client = self.ledger.pool.get().await?;
                let chains = chains_of(&*client, repo, kind, span).await;
                client.answered();
                chains
            });
            return Ok(chains.await?);
        };
        let owner = self.ledger.owner.clone();
        let read = self.ledger.writes.run(move |mut client| async move {
            let read = committed_chains(&mut client, &owner, &held, repo, kind, span).await;
            // A connection to a server that is behind is closed, as every idle
            // one has been.
            if !matches!(read, Ok(None)) {
                client.answered();
            }
            read
        });
        let read = self.ledger.pool.in_time(async { read.await? });
        read.await?.ok_or(LedgerError::NotOwner)
    }

    /// Creates or verifies the key of every position after `from` up to
    /// `position`, as far as the database holds them without a gap. Returns
    /// the last of the unbroken run that is keyed, and what stopped it.
    async fn key(&mut self, from: Mark, position: u64) -> (Mark, Result<(), LedgerError>) {
        let mut keyed = from;
        let mut after = from.sequence;
        while after < position {
            let through = position.min(after.saturating_add(WINDOW));
            // From the last position keyed on: its chain commits to all below
            // it, so another one there now is another history.
            let span = Span::Window(after.saturating_sub(1), through);
            let mut window = match self.positions(span).await {
                Ok(window) => window,
                Err(error) => return (keyed, Err(error)),
            };
            if after > 0 {
                let first = window
                    .first()
                    .map(|(sequence, chain)| (*sequence, Some(*chain)));
                if first != Some((after, keyed.chain)) {
                    return (keyed, Err(LedgerError::Moved));
                }
                window.remove(0);
            }
            let held = window
                .iter()
                .zip(after + 1..)
                .take_while(|((sequence, _), expected)| sequence == expected)
                .count();
            let gap = (held as u64) < through - after;
            window.truncate(held);
            let this = &*self;
            {
                let mut puts = stream::iter(window)
                    .map(|(sequence, chain)| async move {
                        (sequence, chain, this.put(sequence, chain).await)
                    })
                    .buffered(IN_FLIGHT);
                while let Some((sequence, chain, put)) = puts.next().await {
                    match put {
                        Ok(true) => {
                            keyed = Mark {
                                sequence,
                                chain: Some(chain),
                            };
                        }
                        Ok(false) => return (keyed, Err(self.conflict(sequence).await)),
                        Err(BucketError::Withheld) => return (keyed, Err(LedgerError::NotOwner)),
                        Err(error) => return (keyed, Err(error.into())),
                    }
                }
            }
            self.save(keyed).await;
            if gap {
                break;
            }
            after = through;
        }
        (keyed, Ok(()))
    }

    /// Whether the key at `sequence` holds `chain`, creating it if this
    /// replica may. A replica that may not only reads it.
    async fn put(&self, sequence: u64, chain: [u8; 32]) -> Result<bool, BucketError> {
        let may_write = || self.may_write();
        let written = self
            .ledger
            .bucket
            .put_own_with(
                &self.key_at(sequence)?,
                Bytes::copy_from_slice(&chain),
                Condition::IfNoneMatch,
                |body| body == chain,
                Attempts {
                    may_write: &may_write,
                    ..Attempts::default()
                },
            )
            .await?;
        Ok(matches!(written, Owned::Landed { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sort_by_epoch_then_sequence() {
        let repo = RepoId(0x00ff);
        let key = |epoch, sequence| key_name("p/", repo, Kind::Log, epoch, sequence);
        assert_eq!(
            key(1, 2),
            "p/l/00000000000000ff/log/0000000000000001/0000000000000002"
        );
        let ascending = [
            key(1, 1),
            key(1, 2),
            key(1, 10),
            key(1, u64::MAX),
            key(2, 1),
            key(16, 1),
        ];
        assert!(ascending.is_sorted(), "{ascending:#?}");
        assert!(
            key_name("", repo, Kind::Attestations, 1, 1).starts_with("l/00000000000000ff/att/")
        );
    }
}
