//! Where a store's log has got to, and whether an answer contradicts what it
//! has already said (ADR 0127 decision 13).

use std::sync::{Mutex, PoisonError};

use crate::error::{BoxError, SyncError};

/// A store repository's epoch and highest `head_sequence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    /// Raised by one each time the store is restored from a backup.
    pub epoch: u64,
    /// The store's highest operation sequence.
    pub sequence: u64,
}

impl Position {
    /// Refuses an answer at `got` to a request sent while `saved` was the
    /// saved position.
    ///
    /// The position saved when the request was sent, not the newest one:
    /// with several requests in flight, an answer older than one that
    /// arrived first is not a rollback.
    pub(crate) fn check(saved: Option<Position>, got: Position) -> Result<(), SyncError> {
        let Some(saved) = saved else {
            return Ok(());
        };
        if got.epoch > saved.epoch {
            Err(SyncError::StoreRestored { epoch: got.epoch })
        } else if got.epoch < saved.epoch || got.sequence < saved.sequence {
            Err(SyncError::StoreRolledBack { saved, got })
        } else {
            Ok(())
        }
    }
}

/// The saved position of one store repository. A daemon keeps it in its
/// database, so that a restart still refuses a rolled-back store.
pub trait PositionBook: Send + Sync {
    /// The saved position; `None` before the first answer.
    fn saved(&self) -> Result<Option<Position>, BoxError>;

    /// Saves `position` when none is saved, or when it is ahead of the saved
    /// one in the same epoch. An implementation changes nothing otherwise, so
    /// that an older answer arriving late never moves the position back.
    fn advance(&self, position: Position) -> Result<(), BoxError>;
}

/// A [`PositionBook`] that lasts as long as the process.
#[derive(Debug, Default)]
pub struct MemoryPositions(Mutex<Option<Position>>);

impl PositionBook for MemoryPositions {
    fn saved(&self) -> Result<Option<Position>, BoxError> {
        Ok(*self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn advance(&self, position: Position) -> Result<(), BoxError> {
        let mut saved = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match saved.as_mut() {
            None => *saved = Some(position),
            Some(current) if current.epoch == position.epoch => {
                current.sequence = current.sequence.max(position.sequence);
            }
            Some(_) => {}
        }
        Ok(())
    }
}
