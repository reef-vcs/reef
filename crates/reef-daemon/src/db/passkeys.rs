//! Queries on `passkeys` (R3.43, ADR 0085): each person identity's
//! `WebAuthn` passkeys, machine-wide like `identities`. A removed passkey's row stays,
//! with when, why and through which web UI session it was removed; the
//! credential id and the fingerprint are unique among every row, removed
//! or not, so neither is ever registered again.

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension as _, Row, params, params_from_iter};

use super::evidence::{bytes_at, integer_at, text_at};
use super::identity::revoke_in;
use super::{Db, DbError, RevocationRow};
use crate::model::Timestamp;

/// What [`Db::use_passkey`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasskeyUsed {
    /// Recorded: the passkey as it is after.
    Used(Box<PasskeyRow>),
    /// Nothing: no live passkey has the id. A removal or a reset committed
    /// since the assertion's passkey was read.
    Removed,
    /// Nothing: the sign count is not above the passkey's last.
    CountNotAbove,
}

/// One row of `passkeys`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyRow {
    /// `pk_` and 16 hex digits.
    pub id: String,
    /// The person identity it verifies.
    pub identity_id: String,
    /// The `WebAuthn` credential id.
    pub credential_id: Vec<u8>,
    /// Its DER `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
    /// Its COSE algorithm.
    pub algorithm: i64,
    /// SHA-256 of `public_key`, lowercase hex.
    pub fingerprint: String,
    /// The RP ID it was registered at.
    pub rp_id: String,
    /// The label the person gave it.
    pub label: String,
    /// The authenticator's AAGUID, 32 hex digits.
    pub aaguid: String,
    /// The last sign count an accepted ceremony reported.
    pub sign_count: u32,
    /// When it was added.
    pub created_at: Timestamp,
    /// The web UI session it was added through.
    pub created_web_session: Option<String>,
    /// When an accepted assertion last used it.
    pub last_used_at: Option<Timestamp>,
    /// When it was removed.
    pub removed_at: Option<Timestamp>,
    /// Why: `removed`, with the remover's reason after a colon when given,
    /// or `reset`, likewise.
    pub removed_reason: Option<String>,
    /// The web UI session that removed it.
    pub removed_web_session: Option<String>,
    /// The exact origin it was registered at (R3.40); `None` for the local
    /// web UI, whose runs serve at names under `reef.localhost`.
    pub origin: Option<String>,
    /// The paired device's token that added it (R3.40).
    pub created_remote_token: Option<String>,
    /// The paired device's token that removed it (R3.40).
    pub removed_remote_token: Option<String>,
}

/// Who removes a passkey, as [`Db::remove_passkey`] records it.
#[derive(Clone, Copy, Debug)]
pub enum PasskeyRemover<'a> {
    /// A local web UI session.
    Web(&'a str),
    /// A paired device's token (R3.40).
    Device(&'a str),
}

/// What [`Db::insert_passkey`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasskeyInserted {
    /// It is stored.
    Stored,
    /// Nothing: the identity holds its limit of live passkeys.
    Full,
    /// Nothing: a live passkey has the credential id or the fingerprint.
    Exists(String),
}

const COLUMNS: &str = "id, identity_id, credential_id, public_key, algorithm, fingerprint, \
     rp_id, label, aaguid, sign_count, created_at, created_web_session, last_used_at, \
     removed_at, removed_reason, removed_web_session, origin, created_remote_token, \
     removed_remote_token";

fn optional_time(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<Timestamp>> {
    Ok(match row.get::<_, SqlValue>(idx)? {
        SqlValue::Integer(at) => Some(Timestamp(at)),
        _ => None,
    })
}

fn passkey_from(row: &Row<'_>) -> rusqlite::Result<PasskeyRow> {
    Ok(PasskeyRow {
        id: text_at(row, 0)?.unwrap_or_default(),
        identity_id: text_at(row, 1)?.unwrap_or_default(),
        credential_id: bytes_at(row, 2)?.unwrap_or_default(),
        public_key: bytes_at(row, 3)?.unwrap_or_default(),
        algorithm: integer_at(row, 4)?,
        fingerprint: text_at(row, 5)?.unwrap_or_default(),
        rp_id: text_at(row, 6)?.unwrap_or_default(),
        label: text_at(row, 7)?.unwrap_or_default(),
        aaguid: text_at(row, 8)?.unwrap_or_default(),
        sign_count: u32::try_from(integer_at(row, 9)?).unwrap_or(u32::MAX),
        created_at: Timestamp(integer_at(row, 10)?),
        created_web_session: text_at(row, 11)?,
        last_used_at: optional_time(row, 12)?,
        removed_at: optional_time(row, 13)?,
        removed_reason: text_at(row, 14)?,
        removed_web_session: text_at(row, 15)?,
        origin: text_at(row, 16)?,
        created_remote_token: text_at(row, 17)?,
        removed_remote_token: text_at(row, 18)?,
    })
}

impl Db {
    /// Passkeys, by identity and then oldest added first: `identity_id`'s,
    /// or every identity's; removed ones only with `include_removed`.
    pub fn passkeys(
        &self,
        identity_id: Option<&str>,
        include_removed: bool,
    ) -> Result<Vec<PasskeyRow>, DbError> {
        let mut sql = format!("SELECT {COLUMNS} FROM passkeys WHERE 1 = 1");
        let mut values: Vec<SqlValue> = Vec::new();
        if let Some(identity) = identity_id {
            sql.push_str(" AND identity_id = ?");
            values.push(SqlValue::Text(identity.to_owned()));
        }
        if !include_removed {
            sql.push_str(" AND removed_at IS NULL");
        }
        sql.push_str(" ORDER BY identity_id, created_at, id");
        self.with(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(values), passkey_from)?
                .collect()
        })
    }

    /// The passkey with the id, removed or not.
    pub fn passkey(&self, id: &str) -> Result<Option<PasskeyRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM passkeys WHERE id = ?1"),
                [id],
                passkey_from,
            )
            .optional()
        })
    }

    /// The passkeys with these ids, removed or not; unknown ids are absent.
    pub fn passkeys_by_id(&self, ids: &[&str]) -> Result<Vec<PasskeyRow>, DbError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; ids.len()].join(", ");
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM passkeys WHERE id IN ({marks})"
            ))?;
            stmt.query_map(params_from_iter(ids), passkey_from)?
                .collect()
        })
    }

    /// Whether a passkey, removed or not, has the id.
    pub fn passkey_id_taken(&self, id: &str) -> Result<bool, DbError> {
        Ok(self.passkey(id)?.is_some())
    }

    /// Stores `row` unless its identity already holds `limit` live
    /// passkeys, or any passkey, removed or not, had its credential id or
    /// its fingerprint.
    pub fn insert_passkey(
        &self,
        row: &PasskeyRow,
        limit: usize,
    ) -> Result<PasskeyInserted, DbError> {
        self.in_transaction(|tx| {
            let live: i64 = tx.query_row(
                "SELECT count(*) FROM passkeys WHERE identity_id = ?1 AND removed_at IS NULL",
                [&row.identity_id],
                |found| found.get(0),
            )?;
            if usize::try_from(live).unwrap_or(usize::MAX) >= limit {
                return Ok(PasskeyInserted::Full);
            }
            // Neither a credential id nor a public key is registered again,
            // even after its passkey was removed. A registration that reuses
            // a person's credential id with another key would pass for the
            // person's authenticator wherever only the id is compared. One
            // that reuses a removed passkey's public key needs no private
            // key (attestation `none` proves no possession), and would bring
            // back what a removal or reset ended: the fingerprint a policy
            // pins, and any touch it approved before.
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM passkeys
                     WHERE credential_id = ?1 OR fingerprint = ?2
                     ORDER BY removed_at IS NULL DESC LIMIT 1",
                    params![row.credential_id, row.fingerprint],
                    |found| found.get(0),
                )
                .optional()?;
            if let Some(id) = existing {
                return Ok(PasskeyInserted::Exists(id));
            }
            tx.execute(
                &format!(
                    "INSERT INTO passkeys ({COLUMNS})
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, NULL, NULL,
                             NULL, ?13, ?14, NULL)"
                ),
                params![
                    row.id,
                    row.identity_id,
                    row.credential_id,
                    row.public_key,
                    row.algorithm,
                    row.fingerprint,
                    row.rp_id,
                    row.label,
                    row.aaguid,
                    row.sign_count,
                    row.created_at,
                    row.created_web_session,
                    row.origin,
                    row.created_remote_token,
                ],
            )?;
            Ok(PasskeyInserted::Stored)
        })
    }

    /// Records an accepted assertion by live passkey `id` with `sign_count`
    /// at `at`, only when the count went up, or it and the stored one are
    /// both 0 (an authenticator that keeps none).
    pub fn use_passkey(
        &self,
        id: &str,
        sign_count: u32,
        at: Timestamp,
    ) -> Result<PasskeyUsed, DbError> {
        self.in_transaction(|tx| {
            let live = tx
                .query_row(
                    &format!("SELECT {COLUMNS} FROM passkeys WHERE id = ?1 AND removed_at IS NULL"),
                    [id],
                    passkey_from,
                )
                .optional()?;
            let Some(mut row) = live else {
                return Ok(PasskeyUsed::Removed);
            };
            let counted = row.sign_count < sign_count || (row.sign_count == 0 && sign_count == 0);
            if !counted {
                return Ok(PasskeyUsed::CountNotAbove);
            }
            tx.execute(
                "UPDATE passkeys SET sign_count = ?2, last_used_at = ?3 WHERE id = ?1",
                params![id, sign_count, at],
            )?;
            row.sign_count = sign_count;
            row.last_used_at = Some(at);
            Ok(PasskeyUsed::Used(Box::new(row)))
        })
    }

    /// Removes live passkey `id` at `at`; the passkey as it is after, or
    /// `None` when no live passkey has the id.
    pub fn remove_passkey(
        &self,
        id: &str,
        at: Timestamp,
        reason: &str,
        by: PasskeyRemover<'_>,
    ) -> Result<Option<PasskeyRow>, DbError> {
        let (web_session, remote_token) = match by {
            PasskeyRemover::Web(session) => (Some(session), None),
            PasskeyRemover::Device(token) => (None, Some(token)),
        };
        self.in_transaction(|tx| {
            let removed = tx.execute(
                "UPDATE passkeys SET removed_at = ?2, removed_reason = ?3, removed_web_session = ?4,
                                     removed_remote_token = ?5
                 WHERE id = ?1 AND removed_at IS NULL",
                params![id, at, reason, web_session, remote_token],
            )?;
            if removed == 0 {
                return Ok(None);
            }
            Ok(tx
                .query_row(
                    &format!("SELECT {COLUMNS} FROM passkeys WHERE id = ?1"),
                    [id],
                    passkey_from,
                )
                .optional()?)
        })
    }

    /// Removes every live passkey of `identity_id` at `at` and revokes,
    /// from `at`, the unrevoked, unexpired session keys that any of its
    /// passkeys certified, removed ones included, in one transaction: a key
    /// stored before it is revoked, and one stored after it is refused
    /// (`insert_session_key`). The passkeys it removed as they are after,
    /// and the ids of the keys revoked.
    pub fn reset_passkeys(
        &self,
        identity_id: &str,
        at: Timestamp,
        reason: &str,
    ) -> Result<(Vec<PasskeyRow>, Vec<String>), DbError> {
        self.in_transaction(|tx| {
            let ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM passkeys WHERE identity_id = ?1 AND removed_at IS NULL",
                )?;
                stmt.query_map([identity_id], |found| found.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            tx.execute(
                "UPDATE passkeys SET removed_at = ?2, removed_reason = ?3
                 WHERE identity_id = ?1 AND removed_at IS NULL",
                params![identity_id, at, reason],
            )?;
            let marks = vec!["?"; ids.len()].join(", ");
            let rows: Vec<PasskeyRow> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {COLUMNS} FROM passkeys WHERE id IN ({marks})
                     ORDER BY created_at, id"
                ))?;
                stmt.query_map(params_from_iter(&ids), passkey_from)?
                    .collect::<rusqlite::Result<_>>()?
            };
            let keys: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT key_id FROM session_keys
                     WHERE passkey_id IN (SELECT id FROM passkeys WHERE identity_id = ?1)
                       AND not_after >= ?2 AND revoked_at IS NULL
                     ORDER BY issued_at, key_id",
                )?;
                stmt.query_map(params![identity_id, at], |found| found.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let revocation = RevocationRow {
                revoked_at: at,
                invalid_from: at,
                reason: Some(reason.to_owned()),
            };
            for key in &keys {
                revoke_in(tx, "session_keys", "key_id", key, &revocation)?;
            }
            Ok((rows, keys))
        })
    }
}
