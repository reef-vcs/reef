//! One-use touches for a web undo and a web revert (#478, ADR 0118): the
//! daemon issues a challenge for one write at one page, records it by its
//! digest in `web_touches` for [`TOUCH_LIFETIME`], and a write takes it with
//! one `UPDATE` that needs it unspent and unexpired. A touch made and not
//! sent, sent again, sent by another page, or sent after a restart changes
//! nothing.

use std::sync::atomic::Ordering;
use std::time::Duration;

use rand::RngExt as _;
use serde::{Deserialize, Serialize};

use super::IdentityError;
use super::passkeys::PageOrigin;
use crate::db::{Db, Took, TouchRow};
use crate::model::{RepoId, Timestamp};

/// How long a web undo's or revert's challenge is accepted (#478).
pub const TOUCH_LIFETIME: Duration = Duration::from_mins(2);
/// Unspent, unexpired challenges per starter; a start past it deletes that
/// starter's oldest.
pub const MAX_PENDING_PER_STARTER: usize = 8;
/// Unspent, unexpired challenges in all; a start past it deletes the oldest
/// of them.
pub const MAX_PENDING: usize = 256;
/// Rows in all, spent and expired ones included; a start past it deletes
/// the oldest rows.
pub const MAX_ROWS: usize = 1_024;
/// How long a row is kept after it expires, so a late try reads "expired",
/// not "unknown".
pub const KEEP_EXPIRED: Duration = Duration::from_hours(1);

/// `duration` in whole milliseconds, as `Identities::touch_lifetime` holds
/// it.
pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Who started a touch: a local web UI session, or a paired device's token
/// (R3.40). Only the same one may use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Starter {
    /// A web UI session's.
    Web(String),
    /// A paired device's token.
    Device(String),
}

impl Starter {
    /// Its `web_touches.starter` value: `web:<session>` or
    /// `device:<token id>`.
    pub(crate) fn as_column(&self) -> String {
        match self {
            Starter::Web(session) => format!("web:{session}"),
            Starter::Device(token) => format!("device:{token}"),
        }
    }
}

/// What a touch approves, as the daemon resolved it when it issued the
/// challenge; stored as JSON (`{"undo":{…}}`, `{"revert":{…}}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approves {
    /// The undo of `operation`, by its full id, in `repo`.
    Undo {
        /// The repository's id.
        repo: String,
        /// The operation's full id.
        operation: String,
    },
    /// The revert of `commits` onto `destination` at `head` in `repo`.
    Revert {
        /// The repository's id.
        repo: String,
        /// The destination, as resolved.
        destination: String,
        /// The destination head the page showed.
        head: String,
        /// The commits, in request order.
        commits: Vec<String>,
    },
}

impl Approves {
    /// The write it approves, for messages: `undo` or `revert`.
    pub(crate) fn write(&self) -> &'static str {
        match self {
            Approves::Undo { .. } => "undo",
            Approves::Revert { .. } => "revert",
        }
    }

    fn stored(&self) -> Result<String, IdentityError> {
        serde_json::to_string(self).map_err(|error| {
            IdentityError::Task(format!("a touch's approval does not encode: {error}"))
        })
    }

    fn read(stored: &str) -> Result<Approves, IdentityError> {
        serde_json::from_str(stored).map_err(|error| {
            IdentityError::Task(format!(
                "a stored touch's approval does not decode: {error}"
            ))
        })
    }
}

/// A challenge taken for a write: what `presence` checks the assertion
/// against.
#[derive(Clone, Debug)]
pub(crate) struct Taken {
    /// The 32 bytes the start returned, which the request sent back.
    pub nonce: [u8; 32],
    /// The page the person started it at.
    pub page: PageOrigin,
    /// The identity it was issued to.
    pub identity_id: String,
}

/// Why a challenge cannot be used, in the words `PASSKEY_ASSERTION_INVALID`
/// with check `challenge` carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaleTouch {
    /// No row has it: never issued, or a newer start's cap deleted it.
    Unknown,
    /// It was used already.
    Spent,
    /// Its time ran out.
    Expired,
    /// Another page or session started it.
    OtherPage,
}

/// The refusal `touch` is: `PASSKEY_ASSERTION_INVALID` with check
/// `challenge`, for a `write` that is `undo` or `revert`.
fn stale(touch: StaleTouch, write: &str) -> IdentityError {
    let message = match touch {
        StaleTouch::Unknown => {
            format!("no {write} was started with this challenge, or a newer start replaced it")
        }
        StaleTouch::Spent => "this challenge was used already".to_owned(),
        StaleTouch::Expired => "the challenge expired; start again".to_owned(),
        StaleTouch::OtherPage => "this challenge was started by another page".to_owned(),
    };
    IdentityError::PasskeyInvalid {
        check: "challenge",
        message,
    }
}

/// SHA-256 of a challenge, which is what `web_touches` keys it by, so a
/// reader of the database cannot send one.
fn digest(nonce: &[u8; 32]) -> [u8; 32] {
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    hasher.update(nonce);
    let mut digest = [0_u8; 32];
    digest.copy_from_slice(hasher.finish().as_ref());
    digest
}

/// Issues a challenge for `approves`, at `page`, from `starter`, and records
/// it: the 32 bytes and when it stops being accepted (#478).
pub(crate) fn issue(
    db: &Db,
    starter: &Starter,
    page: &PageOrigin,
    identity_id: &str,
    repo: RepoId,
    approves: &Approves,
    lifetime: Duration,
) -> Result<([u8; 32], Timestamp), IdentityError> {
    let mut nonce = [0_u8; 32];
    rand::rng().fill(&mut nonce);
    let now = Timestamp::now();
    let lifetime = i64::try_from(lifetime.as_millis()).unwrap_or(i64::MAX);
    let expires = Timestamp(now.0.saturating_add(lifetime));
    db.start_touch(
        &TouchRow {
            digest: digest(&nonce),
            repo_id: repo,
            starter: starter.as_column(),
            origin: page.origin.clone(),
            rp_id: page.rp_id.clone(),
            identity_id: identity_id.to_owned(),
            approves: approves.stored()?,
            issued_at: now,
            expires_at: expires,
            spent_at: None,
        },
        now,
    )?;
    Ok((nonce, expires))
}

/// Takes the challenge `nonce` for `approves` from `starter` at `page`: the
/// first try takes it, right or wrong, and a wrong one leaves it spent
/// (#478).
pub(crate) fn take(
    db: &Db,
    starter: &Starter,
    page: &PageOrigin,
    nonce: &[u8; 32],
    approves: &Approves,
) -> Result<Taken, IdentityError> {
    let write = approves.write();
    let row = match db.take_touch(&digest(nonce), Timestamp::now())? {
        Took::Taken(row) => row,
        Took::Spent => return Err(stale(StaleTouch::Spent, write)),
        Took::Expired => return Err(stale(StaleTouch::Expired, write)),
        Took::Unknown => return Err(stale(StaleTouch::Unknown, write)),
    };
    if row.starter != starter.as_column() || row.origin != page.origin || row.rp_id != page.rp_id {
        return Err(stale(StaleTouch::OtherPage, write));
    }
    let stored = Approves::read(&row.approves)?;
    if stored != *approves {
        let other = match stored {
            Approves::Undo { .. } => "another operation",
            Approves::Revert { .. } => "another revert",
        };
        return Err(IdentityError::PasskeyInvalid {
            check: "challenge",
            message: format!("this challenge was started for {other}"),
        });
    }
    Ok(Taken {
        nonce: *nonce,
        page: page.clone(),
        identity_id: row.identity_id,
    })
}

impl super::Identities {
    /// Shortens how long a challenge issued from now is accepted, for the
    /// tests of its expiry; `Duration::ZERO` makes one expired already.
    #[doc(hidden)]
    pub fn set_touch_lifetime(&self, lifetime: Duration) {
        self.touch_lifetime.store(
            u64::try_from(lifetime.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approves_round_trips_as_json() {
        for approves in [
            Approves::Undo {
                repo: "a3dda866c7e8f343".to_owned(),
                operation: "ab".repeat(64),
            },
            Approves::Revert {
                repo: "a3dda866c7e8f343".to_owned(),
                destination: "main".to_owned(),
                head: "cd".repeat(20),
                commits: vec!["ef".repeat(20)],
            },
        ] {
            let stored = approves.stored().unwrap();
            assert_eq!(Approves::read(&stored).unwrap(), approves);
            let json: serde_json::Value = serde_json::from_str(&stored).unwrap();
            assert_eq!(json.as_object().unwrap().len(), 1, "{stored}");
            assert!(json.get(approves.write()).is_some(), "{stored}");
        }
    }

    // The page and the session a challenge was issued to are part of it: a
    // look-alike page, or another session of the same run, that sends one is
    // refused, and the row is spent all the same (#478, S-413).
    #[test]
    fn a_touch_is_taken_only_at_its_own_page() {
        let db = Db::open_in_memory().unwrap();
        let repo: RepoId = "a3dda866c7e8f343".parse().unwrap();
        let approves = Approves::Undo {
            repo: repo.as_hex(),
            operation: "ab".repeat(64),
        };
        let page = PageOrigin::local("http://aaaa.reef.localhost:1");
        let starter = Starter::Web("a".to_owned());
        let (nonce, _) = issue(
            &db,
            &starter,
            &page,
            "idn_1",
            repo,
            &approves,
            TOUCH_LIFETIME,
        )
        .unwrap();
        let phone = PageOrigin::device("https://phone.example.net").unwrap();
        let error = take(&db, &starter, &phone, &nonce, &approves).unwrap_err();
        assert!(
            matches!(&error, IdentityError::PasskeyInvalid { check: "challenge", message }
                if message.contains("another page")),
            "{error:?}"
        );
        let (other, _) = issue(
            &db,
            &starter,
            &page,
            "idn_1",
            repo,
            &approves,
            TOUCH_LIFETIME,
        )
        .unwrap();
        let error = take(&db, &Starter::Web("b".to_owned()), &page, &other, &approves).unwrap_err();
        assert!(
            matches!(&error, IdentityError::PasskeyInvalid { check: "challenge", message }
                if message.contains("another page")),
            "{error:?}"
        );
        for row in db.touches().unwrap() {
            assert!(row.spent_at.is_some(), "a refused take spends it: {row:?}");
        }
    }

    // A challenge approves the one write it was issued for: another operation
    // is refused, and the row is spent (#478).
    #[test]
    fn a_touch_approves_only_what_it_was_started_for() {
        let db = Db::open_in_memory().unwrap();
        let repo: RepoId = "a3dda866c7e8f343".parse().unwrap();
        let page = PageOrigin::local("http://aaaa.reef.localhost:1");
        let starter = Starter::Web("a".to_owned());
        let approves = Approves::Undo {
            repo: repo.as_hex(),
            operation: "ab".repeat(64),
        };
        let (nonce, _) = issue(
            &db,
            &starter,
            &page,
            "idn_1",
            repo,
            &approves,
            TOUCH_LIFETIME,
        )
        .unwrap();
        let other = Approves::Undo {
            repo: repo.as_hex(),
            operation: "cd".repeat(64),
        };
        let error = take(&db, &starter, &page, &nonce, &other).unwrap_err();
        assert!(
            matches!(&error, IdentityError::PasskeyInvalid { check: "challenge", message }
                if message.contains("another operation")),
            "{error:?}"
        );
        let error = take(&db, &starter, &page, &nonce, &approves).unwrap_err();
        assert!(
            matches!(&error, IdentityError::PasskeyInvalid { check: "challenge", message }
                if message.contains("used already")),
            "{error:?}"
        );
    }
}
