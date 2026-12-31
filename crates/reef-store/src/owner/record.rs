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
    /// What the owner calls the bucket and prefix this record is in, so that a
    /// copy of the store's files is told from them. `None` in a record an
    /// older build wrote, until the owner's next beat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) home: Option<String>,
    /// Informational.
    pub(crate) heartbeat_ms: i64,
}

/// What a record has to name for a replica to act under it: its database, and
/// its bucket.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Here {
    pub(crate) identity: DbIdentity,
    /// [`BucketConfig::home`](crate::config::BucketConfig)'s.
    pub(crate) home: String,
}

impl OwnerRecord {
    /// Whether it names the database and the bucket of `here`.
    pub(crate) fn names(&self, here: &Here) -> bool {
        self.identity == here.identity && self.home_is(&here.home)
    }

    /// Whether it calls its bucket `home`, or by no name at all.
    pub(crate) fn home_is(&self, home: &str) -> bool {
        self.home.as_ref().is_none_or(|recorded| recorded == home)
    }

    /// Whether `row` came from the database the record names, and holds the
    /// commit that came before the record's PUT. A row that does not is an old
    /// server's, a rewound database's or another owner's.
    pub(crate) fn covered_by(&self, row: &Row) -> bool {
        row.is_of(&self.identity)
            && self.store_id == row.store_id
            && self.owner_id == row.owner_id
            && (row.generation > self.generation
                || (row.generation == self.generation && row.write_id == self.write_id))
    }
}

/// The ownership fields of `store_meta`, read in one statement with what the
/// database that answers says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Row {
    pub(crate) store_id: Id,
    pub(crate) owner_id: Id,
    /// The generation and `write_id` this database last committed, whose PUT
    /// may not have landed.
    pub(crate) generation: u64,
    pub(crate) write_id: Id,
    /// [`DbIdentity::system_identifier`].
    pub(crate) system_identifier: u64,
    /// [`DbIdentity::database_oid`].
    pub(crate) database_oid: u32,
}

impl Row {
    /// Whether the database this row came from is the one `identity` is of.
    pub(crate) fn is_of(&self, identity: &DbIdentity) -> bool {
        self.database_oid == identity.database_oid
            && self.system_identifier == identity.system_identifier
    }
}
