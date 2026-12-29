//! What the ownership fence is made of: the ids, the database's own fields and
//! the record in the bucket at `meta/owner` (ADR 0129 decision 8).

use std::fmt;

use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};

/// 128 random bits: a store id, an owner id or a write id. Written as 32
/// lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Id(pub(crate) [u8; 16]);

impl Id {
    /// A fresh id.
    pub(crate) fn random() -> Result<Self, ring::error::Unspecified> {
        let mut bytes = [0_u8; 16];
        SystemRandom::new().fill(&mut bytes)?;
        Ok(Self(bytes))
    }

    /// The id in a `bytea` column of 16 bytes.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&reef_store_core::names::hex_of(&self.0))
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let wrong = "an id is 32 lowercase hex digits";
        if !reef_store_core::names::is_lower_hex(&text, 32) {
            return Err(wrong);
        }
        let value = u128::from_str_radix(&text, 16).map_err(|_| wrong)?;
        Ok(Self(value.to_be_bytes()))
    }
}

/// What tells one database from a copy of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct DbIdentity {
    /// `pg_control_system()`'s, or `ownership.system_identifier`.
    pub(crate) system_identifier: u64,
    /// The database's oid.
    pub(crate) database_oid: u32,
    /// `ownership.instance`, by default the configured `host:port/dbname`.
    pub(crate) instance: String,
}

/// The body of `meta/owner`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct OwnerRecord {
    /// The store this record belongs to.
    pub(crate) store_id: Id,
    /// Chosen at each takeover.
    pub(crate) owner_id: Id,
    /// Advanced by the heartbeat.
    pub(crate) generation: u64,
    /// The writer's own, so that it recognizes a write it got no answer to.
    pub(crate) write_id: Id,
    /// The owning database.
    pub(crate) identity: DbIdentity,
    /// Informational.
    pub(crate) heartbeat_ms: i64,
}

/// A generation and `write_id` committed to the database before the PUT that
/// carries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Pending {
    pub(crate) generation: u64,
    pub(crate) write_id: Id,
}

/// The ownership fields of `store_meta`, read in one statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Row {
    pub(crate) store_id: Id,
    pub(crate) owner_id: Id,
    pub(crate) generation: u64,
    pub(crate) pending: Option<Pending>,
}

/// What the model renumbers, so that two states that differ only in their
/// numbers are one.
#[cfg(test)]
pub(crate) trait Visit {
    fn generation(&mut self, generation: &mut u64);
    fn write_id(&mut self, write_id: &mut Id);
    fn etag(&mut self, etag: &mut String);

    fn record(&mut self, record: &mut OwnerRecord) {
        self.generation(&mut record.generation);
        self.write_id(&mut record.write_id);
    }

    fn pending(&mut self, pending: &mut Pending) {
        self.generation(&mut pending.generation);
        self.write_id(&mut pending.write_id);
    }
}
