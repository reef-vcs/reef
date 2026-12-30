//! Store tokens, `reef_<16 hex>_<secret>`, and the [`Authenticator`] over the
//! `tokens` table held in memory (ADR 0129 decision 12).

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::SystemTime;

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

/// The `tokens` table as last read, by id.
#[derive(Default)]
pub(crate) struct Tokens(RwLock<Arc<HashMap<String, TokenRow>>>);

impl Tokens {
    pub(crate) fn replace(&self, rows: Vec<TokenRow>) {
        let rows = rows
            .into_iter()
            .map(|row| (row.token_id.clone(), row))
            .collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(rows);
    }

    fn read(&self) -> Arc<HashMap<String, TokenRow>> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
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
        let tokens = self.tokens.read();
        let row = tokens.get(id);
        // `blake3::Hash`'s equality takes the same time wherever two differ.
        let matches = *row.map_or(&self.dummy, |row| &row.digest) == digest;
        let row = row
            .filter(|_| matches)
            .ok_or_else(|| refused(TokenState::Unknown))?;
        // Only the token's own secret learns that it has ended.
        if let Some(state) = state_of(row, system_time(self.clock.now_ms())) {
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
    use std::time::Duration;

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
        tokens.replace(vec![row]);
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
