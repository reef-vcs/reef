//! Queries on `push_subscriptions` (R3.40, ADR 0119): a paired device's Web
//! Push subscription and the raise cursor the sender keeps. One row per
//! device and one per endpoint; subscribing again replaces the row and
//! clears its cursor, so the first board after it is quiet. A revoked or
//! expired token's row is deleted by the revoke's hook and by
//! [`Db::sweep_push_subscriptions`], and by SQLite when the token's row
//! goes.

use rand::RngExt as _;
use rusqlite::{OptionalExtension as _, Row, params};

use super::{Db, DbError};
use crate::model::Timestamp;

const COLUMNS: &str = "id, token_id, endpoint, p256dh, auth, vapid_key, raise_epoch, \
                       raised_through, created_at, last_sent_at, last_status, last_error, \
                       failing_since";

/// How far the raise ledger has been announced to one subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// The ledger these numbers are from (`WatchInboxResponse.raise_epoch`).
    pub epoch: String,
    /// The largest raise announced.
    pub through: u64,
}

/// One device's stored subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushRow {
    /// `psh_` and 16 hex characters.
    pub id: String,
    /// The device token it belongs to.
    pub token_id: String,
    /// The push service's endpoint.
    pub endpoint: String,
    /// The phone's 65-byte uncompressed P-256 point.
    pub p256dh: Vec<u8>,
    /// The subscription's 16-byte auth secret.
    pub auth: Vec<u8>,
    /// The fingerprint of the VAPID key it was made for.
    pub vapid_key: String,
    /// The raise ledger's news line; `None` until the first ready board.
    pub cursor: Option<Cursor>,
    /// When it was stored.
    pub created_at: Timestamp,
    /// The last message's time.
    pub last_sent_at: Option<Timestamp>,
    /// The last message's HTTP status; 0 for no answer.
    pub last_status: Option<u16>,
    /// The daemon's words for the last refusal or failure.
    pub last_error: Option<String>,
    /// Since when deliveries have failed.
    pub failing_since: Option<Timestamp>,
}

/// A subscription to store; the row's id and cursor are the daemon's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPushRow {
    /// The device token.
    pub token_id: String,
    /// The push service's endpoint, already checked by `outbound`.
    pub endpoint: String,
    /// The phone's 65-byte uncompressed P-256 point.
    pub p256dh: Vec<u8>,
    /// The subscription's 16-byte auth secret.
    pub auth: Vec<u8>,
    /// The fingerprint of the daemon's current VAPID key.
    pub vapid_key: String,
}

/// What one message's delivery gave, as the row records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushResult {
    /// When it was sent.
    pub sent_at: Timestamp,
    /// The HTTP status; 0 for no answer.
    pub status: u16,
    /// The daemon's words, for a refusal or a failure.
    pub error: Option<String>,
    /// Since when deliveries have failed; `None` for an accepted message.
    pub failing_since: Option<Timestamp>,
}

fn row_of(row: &Row<'_>) -> rusqlite::Result<PushRow> {
    Ok(PushRow {
        id: row.get(0)?,
        token_id: row.get(1)?,
        endpoint: row.get(2)?,
        p256dh: row.get(3)?,
        auth: row.get(4)?,
        vapid_key: row.get(5)?,
        cursor: match (
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ) {
            (Some(epoch), Some(through)) => Some(Cursor {
                epoch,
                through: u64::try_from(through).unwrap_or(0),
            }),
            _ => None,
        },
        created_at: row.get(8)?,
        last_sent_at: row.get(9)?,
        last_status: row
            .get::<_, Option<i64>>(10)?
            .and_then(|status| u16::try_from(status).ok()),
        last_error: row.get(11)?,
        failing_since: row.get(12)?,
    })
}

/// A new id: `psh_` and 8 bytes from the thread's CSPRNG, hex.
fn new_id() -> String {
    use std::fmt::Write as _;
    let bytes: [u8; 8] = rand::rng().random();
    let mut id = String::from("psh_");
    for byte in bytes {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

impl Db {
    /// Every subscription, oldest first.
    pub fn push_subscriptions(&self) -> Result<Vec<PushRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM push_subscriptions ORDER BY created_at, id"
            ))?;
            let rows = statement.query_map([], row_of)?;
            rows.collect()
        })
    }

    /// The subscription of `token_id`, if it has one.
    pub fn push_subscription(&self, token_id: &str) -> Result<Option<PushRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM push_subscriptions WHERE token_id = ?1"),
                [token_id],
                row_of,
            )
            .optional()
        })
    }

    /// Stores `new` for its device, replacing that device's subscription or
    /// one another device had at the same endpoint. The replacement's cursor
    /// is cleared: its first board is quiet.
    pub fn upsert_push_subscription(&self, new: &NewPushRow) -> Result<PushRow, DbError> {
        self.in_transaction(|tx| {
            tx.execute(
                "DELETE FROM push_subscriptions WHERE token_id = ?1 OR endpoint = ?2",
                (&new.token_id, &new.endpoint),
            )?;
            let row = PushRow {
                id: new_id(),
                token_id: new.token_id.clone(),
                endpoint: new.endpoint.clone(),
                p256dh: new.p256dh.clone(),
                auth: new.auth.clone(),
                vapid_key: new.vapid_key.clone(),
                cursor: None,
                created_at: Timestamp::now(),
                last_sent_at: None,
                last_status: None,
                last_error: None,
                failing_since: None,
            };
            tx.execute(
                "INSERT INTO push_subscriptions (id, token_id, endpoint, p256dh, auth, vapid_key, \
                 created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                (
                    &row.id,
                    &row.token_id,
                    &row.endpoint,
                    &row.p256dh,
                    &row.auth,
                    &row.vapid_key,
                    row.created_at,
                ),
            )?;
            let inserted = tx.query_row(
                &format!("SELECT {COLUMNS} FROM push_subscriptions WHERE id = ?1"),
                [&row.id],
                row_of,
            )?;
            Ok(inserted)
        })
    }

    /// Deletes the subscription of `token_id`; whether one was there.
    pub fn delete_push_subscription(&self, token_id: &str) -> Result<bool, DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM push_subscriptions WHERE token_id = ?1",
                [token_id],
            )
            .map(|removed| removed > 0)
        })
    }

    /// Whether the device `token_id` has a subscription.
    pub fn has_push_subscription(&self, token_id: &str) -> Result<bool, DbError> {
        self.with(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM push_subscriptions WHERE token_id = ?1)",
                [token_id],
                |row| row.get(0),
            )
        })
    }

    /// Moves the subscription's raise cursor, after a message it accepted.
    pub fn set_push_cursor(&self, id: &str, cursor: &Cursor) -> Result<(), DbError> {
        let through = i64::try_from(cursor.through).unwrap_or(i64::MAX);
        self.with(|conn| {
            conn.execute(
                "UPDATE push_subscriptions SET raise_epoch = ?2, raised_through = ?3 WHERE id = ?1",
                params![id, cursor.epoch, through],
            )
            .map(drop)
        })
    }

    /// Records the last message's delivery. An accepted message clears
    /// `failing_since`; a failure keeps the first failure's time.
    pub fn set_push_result(&self, id: &str, result: &PushResult) -> Result<(), DbError> {
        let status = i64::from(result.status);
        self.with(|conn| {
            conn.execute(
                "UPDATE push_subscriptions SET last_sent_at = ?2, last_status = ?3, \
                 last_error = ?4, failing_since = ?5 WHERE id = ?1",
                params![
                    id,
                    result.sent_at,
                    status,
                    result.error,
                    result.failing_since
                ],
            )
            .map(drop)
        })
    }

    /// Deletes every subscription, for `[remote] push = false`; how many
    /// went.
    pub fn clear_push_subscriptions(&self) -> Result<usize, DbError> {
        self.with(|conn| conn.execute("DELETE FROM push_subscriptions", []))
    }

    /// Deletes every subscription whose token is revoked or expired at
    /// `now`; how many went.
    pub fn sweep_push_subscriptions(&self, now: Timestamp) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM push_subscriptions WHERE token_id IN (SELECT id FROM remote_tokens \
                 WHERE revoked_at IS NOT NULL OR (expires_at IS NOT NULL AND expires_at <= ?1))",
                [now],
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::remote_tokens::{Digest, RemoteTokenRow, TokenScope};

    fn token(
        id: &str,
        expires_at: Option<Timestamp>,
        revoked_at: Option<Timestamp>,
    ) -> RemoteTokenRow {
        RemoteTokenRow {
            id: id.to_owned(),
            name: id.to_owned(),
            scope: TokenScope::Device,
            digest: Digest::default(),
            previous_digest: None,
            previous_until: None,
            created_at: Timestamp(1),
            expires_at,
            rotated_at: None,
            revoked_at,
            last_used_at: None,
            last_used_from: None,
            identity_id: None,
            device_origin: Some("https://mac.example:7470".to_owned()),
        }
    }

    fn new(token_id: &str, endpoint: &str) -> NewPushRow {
        NewPushRow {
            token_id: token_id.to_owned(),
            endpoint: endpoint.to_owned(),
            p256dh: vec![4; 65],
            auth: vec![7; 16],
            vapid_key: "fingerprint".to_owned(),
        }
    }

    fn db() -> Db {
        let db = Db::open_in_memory().unwrap();
        for id in ["psh_a", "psh_b"] {
            db.insert_remote_token(&token(id, None, None), None)
                .unwrap();
        }
        db
    }

    #[test]
    fn a_row_round_trips_and_its_cursor_moves() {
        let db = db();
        let row = db
            .upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/x"))
            .unwrap();
        assert_eq!(row.p256dh, vec![4; 65]);
        assert_eq!(row.cursor, None);
        let cursor = Cursor {
            epoch: "epoch".to_owned(),
            through: 9,
        };
        db.set_push_cursor(&row.id, &cursor).unwrap();
        db.set_push_result(
            &row.id,
            &PushResult {
                sent_at: Timestamp(100),
                status: 201,
                error: None,
                failing_since: None,
            },
        )
        .unwrap();
        let read = db.push_subscription("psh_a").unwrap().unwrap();
        assert_eq!(read.cursor, Some(cursor));
        assert_eq!(read.last_status, Some(201));
        assert_eq!(read.last_sent_at, Some(Timestamp(100)));
    }

    #[test]
    fn subscribing_again_replaces_the_row_and_clears_the_cursor() {
        let db = db();
        let first = db
            .upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/x"))
            .unwrap();
        db.set_push_cursor(
            &first.id,
            &Cursor {
                epoch: "e".to_owned(),
                through: 4,
            },
        )
        .unwrap();
        let second = db
            .upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/y"))
            .unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(second.endpoint, "https://fcm.googleapis.com/y");
        assert_eq!(second.cursor, None);
        assert_eq!(db.push_subscriptions().unwrap().len(), 1);
    }

    #[test]
    fn an_endpoint_moves_to_its_new_device() {
        let db = db();
        db.upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/x"))
            .unwrap();
        db.upsert_push_subscription(&new("psh_b", "https://fcm.googleapis.com/x"))
            .unwrap();
        assert!(db.push_subscription("psh_a").unwrap().is_none());
        assert!(db.push_subscription("psh_b").unwrap().is_some());
    }

    #[test]
    fn deleting_a_token_deletes_its_row() {
        let db = db();
        db.upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/x"))
            .unwrap();
        db.with(|conn| {
            conn.execute("DELETE FROM remote_tokens WHERE id = ?1", ["psh_a"])
                .map(drop)
        })
        .unwrap();
        assert_eq!(db.push_subscriptions().unwrap().len(), 0);
    }

    #[test]
    fn the_sweep_deletes_a_revoked_or_expired_tokens_row() {
        let db = db();
        db.upsert_push_subscription(&new("psh_a", "https://fcm.googleapis.com/a"))
            .unwrap();
        db.insert_remote_token(&token("psh_c", Some(Timestamp(5)), None), None)
            .unwrap();
        db.upsert_push_subscription(&new("psh_c", "https://fcm.googleapis.com/c"))
            .unwrap();
        db.upsert_push_subscription(&new("psh_b", "https://fcm.googleapis.com/b"))
            .unwrap();
        db.revoke_remote_token("psh_b", Timestamp(1)).unwrap();
        assert_eq!(db.sweep_push_subscriptions(Timestamp(10)).unwrap(), 2);
        assert!(db.push_subscription("psh_a").unwrap().is_some());
        assert!(db.push_subscriptions().unwrap().len() <= 1);
        // A live row survives, and an endpoint it already holds accepts a
        // second sweep.
        assert_eq!(db.sweep_push_subscriptions(Timestamp(10)).unwrap(), 0);
    }
}
