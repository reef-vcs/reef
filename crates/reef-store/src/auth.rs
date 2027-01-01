//! Store tokens, `reef_<16 hex>_<secret>`, and the [`Authenticator`] over the
//! `tokens` table held in memory (ADR 0129 decision 12).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reef_api::store::auth::{AuthError, Authenticator, Caller, TokenState};
use reef_store_core::names::{hex_of, is_lower_hex};
use ring::rand::{SecureRandom as _, SystemRandom};
use zeroize::Zeroizing;

use crate::clock::Clock;
use crate::db::tokens::TokenRow;
use crate::store::system_time;

const PREFIX: &str = "reef_";
/// The id's length in hex digits.
const ID_LEN: usize = 16;

/// Whether `text` has the form of a token's id.
pub(crate) fn is_token_id(text: &str) -> bool {
    is_lower_hex(text, ID_LEN)
}

/// A new token: its id, its digest, and the whole of it, which is shown once.
pub(crate) struct Minted {
    pub(crate) token_id: String,
    pub(crate) digest: blake3::Hash,
    pub(crate) token: Zeroizing<String>,
}

pub(crate) fn mint() -> Result<Minted, ring::error::Unspecified> {
    let random = SystemRandom::new();
    let mut id = [0_u8; ID_LEN / 2];
    let mut secret = Zeroizing::new([0_u8; 32]);
    random.fill(&mut id)?;
    random.fill(secret.as_mut_slice())?;
    let token_id = hex_of(&id);
    let secret = Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.as_slice()));
    Ok(Minted {
        digest: blake3::hash(secret.as_bytes()),
        token: Zeroizing::new(format!("{PREFIX}{token_id}_{}", *secret)),
        token_id,
    })
}

/// How long a notice of a revocation takes to arrive, at the most that is
/// counted on.
const NOTICE: Duration = Duration::from_secs(1);
/// Between the starts of two reads of the tokens.
pub(crate) const TOKEN_POLL: Duration = Duration::from_secs(5);
/// The longest one read of them may take.
pub(crate) const READ_LIMIT: Duration = Duration::from_secs(5);
/// How old the last good read of the tokens may be, counted from when it
/// began, for a call to be accepted. A revoked token stops working within 30 s
/// where the reads reach the database that is written:
///
/// notice 1 s + interval 5 s + read 5 s + this limit 18 s = 29 s.
///
/// This limit alone holds it there: a token is accepted only on a read begun
/// less than 18 s ago, so either on one begun after its revocation, which
/// refuses it, or for less than 18 s after it. The one exception is a failover
/// that leaves the old primary up, with no new connection possible, where a
/// pooled read of the old one is believed for a time and the token can work for
/// about 53 s (ADR 0129's amendment). The other terms keep
/// a healthy replica inside the limit: a read takes at most 5 s and begins at
/// most 5 + 1 s after the last began, or 10 + 1 where the signing key's read
/// takes its whole limit in between, so the tokens held are under 11 s old, or
/// under 16. A read that first lists the notes of revocations begins that much
/// later, and a list that takes long has calls refused until it is in.
pub(crate) const TOKENS_GOOD_FOR: Duration = Duration::from_secs(18);
const _: () = assert!(
    NOTICE.as_secs() + TOKEN_POLL.as_secs() + READ_LIMIT.as_secs() + TOKENS_GOOD_FOR.as_secs() < 30
);

/// The `tokens` table as last read, by id, and when that read began on the
/// store's clock. Before the first read they are as old as can be.
#[derive(Default)]
pub(crate) struct Tokens {
    read: RwLock<(Arc<HashMap<String, TokenRow>>, Duration)>,
    /// Every id ever known to be revoked, from the notes in the bucket and
    /// from each read of the table. A revocation is final, and a database put
    /// back to before one has forgotten it, so this only grows.
    revoked: RwLock<HashSet<String>>,
}

impl Tokens {
    /// Refuses the tokens of `ids` from now on, whatever the table says.
    pub(crate) fn remember(&self, ids: impl IntoIterator<Item = String>) {
        self.revoked
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(ids);
    }

    fn revoked(&self, id: &str) -> bool {
        self.revoked
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    /// Why the token of `row` does not work at `now`, if it does not.
    fn ended(&self, row: &TokenRow, now: SystemTime) -> Option<TokenState> {
        if self.revoked(&row.token_id) {
            Some(TokenState::Revoked)
        } else {
            state_of(row, now)
        }
    }

    /// The ids of the tokens refused though the table holds them as ones that
    /// work at `now`: it is from before their revocation.
    pub(crate) fn forgotten(&self, now: SystemTime) -> Vec<String> {
        let mut ids: Vec<String> = self
            .rows()
            .values()
            .filter(|row| self.revoked(&row.token_id) && state_of(row, now).is_none())
            .map(|row| row.token_id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Takes what a read that began at `began` answered.
    pub(crate) fn replace(&self, rows: Vec<TokenRow>, began: Duration) {
        // Before the rows can be judged by.
        self.remember(
            rows.iter()
                .filter(|row| row.revoked_at.is_some())
                .map(|row| row.token_id.clone()),
        );
        let rows = rows
            .into_iter()
            .map(|row| (row.token_id.clone(), row))
            .collect();
        *self.read.write().unwrap_or_else(PoisonError::into_inner) = (Arc::new(rows), began);
    }

    fn rows(&self) -> Arc<HashMap<String, TokenRow>> {
        Arc::clone(&self.read.read().unwrap_or_else(PoisonError::into_inner).0)
    }

    /// Whether the token `id` was, when last read, one that works at `now`.
    pub(crate) fn live(&self, id: &str, now: SystemTime) -> bool {
        self.rows()
            .get(id)
            .is_some_and(|row| self.ended(row, now).is_none())
    }

    /// Why the token `id` does not work at `now`, if it does not.
    pub(crate) fn state_now(&self, id: &str, now: SystemTime) -> Option<TokenState> {
        self.rows()
            .get(id)
            .map_or(Some(TokenState::Unknown), |row| self.ended(row, now))
    }

    /// When the read that gave these began.
    pub(crate) fn began(&self) -> Duration {
        self.read.read().unwrap_or_else(PoisonError::into_inner).1
    }

    /// Whether, at `now`, these are too old to judge a token by.
    pub(crate) fn older_than(&self, now: Duration, limit: Duration) -> bool {
        now.saturating_sub(self.began()) > limit
    }
}

/// Whether a token is past its life, or was ended.
pub(crate) fn state_of(row: &TokenRow, now: SystemTime) -> Option<TokenState> {
    if row.revoked_at.is_some() {
        Some(TokenState::Revoked)
    } else if row.expires_at.is_some_and(|at| at <= now) {
        Some(TokenState::Expired)
    } else {
        None
    }
}

/// The production [`Authenticator`].
pub(crate) struct TokenAuthenticator {
    pub(crate) tokens: Arc<Tokens>,
    pub(crate) clock: Arc<dyn Clock>,
    /// What an unknown id's secret is compared with.
    pub(crate) dummy: blake3::Hash,
}

impl TokenAuthenticator {
    pub(crate) fn new(tokens: Arc<Tokens>, clock: Arc<dyn Clock>) -> Self {
        Self {
            tokens,
            clock,
            dummy: blake3::hash(b"no token has this secret"),
        }
    }
}

impl Authenticator for TokenAuthenticator {
    fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError> {
        let refused = |state| AuthError::TokenInvalid { state };
        let (id, secret) = bearer
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.split_once('_'))
            .ok_or_else(|| refused(TokenState::Unknown))?;
        let digest = blake3::hash(secret.as_bytes());
        let tokens = self.tokens.rows();
        let row = tokens.get(id);
        // `blake3::Hash`'s equality takes the same time wherever two differ.
        let matches = *row.map_or(&self.dummy, |row| &row.digest) == digest;
        let row = row
            .filter(|_| matches)
            .ok_or_else(|| refused(TokenState::Unknown))?;
        // Only the token's own secret learns that it has ended.
        if let Some(state) = self.tokens.ended(row, system_time(self.clock.now_ms())) {
            return Err(refused(state));
        }
        Ok(Caller {
            token_id: row.token_id.clone(),
            identity_id: None,
            scope: row.scope,
        })
    }
}

#[cfg(test)]
mod tests {
    use reef_api::store::auth::Scope;

    use super::*;
    use crate::clock::SystemClock;

    fn authenticator(change: impl FnOnce(&mut TokenRow)) -> (TokenAuthenticator, Minted) {
        let minted = mint().unwrap();
        let mut row = TokenRow {
            token_id: minted.token_id.clone(),
            digest: minted.digest,
            scope: Scope::Write,
            label: "laptop".to_owned(),
            created_at: SystemTime::now(),
            expires_at: None,
            revoked_at: None,
        };
        change(&mut row);
        let tokens = Arc::new(Tokens::default());
        tokens.replace(vec![row], Duration::ZERO);
        (
            TokenAuthenticator::new(tokens, Arc::new(SystemClock)),
            minted,
        )
    }

    fn state(result: Result<Caller, AuthError>) -> TokenState {
        match result {
            Err(AuthError::TokenInvalid { state }) => state,
            other => panic!("expected a refused token, got {other:?}"),
        }
    }

    /// The same token with another secret.
    fn forged(minted: &Minted) -> String {
        format!("{PREFIX}{}_{}", minted.token_id, "A".repeat(43))
    }

    #[test]
    fn a_minted_token_is_the_callers_and_no_other_text_is() {
        let (authenticator, minted) = authenticator(|_| {});
        let caller = authenticator.authenticate(&minted.token).unwrap();
        assert_eq!(caller.token_id, minted.token_id);
        assert_eq!(caller.scope, Scope::Write);
        let secret = minted.token.rsplit_once('_').unwrap().1.to_owned();
        for text in [
            forged(&minted),
            secret,
            minted.token_id.clone(),
            format!("{}x", *minted.token),
            String::new(),
        ] {
            assert_eq!(
                state(authenticator.authenticate(&text)),
                TokenState::Unknown
            );
        }
    }

    #[test]
    fn an_expired_token_reads_expired_only_with_its_secret() {
        let past = SystemTime::now() - Duration::from_secs(1);
        let (authenticator, minted) = authenticator(|row| row.expires_at = Some(past));
        assert_eq!(
            state(authenticator.authenticate(&minted.token)),
            TokenState::Expired
        );
        assert_eq!(
            state(authenticator.authenticate(&forged(&minted))),
            TokenState::Unknown
        );
    }

    #[test]
    fn tokens_are_good_from_when_their_read_began_until_the_limit() {
        let tokens = Tokens::default();
        let (began, limit) = (Duration::from_secs(100), Duration::from_secs(18));
        assert!(tokens.older_than(began, limit), "nothing was read yet");

        tokens.replace(Vec::new(), began);

        assert!(!tokens.older_than(began + limit, limit));
        assert!(tokens.older_than(began + limit + Duration::from_millis(1), limit));
    }

    #[test]
    fn unknown_ids_compare_against_a_dummy_digest() {
        let (mut authenticator, minted) = authenticator(|_| {});
        // A secret that matches the dummy authenticates nobody.
        authenticator.dummy = blake3::hash(b"guessed");
        let text = format!("{PREFIX}{}_guessed", "0".repeat(ID_LEN));
        assert_eq!(
            state(authenticator.authenticate(&text)),
            TokenState::Unknown
        );
        authenticator.authenticate(&minted.token).unwrap();
    }
}
