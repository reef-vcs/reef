//! Passkeys a paired device asks to add (R3.40, ADR 0095): the device runs
//! the registration at its own origin, and nothing is stored until a person
//! on the daemon's machine approves it, with a touch of one of the
//! identity's passkeys at `reef.localhost` over the new key
//! ([`PasskeyChange::AddFor`]), or with none when the identity has none
//! there. A remote first passkey is never trusted on first use: a stolen
//! device token could otherwise register its own and pass for the person.
//!
//! Requests live in memory, 10 minutes each, at most [`MAX_PENDING`] at
//! once and one per device: a device's new request ends its older one. A
//! restart drops them. Six digits derived from the new key and the
//! request's id show on both screens, for the person to compare.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reef_api::v1;
use reef_evidence::webauthn::{self, PasskeyChange};
use tokio::sync::watch;

use super::issue::Channel;
use super::passkeys::{MAX_PASSKEYS, PageOrigin};
use super::{Identities, IdentityError, audit, new_id};
use crate::db::{IdentityRow, PasskeyInserted, PasskeyRow};
use crate::model::{Timestamp, duration_millis};

/// How long a request waits for a person.
pub const REQUEST_LIFETIME: Duration = Duration::from_mins(10);

/// How long an ended request is still answered.
const KEEP_ENDED: Duration = Duration::from_mins(10);

/// The most requests pending at once, all devices together.
pub const MAX_PENDING: usize = 4;

/// The device that asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asker {
    /// Its token's id.
    pub token_id: String,
    /// Its token's name.
    pub token_name: String,
}

/// Where a request stands.
#[derive(Clone, Debug)]
pub enum RequestState {
    /// Waiting for a person on the daemon's machine.
    Pending,
    /// A person's approve or decline is being written: no newer request,
    /// expiry or second resolution takes it meanwhile.
    Resolving,
    /// Approved: the passkey is stored.
    Approved {
        /// When.
        at: Timestamp,
        /// The passkey, as stored.
        passkey: Box<PasskeyRow>,
    },
    /// Declined, or ended by the same device's newer request.
    Declined {
        /// When.
        at: Timestamp,
    },
    /// Not approved by its expiry.
    Expired {
        /// When it expired.
        at: Timestamp,
    },
}

/// A device's request to add a passkey.
#[derive(Clone, Debug)]
pub struct PasskeyRequest {
    /// `pkr_` and 16 hex digits.
    pub id: String,
    /// The identity the passkey is for.
    pub identity: IdentityRow,
    /// The device that asked.
    pub asker: Asker,
    /// Where it was registered.
    pub page: PageOrigin,
    /// The registration's challenge, which the approving touch covers.
    pub registration_challenge: [u8; 32],
    /// The passkey to store; its `id` is drawn at the approval.
    pub new: PasskeyRow,
    /// Six digits both screens show.
    pub code: String,
    /// When it was made.
    pub created_at: Timestamp,
    /// When it expires.
    pub expires_at: Timestamp,
    /// Where it stands.
    pub state: RequestState,
}

impl PasskeyRequest {
    /// The challenge a local passkey signs to approve it.
    pub fn approve_challenge(&self) -> [u8; 32] {
        webauthn::passkey_change_challenge(PasskeyChange::AddFor {
            registration_challenge: &self.registration_challenge,
            fingerprint: &self.new.fingerprint,
        })
    }

    /// Whether it still waits, at `now`.
    fn pending_at(&self, now: Timestamp) -> bool {
        matches!(self.state, RequestState::Pending) && now < self.expires_at
    }

    /// Whether it has not ended, at `now`: pending, or being resolved.
    fn open_at(&self, now: Timestamp) -> bool {
        matches!(self.state, RequestState::Resolving) || self.pending_at(now)
    }

    /// When it ended; `None` while pending.
    fn ended_at(&self) -> Option<Timestamp> {
        match &self.state {
            RequestState::Pending | RequestState::Resolving => None,
            RequestState::Approved { at, .. }
            | RequestState::Declined { at }
            | RequestState::Expired { at } => Some(*at),
        }
    }

    /// The state as `PASSKEY_REQUEST_RESOLVED`'s metadata says it.
    fn state_name(&self) -> &'static str {
        match self.state {
            RequestState::Pending | RequestState::Resolving => "pending",
            RequestState::Approved { .. } => "approved",
            RequestState::Declined { .. } => "declined",
            RequestState::Expired { .. } => "expired",
        }
    }
}

/// How a person resolves a request.
#[derive(Debug)]
pub enum RequestResolution {
    /// A touch of a local passkey over [`PasskeyRequest::approve_challenge`].
    Approve(v1::PasskeyAssertion),
    /// No touch: only when the identity has no live local passkey.
    Confirm,
    /// Declined.
    Decline,
}

#[derive(Debug)]
struct Entry {
    request: PasskeyRequest,
    changed: watch::Sender<()>,
}

/// The requests, in memory.
#[derive(Debug, Default)]
pub(crate) struct Requests {
    held: Mutex<HashMap<String, Entry>>,
}

impl Requests {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Six digits from the request's id and the new key: both screens show
/// them, and a key swapped in between shows others.
fn code_of(id: &str, public_key: &[u8]) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(b"reef-passkey-request\n");
    digest.update(id.as_bytes());
    digest.update(b"\n");
    digest.update(public_key);
    let digest = digest.finish();
    let mut first = [0_u8; 4];
    first.copy_from_slice(&digest.as_ref()[..4]);
    format!("{:06}", u32::from_be_bytes(first) % 1_000_000)
}

/// Expires what is due and forgets what ended long ago, at `now`.
fn tidy(held: &mut HashMap<String, Entry>, now: Timestamp) {
    for entry in held.values_mut() {
        if matches!(entry.request.state, RequestState::Pending) && now >= entry.request.expires_at {
            entry.request.state = RequestState::Expired {
                at: entry.request.expires_at,
            };
            entry.changed.send_replace(());
        }
    }
    let keep = duration_millis(KEEP_ENDED);
    held.retain(|_, entry| {
        entry
            .request
            .ended_at()
            .is_none_or(|at| now.0.saturating_sub(at.0) < keep)
    });
}

impl Identities {
    /// Makes device `asker`'s request to add `new` for `identity` (from
    /// `RegisterPasskey` through a device): the same device's pending one
    /// ends, and [`MAX_PENDING`] others refuse it.
    pub(crate) fn request_passkey(
        &self,
        identity: IdentityRow,
        asker: Asker,
        page: PageOrigin,
        registration_challenge: [u8; 32],
        new: PasskeyRow,
    ) -> Result<PasskeyRequest, IdentityError> {
        let now = Timestamp::now();
        let mut held = self.requests.lock();
        tidy(&mut held, now);
        for entry in held.values_mut() {
            if entry.request.asker.token_id == asker.token_id && entry.request.pending_at(now) {
                entry.request.state = RequestState::Declined { at: now };
                entry.changed.send_replace(());
            }
        }
        let pending = held
            .values()
            .filter(|entry| entry.request.pending_at(now))
            .count();
        if pending >= MAX_PENDING {
            return Err(IdentityError::TooManyPasskeyRequests { limit: MAX_PENDING });
        }
        let id = loop {
            let id = new_id("pkr_");
            if !held.contains_key(&id) {
                break id;
            }
        };
        let request = PasskeyRequest {
            code: code_of(&id, &new.public_key),
            id: id.clone(),
            identity,
            asker,
            page,
            registration_challenge,
            new,
            created_at: now,
            expires_at: Timestamp(now.0.saturating_add(duration_millis(REQUEST_LIFETIME))),
            state: RequestState::Pending,
        };
        audit::passkey_requested(&request);
        let (changed, _) = watch::channel(());
        held.insert(
            id,
            Entry {
                request: request.clone(),
                changed,
            },
        );
        Ok(request)
    }

    /// `ListPasskeyRequests`: the pending requests, `named`'s or every
    /// identity's, newest first.
    pub fn passkey_requests(&self, named: &str) -> Result<Vec<PasskeyRequest>, IdentityError> {
        let only = match named.trim() {
            "" => None,
            named => Some(self.find(named)?.id),
        };
        let now = Timestamp::now();
        let mut held = self.requests.lock();
        tidy(&mut held, now);
        let mut pending: Vec<PasskeyRequest> = held
            .values()
            .map(|entry| &entry.request)
            .filter(|request| request.pending_at(now))
            .filter(|request| only.as_ref().is_none_or(|id| *id == request.identity.id))
            .cloned()
            .collect();
        pending.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        Ok(pending)
    }

    /// Request `id` now, as `asker` may see it: a device sees only its own.
    fn passkey_request_now(
        &self,
        id: &str,
        asker: Option<&str>,
    ) -> Result<(PasskeyRequest, watch::Receiver<()>), IdentityError> {
        let mut held = self.requests.lock();
        tidy(&mut held, Timestamp::now());
        held.get(id.trim())
            .filter(|entry| asker.is_none_or(|token| entry.request.asker.token_id == token))
            .map(|entry| (entry.request.clone(), entry.changed.subscribe()))
            .ok_or_else(|| IdentityError::PasskeyRequestNotFound { id: id.to_owned() })
    }

    /// `GetPasskeyRequest`: request `id`, once it is no longer pending or
    /// `wait` ends, whichever is first; `asker` is a device's token id, which
    /// sees only its own.
    pub async fn get_passkey_request(
        &self,
        id: &str,
        wait: Duration,
        asker: Option<&str>,
    ) -> Result<PasskeyRequest, IdentityError> {
        let (mut request, mut changed) = self.passkey_request_now(id, asker)?;
        let waited = tokio::time::Instant::now() + wait;
        while request.open_at(Timestamp::now()) && tokio::time::Instant::now() < waited {
            let left = u64::try_from(request.expires_at.0 - Timestamp::now().0)
                .map_or(Duration::ZERO, Duration::from_millis);
            let deadline = waited.min(tokio::time::Instant::now() + left);
            let woke = tokio::time::timeout_at(deadline, changed.changed()).await;
            request = self.passkey_request_now(id, asker)?.0;
            if !matches!(woke, Ok(Ok(()))) {
                break;
            }
        }
        Ok(request)
    }

    /// `ResolvePasskeyRequest` through `channel`, whose page is at `origin`
    /// when it is the local web UI: never through the remote listener.
    /// `asker_live` says whether the asking device's token is still live: a
    /// revoked, expired or replaced device's request is declined, not
    /// approved.
    pub fn resolve_passkey_request(
        &self,
        channel: &Channel,
        origin: Option<&str>,
        id: &str,
        resolution: RequestResolution,
        asker_live: impl Fn(&str) -> bool,
    ) -> Result<PasskeyRequest, IdentityError> {
        const METHOD: &str = "ResolvePasskeyRequest";
        let local = match channel {
            Channel::Web { .. } => PageOrigin::local(origin.unwrap_or_default()),
            Channel::Socket => PageOrigin::local(""),
            Channel::Remote { .. } | Channel::Device { .. } => {
                return Err(IdentityError::PasskeyOverRemote { method: METHOD });
            }
        };
        if matches!(resolution, RequestResolution::Approve(_))
            && !matches!(channel, Channel::Web { .. })
        {
            return Err(IdentityError::PasskeyNeedsWeb { method: METHOD });
        }
        let id = id.trim();
        let request = self.claim_request(id)?;
        let declined = || RequestState::Declined {
            at: Timestamp::now(),
        };
        if matches!(resolution, RequestResolution::Decline) {
            return self.finish_request(id, declined());
        }
        if !asker_live(&request.asker.token_id) {
            self.finish_request(id, declined())?;
            return Err(IdentityError::PasskeyRequestResolved {
                id: id.to_owned(),
                state: "declined",
            });
        }
        match self.store_requested(&request, &local, resolution, channel) {
            Ok(row) => self.finish_request(
                id,
                RequestState::Approved {
                    at: row.created_at,
                    passkey: Box::new(row),
                },
            ),
            Err(error) => {
                self.release_request(id);
                Err(error)
            }
        }
    }

    /// The approve's checks and the insert, for a request claimed already.
    fn store_requested(
        &self,
        request: &PasskeyRequest,
        local: &PageOrigin,
        resolution: RequestResolution,
        channel: &Channel,
    ) -> Result<PasskeyRow, IdentityError> {
        let identity = self.person(&request.identity.id)?;
        // One lock for every change to the passkeys, so the check that the
        // identity has no local passkey and the add that follows are one
        // step.
        let _change = self.passkeys.change();
        let local_live = self.passkeys_at(&identity.id, local)?;
        match resolution {
            RequestResolution::Confirm if !local_live.is_empty() => {
                return Err(IdentityError::PasskeyRequired {
                    identity: identity.name,
                    what: "approving a phone's passkey",
                });
            }
            RequestResolution::Approve(assertion) => {
                self.verify_assertion(
                    &identity.id,
                    &assertion,
                    &request.approve_challenge(),
                    local,
                )?;
            }
            RequestResolution::Confirm | RequestResolution::Decline => {}
        }
        let mut row = request.new.clone();
        row.id = self.unused_passkey_id()?;
        row.created_at = Timestamp::now();
        match self.db.insert_passkey(&row, MAX_PASSKEYS)? {
            PasskeyInserted::Stored => {}
            PasskeyInserted::Full => {
                return Err(IdentityError::TooManyPasskeys {
                    identity: identity.name,
                    limit: MAX_PASSKEYS,
                });
            }
            PasskeyInserted::Exists(id) => return Err(IdentityError::PasskeyExists { id }),
        }
        audit::passkey_changed("add", &row, channel.web_session());
        Ok(row)
    }

    /// Takes pending request `id` for a resolution: it is `Resolving` until
    /// [`Self::finish_request`] or [`Self::release_request`].
    fn claim_request(&self, id: &str) -> Result<PasskeyRequest, IdentityError> {
        let now = Timestamp::now();
        let mut held = self.requests.lock();
        tidy(&mut held, now);
        let entry = held
            .get_mut(id)
            .ok_or_else(|| IdentityError::PasskeyRequestNotFound { id: id.to_owned() })?;
        if !entry.request.pending_at(now) {
            return Err(IdentityError::PasskeyRequestResolved {
                id: id.to_owned(),
                state: entry.request.state_name(),
            });
        }
        entry.request.state = RequestState::Resolving;
        Ok(entry.request.clone())
    }

    /// Puts a claimed request back to pending, after a resolution that wrote
    /// nothing.
    fn release_request(&self, id: &str) {
        if let Some(entry) = self.requests.lock().get_mut(id)
            && matches!(entry.request.state, RequestState::Resolving)
        {
            entry.request.state = RequestState::Pending;
            entry.changed.send_replace(());
        }
    }

    /// Ends claimed request `id` as `state`, and wakes its waiters.
    fn finish_request(
        &self,
        id: &str,
        state: RequestState,
    ) -> Result<PasskeyRequest, IdentityError> {
        let mut held = self.requests.lock();
        let entry = held
            .get_mut(id)
            .ok_or_else(|| IdentityError::PasskeyRequestNotFound { id: id.to_owned() })?;
        entry.request.state = state;
        audit::passkey_request_ended(&entry.request, entry.request.state_name());
        entry.changed.send_replace(());
        Ok(entry.request.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_six_digits_of_the_id_and_the_key() {
        let code = code_of("pkr_0123456789abcdef", b"key");
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(code, code_of("pkr_0123456789abcdef", b"key"));
        assert_ne!(code, code_of("pkr_0123456789abcdef", b"another key"));
        assert_ne!(code, code_of("pkr_fedcba9876543210", b"key"));
    }
}
