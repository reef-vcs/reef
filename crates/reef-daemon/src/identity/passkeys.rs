//! Passkeys (R3.43, ADR 0085): the `WebAuthn` credentials that verify a
//! person, registered to a person identity from the web UI.
//!
//! An identity's first passkey is added from any web UI session; every
//! later add, and every removal, needs a user-verified assertion by one of
//! its live passkeys over a challenge derived from the change
//! ([`reef_evidence::webauthn::passkey_change_challenge`]). Registration
//! challenges are in memory: 32 random bytes, single use, 5 minutes, and
//! only for the web UI session that started them. A reset (the socket's
//! `ResetPasskeys`) removes them all and revokes the unexpired keys they
//! certified, in one transaction. A key a passkey approved is stored only
//! while the passkey is live, checked in the insert's transaction, so an
//! approve in flight certifies nothing after a removal or a reset. One lock
//! serializes every change to the passkeys, so the check that an identity
//! has none and the add that follows it are one step.
//!
//! `Identities::verify_assertion` is the check every assertion goes
//! through, an approval's too: a live passkey of the identity, the pure
//! checks of `reef_evidence::webauthn`, the exact origin of the web UI's
//! listener (the RP ID `reef.localhost` is any local web server's at a name under it), and a sign
//! count that went up.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rand::RngExt as _;
use reef_api::v1;
use reef_evidence::session::IdentityKind;
use reef_evidence::webauthn::{
    self, Algorithm, Assertion, AssertionError, PasskeyChange, PasskeyKey,
};

use super::issue::Channel;
use super::touches::{self, Approves, Starter};
use super::{Identities, IdentityError, Refusal, audit, new_id};
use crate::db::{IdentityRow, PasskeyInserted, PasskeyRemover, PasskeyRow, PasskeyUsed};
use crate::model::{RepoId, Timestamp};

/// The RP ID of the web UI's listener, which serves at a name of its run
/// under it.
pub const RP_ID: &str = reef_policy::origin::LOCAL_HOST;

/// Where a page runs a passkey ceremony (R3.40): its exact origin and its
/// RP ID, which travel together, so a check never pairs one page's origin
/// with another's passkeys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageOrigin {
    /// The exact origin, such as `http://<16 hex>.reef.localhost:17333`.
    pub origin: String,
    /// The RP ID: `reef.localhost` for the local web UI, the host of
    /// `[remote] origin` for a paired device.
    pub rp_id: String,
}

impl PageOrigin {
    /// The local web UI at `origin`.
    pub fn local(origin: &str) -> PageOrigin {
        PageOrigin {
            origin: origin.to_owned(),
            rp_id: RP_ID.to_owned(),
        }
    }

    /// A paired device at `origin`, `[remote] origin` as it was paired; its
    /// host is the RP ID. `None` for an origin that does not parse.
    pub fn device(origin: &str) -> Option<PageOrigin> {
        let parsed = reef_policy::Origin::parse(origin).ok()?;
        Some(PageOrigin {
            origin: parsed.as_str().to_owned(),
            rp_id: parsed.host().to_owned(),
        })
    }

    /// Whether `row` was registered at this page's RP ID.
    pub fn holds(&self, row: &PasskeyRow) -> bool {
        row.rp_id == self.rp_id
    }
}

/// The most live passkeys one identity may hold.
pub const MAX_PASSKEYS: usize = 32;

/// How long a registration challenge is accepted.
pub const CHALLENGE_LIFETIME: Duration = Duration::from_mins(5);

/// The most registration challenges held at once; one more drops the
/// oldest.
const MAX_CHALLENGES: usize = 64;

/// The longest label, in bytes.
const MAX_LABEL_BYTES: usize = 64;

/// The algorithms a registration offers, in order of preference.
pub const ALGORITHMS: [Algorithm; 3] = [Algorithm::EdDsa, Algorithm::Es256, Algorithm::Rs256];

/// A registration challenge in flight.
#[derive(Debug)]
struct Started {
    identity_id: String,
    starter: Starter,
    expires: Instant,
}

/// The passkey state `Identities` holds: registration challenges, and the
/// lock every change to the passkeys takes.
#[derive(Debug, Default)]
pub(crate) struct Passkeys {
    challenges: Mutex<HashMap<[u8; 32], Started>>,
    changes: Mutex<()>,
}

/// A web write a passkey touch approves (R3.47).
#[derive(Clone, Copy, Debug)]
enum Write {
    Undo,
    Revert,
}

impl Write {
    /// What it approves, for messages.
    fn what(self) -> &'static str {
        match self {
            Write::Undo => "undoing an operation",
            Write::Revert => "reverting a landing",
        }
    }

    /// The audit line's action.
    fn action(self) -> &'static str {
        match self {
            Write::Undo => "undo",
            Write::Revert => "revert",
        }
    }

    /// The RPC, for a refusal that says why a channel cannot touch.
    fn method(self) -> &'static str {
        match self {
            Write::Undo => "UndoOperation",
            Write::Revert => "RevertChange",
        }
    }
}

impl Passkeys {
    fn challenges(&self) -> MutexGuard<'_, HashMap<[u8; 32], Started>> {
        self.challenges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A new registration challenge for `identity_id` from `web_session`,
    /// accepted until [`CHALLENGE_LIFETIME`] after `now`. Expired ones are
    /// dropped, and the oldest when [`MAX_CHALLENGES`] are held.
    fn start(&self, identity_id: &str, starter: Starter, now: Instant) -> [u8; 32] {
        let mut challenge = [0_u8; 32];
        rand::rng().fill(&mut challenge);
        let mut challenges = self.challenges();
        challenges.retain(|_, started| started.expires > now);
        while challenges.len() >= MAX_CHALLENGES {
            let Some(oldest) = challenges
                .iter()
                .min_by_key(|(_, started)| started.expires)
                .map(|(challenge, _)| *challenge)
            else {
                break;
            };
            challenges.remove(&oldest);
        }
        challenges.insert(
            challenge,
            Started {
                identity_id: identity_id.to_owned(),
                starter,
                expires: now + CHALLENGE_LIFETIME,
            },
        );
        challenge
    }

    /// The registration challenge `challenge`, taken at `now`: it must be
    /// `starter`'s and unexpired. Another's is left in place. The challenge
    /// and its identity's id.
    fn take(
        &self,
        challenge: &[u8],
        by: &Starter,
        now: Instant,
    ) -> Result<([u8; 32], String), IdentityError> {
        let stale = |message: &str| IdentityError::PasskeyInvalid {
            check: "challenge",
            message: message.to_owned(),
        };
        let challenge: [u8; 32] = challenge
            .try_into()
            .map_err(|_| stale("a registration challenge is 32 bytes"))?;
        let mut challenges = self.challenges();
        let Entry::Occupied(entry) = challenges.entry(challenge) else {
            return Err(stale(
                "no registration was started with this challenge, or it was used already",
            ));
        };
        if entry.get().starter != *by {
            return Err(stale("this registration was started by another page"));
        }
        let started = entry.remove();
        if started.expires <= now {
            return Err(stale("the registration challenge expired"));
        }
        Ok((challenge, started.identity_id))
    }

    pub(crate) fn change(&self) -> MutexGuard<'_, ()> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What `ResetPasskeys` did.
#[derive(Debug)]
pub struct PasskeyReset {
    /// The identity, as the reset found it.
    pub identity: IdentityRow,
    /// The passkeys it removed, as they are after.
    pub removed: Vec<PasskeyRow>,
    /// The keys it revoked.
    pub revoked_key_ids: Vec<String>,
}

/// A started registration, as `StartPasskeyRegistration` answers it.
#[derive(Debug)]
pub struct Registration {
    /// The challenge.
    pub challenge: [u8; 32],
    /// When it stops being accepted.
    pub expires_at: Timestamp,
    /// The identity.
    pub identity: IdentityRow,
    /// Its live passkeys at the page's RP ID.
    pub live: Vec<PasskeyRow>,
    /// The page it runs at (R3.40).
    pub page: PageOrigin,
    /// Whether the add needs a touch of one of `live` on this page: not on a
    /// device, whose passkey a person approves on the daemon's machine.
    pub needs_approval: bool,
}

/// What `StartUndo` or `StartRevert` issued (#478): the one-use challenge,
/// when it expires, and what the page signs.
#[derive(Clone, Debug)]
pub struct StartedTouch {
    /// The daemon's 32 bytes; the page sends them back as `challenge`.
    pub nonce: [u8; 32],
    /// When it stops being accepted.
    pub expires: Timestamp,
    /// The assertion challenge, derived from `nonce`: what the passkey signs.
    pub assertion_challenge: [u8; 32],
    /// The page's RP ID.
    pub rp_id: String,
    /// The person's live passkeys at that RP ID.
    pub credential_ids: Vec<Vec<u8>>,
}

/// What `RegisterPasskey` did.
#[derive(Debug)]
pub enum Registered {
    /// The passkey is stored: the local web UI's.
    Stored(Box<PasskeyRow>),
    /// A paired device's: nothing is stored until a person on the daemon's
    /// machine approves the request (R3.40).
    Pending(Box<super::requests::PasskeyRequest>),
}

/// The page of `channel` for a passkey ceremony (R3.40): the local web UI at
/// `local_origin`, or a paired device at its origin; `PASSKEY_NEEDS_WEB` on
/// the socket, `PASSKEY_OVER_REMOTE` for a token.
fn page_of(
    channel: &Channel,
    local_origin: &str,
    method: &'static str,
) -> Result<(Starter, PageOrigin), IdentityError> {
    match channel {
        Channel::Web { session } => Ok((
            Starter::Web(session.clone()),
            PageOrigin::local(local_origin),
        )),
        Channel::Device {
            token_id, origin, ..
        } => PageOrigin::device(origin)
            .map(|page| (Starter::Device(token_id.clone()), page))
            .ok_or(IdentityError::PasskeyOverRemote { method }),
        Channel::Socket => Err(IdentityError::PasskeyNeedsWeb { method }),
        Channel::Remote { .. } => Err(IdentityError::PasskeyOverRemote { method }),
    }
}

/// The web UI session of `channel`, for a write only the web UI makes:
/// `PASSKEY_NEEDS_WEB` on the socket, `PASSKEY_OVER_REMOTE` remotely.
pub(crate) fn web_only<'a>(
    channel: &'a Channel,
    method: &'static str,
) -> Result<&'a str, IdentityError> {
    match channel {
        Channel::Web { session } => Ok(session),
        Channel::Socket => Err(IdentityError::PasskeyNeedsWeb { method }),
        Channel::Remote { .. } | Channel::Device { .. } => {
            Err(IdentityError::PasskeyOverRemote { method })
        }
    }
}

/// `PASSKEY_ASSERTION_INVALID` for a failed pure check.
pub(crate) fn invalid(error: AssertionError) -> IdentityError {
    IdentityError::PasskeyInvalid {
        check: error.check.as_str(),
        message: error.message,
    }
}

/// The 32 bytes of a web write's `challenge`, or
/// `PASSKEY_ASSERTION_INVALID` (`check` `challenge`) for another length.
pub(crate) fn challenge_of(challenge: &[u8]) -> Result<[u8; 32], IdentityError> {
    challenge
        .try_into()
        .map_err(|_| IdentityError::PasskeyInvalid {
            check: "challenge",
            message: "a challenge is 32 bytes".to_owned(),
        })
}

/// `assertion` as `reef_evidence`'s.
pub(crate) fn assertion_of(assertion: &v1::PasskeyAssertion) -> Assertion {
    Assertion {
        authenticator_data: assertion.authenticator_data.clone(),
        client_data_json: assertion.client_data_json.clone(),
        signature: assertion.signature.clone(),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn label_problem(label: &str) -> Option<String> {
    if label.trim().is_empty() || label.len() > MAX_LABEL_BYTES {
        return Some(format!(
            "{} bytes; a passkey's label is 1 to {MAX_LABEL_BYTES}",
            label.len()
        ));
    }
    label
        .chars()
        .any(char::is_control)
        .then(|| "a passkey's label has no control characters".to_owned())
}

impl Identities {
    /// The person identity `named` (empty: the default), live: refused for
    /// a revoked one, and with `human_for_ci` for a `ci` one, whose keys
    /// are never a person's.
    pub(crate) fn person(&self, named: &str) -> Result<IdentityRow, IdentityError> {
        let identity = self.find(named)?;
        if let Some(revocation) = &identity.revocation {
            return Err(IdentityError::Revoked {
                name: identity.name.clone(),
                revoked_at: revocation.revoked_at,
            });
        }
        if identity.kind != IdentityKind::Person.as_str() {
            return Err(IdentityError::Refused {
                rule: Refusal::HumanForCi,
            });
        }
        Ok(identity)
    }

    /// `ListPasskeys`: `named`'s passkeys (empty: every identity's), with
    /// the identities they belong to.
    pub fn list_passkeys(
        &self,
        named: &str,
        include_removed: bool,
    ) -> Result<(Vec<PasskeyRow>, HashMap<String, IdentityRow>), IdentityError> {
        let only = match named.trim() {
            "" => None,
            named => Some(self.find(named)?),
        };
        let rows = self
            .db
            .passkeys(only.as_ref().map(|row| row.id.as_str()), include_removed)?;
        let identities = self
            .db
            .identities()?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        Ok((rows, identities))
    }

    /// `StartPasskeyRegistration` through `channel`, whose page is at
    /// `local_origin` when it is the local web UI. A device registers only
    /// for the person it was paired for.
    pub fn start_registration(
        &self,
        channel: &Channel,
        local_origin: &str,
        named: &str,
    ) -> Result<Registration, IdentityError> {
        let (starter, page) = page_of(channel, local_origin, "StartPasskeyRegistration")?;
        let identity = match channel {
            Channel::Device { identity_id, .. } => {
                let own = self.person(identity_id)?;
                let named = named.trim();
                if !named.is_empty() && named != own.name && named != own.id {
                    return Err(IdentityError::Refused {
                        rule: Refusal::TokenIdentityMismatch,
                    });
                }
                own
            }
            _ => self.person(named)?,
        };
        if self.db.passkeys(Some(&identity.id), false)?.len() >= MAX_PASSKEYS {
            return Err(IdentityError::TooManyPasskeys {
                identity: identity.name,
                limit: MAX_PASSKEYS,
            });
        }
        let live = self.passkeys_at(&identity.id, &page)?;
        let needs_approval = matches!(starter, Starter::Web(_)) && !live.is_empty();
        let challenge = self.passkeys.start(&identity.id, starter, Instant::now());
        Ok(Registration {
            challenge,
            expires_at: Timestamp(
                Timestamp::now()
                    .0
                    .saturating_add(crate::model::duration_millis(CHALLENGE_LIFETIME)),
            ),
            identity,
            live,
            page,
            needs_approval,
        })
    }

    /// `RegisterPasskey` through `channel`, whose page is at `local_origin`
    /// when it is the local web UI. A device's passkey is not stored: it
    /// waits for a person on the daemon's machine (R3.40).
    pub fn register_passkey(
        &self,
        channel: &Channel,
        local_origin: &str,
        request: &v1::RegisterPasskeyRequest,
    ) -> Result<Registered, IdentityError> {
        let (starter, page) = page_of(channel, local_origin, "RegisterPasskey")?;
        if let Some(message) = label_problem(&request.label) {
            return Err(IdentityError::InvalidPasskey {
                field: "label",
                message,
            });
        }
        let (challenge, identity_id) =
            self.passkeys
                .take(&request.challenge, &starter, Instant::now())?;
        let registered = webauthn::check_registration(
            &page.rp_id,
            &challenge,
            &request.client_data_json,
            &request.authenticator_data,
        )
        .map_err(invalid)?;
        if registered.origin != page.origin {
            return Err(IdentityError::PasskeyInvalid {
                check: "origin",
                message: format!(
                    "the registration ran at {:?}, not this page's {:?}",
                    registered.origin, page.origin
                ),
            });
        }
        let key = PasskeyKey::from_spki(&request.public_key, i64::from(request.algorithm))
            .map_err(|error| IdentityError::PasskeyAlgorithm {
                algorithm: i64::from(request.algorithm),
                message: error.message,
            })?;
        let identity = self.person(&identity_id)?;
        let (web_session, device) = match (&starter, channel) {
            (Starter::Web(session), _) => (Some(session.clone()), None),
            (
                Starter::Device(_),
                Channel::Device {
                    token_id,
                    token_name,
                    ..
                },
            ) => (
                None,
                Some(super::requests::Asker {
                    token_id: token_id.clone(),
                    token_name: token_name.clone(),
                }),
            ),
            (Starter::Device(_), _) => {
                return Err(IdentityError::PasskeyOverRemote {
                    method: "RegisterPasskey",
                });
            }
        };
        let row = PasskeyRow {
            id: String::new(),
            identity_id: identity.id.clone(),
            credential_id: registered.credential_id,
            public_key: key.spki().to_vec(),
            algorithm: key.algorithm().cose(),
            fingerprint: key.fingerprint().to_string(),
            rp_id: page.rp_id.clone(),
            label: request.label.trim().to_owned(),
            aaguid: hex(&registered.aaguid),
            sign_count: registered.sign_count,
            created_at: Timestamp::now(),
            created_web_session: web_session.clone(),
            last_used_at: None,
            removed_at: None,
            removed_reason: None,
            removed_web_session: None,
            origin: device.as_ref().map(|_| page.origin.clone()),
            created_remote_token: device.as_ref().map(|asker| asker.token_id.clone()),
            removed_remote_token: None,
        };
        if let Some(asker) = device {
            return self
                .request_passkey(identity, asker, page, challenge, row)
                .map(|request| Registered::Pending(Box::new(request)));
        }
        self.store_local(
            identity,
            &page,
            (&challenge, request.approval.as_ref()),
            row,
            &web_session.unwrap_or_default(),
        )
        .map(|row| Registered::Stored(Box::new(row)))
    }

    /// Stores `row`, a local page's new passkey for `identity`: a later one
    /// needs `approval`, a touch of one of its passkeys at the page over the
    /// registration's `challenge`.
    fn store_local(
        &self,
        identity: IdentityRow,
        page: &PageOrigin,
        (challenge, approval): (&[u8; 32], Option<&v1::PasskeyAssertion>),
        row: PasskeyRow,
        web_session: &str,
    ) -> Result<PasskeyRow, IdentityError> {
        let _change = self.passkeys.change();
        if !self.passkeys_at(&identity.id, page)?.is_empty() {
            let Some(approval) = approval else {
                return Err(IdentityError::PasskeyRequired {
                    identity: identity.name,
                    what: "adding another passkey",
                });
            };
            let change = webauthn::passkey_change_challenge(PasskeyChange::Add {
                registration_challenge: challenge,
            });
            self.verify_assertion(&identity.id, approval, &change, page)?;
        }
        let row = PasskeyRow {
            id: self.unused_passkey_id()?,
            created_at: Timestamp::now(),
            ..row
        };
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
        audit::passkey_changed("add", &row, Some(web_session));
        Ok(row)
    }

    /// `RemovePasskey` through `channel`, whose page is at `local_origin`
    /// when it is the local web UI. A paired device removes only its own
    /// person's passkeys at its own RP ID, with a touch of one of them
    /// (R3.40); the local page removes any, with a touch of a local one.
    pub fn remove_passkey(
        &self,
        channel: &Channel,
        local_origin: &str,
        request: &v1::RemovePasskeyRequest,
    ) -> Result<PasskeyRow, IdentityError> {
        let (starter, page) = page_of(channel, local_origin, "RemovePasskey")?;
        let id = request.id.trim();
        let not_found = || IdentityError::PasskeyNotFound { id: id.to_owned() };
        let _change = self.passkeys.change();
        let row = self
            .db
            .passkey(id)?
            .filter(|row| row.removed_at.is_none())
            .filter(|row| match channel {
                Channel::Device { identity_id, .. } => row.identity_id == *identity_id,
                _ => true,
            })
            .ok_or_else(not_found)?;
        if matches!(starter, Starter::Device(_)) && !page.holds(&row) {
            return Err(IdentityError::PasskeyInvalid {
                check: "rp",
                message: format!(
                    "passkey {} is for {:?}: a phone removes only its own address's passkeys; remove this one on the daemon's machine",
                    row.id, row.rp_id
                ),
            });
        }
        let identity = self.person(&row.identity_id)?;
        let Some(assertion) = &request.assertion else {
            return Err(IdentityError::PasskeyRequired {
                identity: identity.name,
                what: "removing a passkey",
            });
        };
        let change = webauthn::passkey_change_challenge(PasskeyChange::Remove { passkey: &row.id });
        self.verify_assertion(&identity.id, assertion, &change, &page)?;
        let reason = match request.reason.trim() {
            "" => "removed".to_owned(),
            reason => format!("removed: {reason}"),
        };
        let by = match &starter {
            Starter::Web(session) => PasskeyRemover::Web(session),
            Starter::Device(token) => PasskeyRemover::Device(token),
        };
        let removed = self
            .db
            .remove_passkey(&row.id, Timestamp::now(), &reason, by)?
            .ok_or_else(not_found)?;
        audit::passkey_changed("remove", &removed, channel.web_session());
        Ok(removed)
    }

    /// Starts a web undo's one-use touch (#478): a 32-byte challenge for
    /// this page, accepted for [`touches::TOUCH_LIFETIME`], recorded in the
    /// daemon's database by its digest, approving the undo of `operation` by
    /// its full id. It answers what the passkey signs and which of the
    /// person's live passkeys this page may use; a person with none here is
    /// `PASSKEY_REQUIRED`.
    pub fn start_undo(
        &self,
        channel: &Channel,
        local_origin: &str,
        repo: RepoId,
        operation: &str,
    ) -> Result<StartedTouch, IdentityError> {
        let (starter, page, identity) = self.touch_page(channel, local_origin, Write::Undo)?;
        self.start_touch(
            &starter,
            &page,
            &identity,
            repo,
            &Approves::Undo {
                repo: repo.as_hex(),
                operation: operation.to_owned(),
            },
            |nonce| webauthn::undo_challenge(nonce, &repo.as_hex(), operation),
        )
    }

    /// Starts a web revert's one-use touch (#478): as
    /// [`Identities::start_undo`], approving a revert of `commits` onto the
    /// resolved `destination` at its `head`.
    pub fn start_revert(
        &self,
        channel: &Channel,
        local_origin: &str,
        repo: RepoId,
        (destination, head): (&str, &str),
        commits: &[String],
    ) -> Result<StartedTouch, IdentityError> {
        let (starter, page, identity) = self.touch_page(channel, local_origin, Write::Revert)?;
        self.start_touch(
            &starter,
            &page,
            &identity,
            repo,
            &Approves::Revert {
                repo: repo.as_hex(),
                destination: destination.to_owned(),
                head: head.to_owned(),
                commits: commits.to_vec(),
            },
            |nonce| webauthn::revert_challenge(nonce, &repo.as_hex(), destination, head, commits),
        )
    }

    /// The starter, the page, and the default person a web touch is for
    /// (R3.40, #478): `PASSKEY_NEEDS_WEB` on the socket and
    /// `PASSKEY_OVER_REMOTE` remotely, a paired device included, and
    /// `PASSKEY_REQUIRED` when the person has no live passkey at the page.
    fn touch_page(
        &self,
        channel: &Channel,
        local_origin: &str,
        write: Write,
    ) -> Result<(Starter, PageOrigin, IdentityRow), IdentityError> {
        let starter = Starter::Web(web_only(channel, write.method())?.to_owned());
        let page = PageOrigin::local(local_origin);
        let identity = self.person("")?;
        if self.passkeys_at(&identity.id, &page)?.is_empty() {
            return Err(IdentityError::PresenceRequired {
                identity: identity.name,
                has_passkey: false,
                what: write.what(),
            });
        }
        Ok((starter, page, identity))
    }

    /// The challenge `advises` draws is recorded, and what `StartUndo` or
    /// `StartRevert` answers: the nonce, when it expires, what the passkey
    /// signs, and the person's live passkeys at the page.
    fn start_touch(
        &self,
        starter: &Starter,
        page: &PageOrigin,
        identity: &IdentityRow,
        repo: RepoId,
        approves: &Approves,
        advises: impl FnOnce(&[u8; 32]) -> [u8; 32],
    ) -> Result<StartedTouch, IdentityError> {
        let lifetime = Duration::from_millis(self.touch_lifetime.load(Ordering::Relaxed));
        let (nonce, expires) = touches::issue(
            &self.db,
            starter,
            page,
            &identity.id,
            repo,
            approves,
            lifetime,
        )?;
        Ok(StartedTouch {
            nonce,
            expires,
            assertion_challenge: advises(&nonce),
            rp_id: page.rp_id.clone(),
            credential_ids: self
                .passkeys_at(&identity.id, page)?
                .into_iter()
                .map(|row| row.credential_id)
                .collect(),
        })
    }

    /// A web undo's presence (R3.47, #478): a user-verified assertion by a
    /// live passkey over [`webauthn::undo_challenge`] of the challenge
    /// `nonce` `StartUndo` issued this page for `repo` and the full
    /// `operation`, taken once, from the web listener's `origin`, before the
    /// assertion is checked. The passkey that gave it.
    pub fn verify_undo(
        &self,
        channel: &Channel,
        local_origin: &str,
        (nonce, repo, operation): (&[u8; 32], &str, &str),
        assertion: Option<&v1::PasskeyAssertion>,
    ) -> Result<PasskeyRow, IdentityError> {
        self.presence(
            Write::Undo,
            channel,
            local_origin,
            nonce,
            &Approves::Undo {
                repo: repo.to_owned(),
                operation: operation.to_owned(),
            },
            |nonce| webauthn::undo_challenge(nonce, repo, operation),
            operation,
            assertion,
        )
    }

    /// A web revert's presence (R3.47, #478): a user-verified assertion by
    /// a live passkey over [`webauthn::revert_challenge`] of the challenge
    /// `nonce` `StartRevert` issued this page for `repo`, the resolved
    /// `destination`, its `head` and `commits` in request order, taken once,
    /// from the web listener's `origin`, before the assertion is checked. It
    /// approves making and proposing the revert, never landing it: it is no
    /// sign-off.
    pub fn verify_revert(
        &self,
        channel: &Channel,
        local_origin: &str,
        (nonce, repo): (&[u8; 32], &str),
        (destination, head): (&str, &str),
        commits: &[String],
        assertion: Option<&v1::PasskeyAssertion>,
    ) -> Result<PasskeyRow, IdentityError> {
        self.presence(
            Write::Revert,
            channel,
            local_origin,
            nonce,
            &Approves::Revert {
                repo: repo.to_owned(),
                destination: destination.to_owned(),
                head: head.to_owned(),
                commits: commits.to_vec(),
            },
            |nonce| webauthn::revert_challenge(nonce, repo, destination, head, commits),
            &commits.join(","),
            assertion,
        )
    }

    /// A web write's presence (#478): `nonce` is the challenge `StartUndo`
    /// or `StartRevert` issued this page for `approves`, and `derive` makes
    /// the assertion challenge from it. The challenge is taken first, so the
    /// first try spends it, right or wrong; then a user-verified assertion
    /// by a live passkey of the default person identity over that challenge,
    /// at the page the challenge was issued to, from the web listener's
    /// `origin`. `subject` names what it approved, for the audit line.
    #[expect(
        clippy::too_many_arguments,
        reason = "what the take needs, then what the assertion check needs"
    )]
    fn presence(
        &self,
        write: Write,
        channel: &Channel,
        local_origin: &str,
        nonce: &[u8; 32],
        approves: &Approves,
        derive: impl FnOnce(&[u8; 32]) -> [u8; 32],
        subject: &str,
        assertion: Option<&v1::PasskeyAssertion>,
    ) -> Result<PasskeyRow, IdentityError> {
        let session = web_only(channel, write.method())?;
        let starter = Starter::Web(session.to_owned());
        let page = PageOrigin::local(local_origin);
        let identity = self.person("")?;
        let taken = touches::take(&self.db, &starter, &page, nonce, approves)?;
        let challenge = derive(&taken.nonce);
        let has_passkey = !self
            .passkeys_at(&taken.identity_id, &taken.page)?
            .is_empty();
        let Some(assertion) = assertion.filter(|_| has_passkey) else {
            return Err(IdentityError::PresenceRequired {
                identity: identity.name,
                has_passkey,
                what: write.what(),
            });
        };
        let (row, _, _) =
            self.verify_assertion(&taken.identity_id, assertion, &challenge, &taken.page)?;
        audit::presence_used(write.action(), &row, session, subject);
        Ok(row)
    }

    /// `ResetPasskeys`: every live passkey of `named` removed, and every
    /// unexpired key any of its passkeys certified, removed ones included,
    /// revoked from now, in one transaction.
    pub fn reset_passkeys(&self, named: &str, reason: &str) -> Result<PasskeyReset, IdentityError> {
        if named.trim().is_empty() {
            return Err(IdentityError::InvalidPasskey {
                field: "identity",
                message: "name the identity whose passkeys to reset".to_owned(),
            });
        }
        let identity = self.find(named)?;
        let reason = match reason.trim() {
            "" => "reset".to_owned(),
            reason => format!("reset: {reason}"),
        };
        let at = Timestamp::now();
        let (removed, keys) = {
            let _change = self.passkeys.change();
            self.db.reset_passkeys(&identity.id, at, &reason)?
        };
        for row in &removed {
            audit::passkey_changed("reset", row, None);
        }
        for key_id in &keys {
            audit::revoked("session_key", key_id, at, Some(&reason), 1);
        }
        tracing::warn!(
            target: "reef_daemon::identity::audit",
            identity_id = %identity.id,
            identity = %identity.name,
            removed_count = removed.len(),
            revoked_key_count = keys.len(),
            "passkeys reset"
        );
        Ok(PasskeyReset {
            identity,
            removed,
            revoked_key_ids: keys,
        })
    }

    /// Checks `assertion` over `challenge` as a ceremony of `page`: by a
    /// live passkey of `identity_id` (`passkey`) registered at the page's RP
    /// ID (`rp`), passing `reef_evidence`'s checks (`type`, `challenge`,
    /// `origin`, `rp`, `flags`, `signature`), from exactly the page's origin,
    /// with a sign count above the passkey's last unless both are 0
    /// (`counter`), which it records with the time of use. The passkey as it
    /// is after, its key, and the assertion.
    pub(crate) fn verify_assertion(
        &self,
        identity_id: &str,
        assertion: &v1::PasskeyAssertion,
        challenge: &[u8; 32],
        page: &PageOrigin,
    ) -> Result<(PasskeyRow, PasskeyKey, Assertion), IdentityError> {
        let unknown = || IdentityError::PasskeyInvalid {
            check: "passkey",
            message: "the assertion's credential is no live passkey of the identity".to_owned(),
        };
        let row = self
            .db
            .passkeys(Some(identity_id), false)?
            .into_iter()
            .find(|row| row.credential_id == assertion.credential_id)
            .ok_or_else(unknown)?;
        if !page.holds(&row) {
            return Err(IdentityError::PasskeyInvalid {
                check: "rp",
                message: format!(
                    "passkey {} is for {:?}, not this page's {:?}",
                    row.id, row.rp_id, page.rp_id
                ),
            });
        }
        let key = PasskeyKey::from_spki(&row.public_key, row.algorithm).map_err(invalid)?;
        let bytes = assertion_of(assertion);
        let asserted =
            webauthn::check_assertion(&key, &row.rp_id, challenge, &bytes).map_err(invalid)?;
        if asserted.origin != page.origin {
            return Err(IdentityError::PasskeyInvalid {
                check: "origin",
                message: format!(
                    "the assertion ran at {:?}, not this page's {:?}",
                    asserted.origin, page.origin
                ),
            });
        }
        match self
            .db
            .use_passkey(&row.id, asserted.sign_count, Timestamp::now())?
        {
            PasskeyUsed::Used(used) => Ok((*used, key, bytes)),
            PasskeyUsed::Removed => Err(IdentityError::PasskeyInvalid {
                check: "passkey",
                message: format!(
                    "passkey {} was removed while the assertion was being checked",
                    row.id
                ),
            }),
            PasskeyUsed::CountNotAbove => Err(IdentityError::PasskeyInvalid {
                check: "counter",
                message: format!(
                    "the sign count {} is not above the passkey's last, {}: a cloned authenticator?",
                    asserted.sign_count, row.sign_count
                ),
            }),
        }
    }

    /// The live passkeys of `identity_id` at `page`'s RP ID.
    pub(crate) fn passkeys_at(
        &self,
        identity_id: &str,
        page: &PageOrigin,
    ) -> Result<Vec<PasskeyRow>, IdentityError> {
        Ok(self
            .db
            .passkeys(Some(identity_id), false)?
            .into_iter()
            .filter(|row| page.holds(row))
            .collect())
    }

    /// `VerifyDevice` (R3.40): a user-verified assertion, at the device's
    /// `page`, by a live passkey of its person `identity_id` at its RP ID,
    /// over [`webauthn::device_verification_challenge`] of the daemon's
    /// `challenge` and the device's `token_id`. The passkey that verified
    /// it.
    pub fn verify_device(
        &self,
        identity_id: &str,
        page: &PageOrigin,
        (token_id, token_name): (&str, &str),
        challenge: &[u8; 32],
        assertion: Option<&v1::PasskeyAssertion>,
    ) -> Result<PasskeyRow, IdentityError> {
        let identity = self.person(identity_id)?;
        let Some(assertion) = assertion else {
            return Err(IdentityError::PresenceRequired {
                identity: identity.name,
                has_passkey: !self.passkeys_at(&identity.id, page)?.is_empty(),
                what: "verifying this device",
            });
        };
        let signed = webauthn::device_verification_challenge(challenge, token_id);
        let (row, _, _) = self.verify_assertion(&identity.id, assertion, &signed, page)?;
        audit::device_verified(&row, token_id, token_name);
        Ok(row)
    }

    pub(crate) fn unused_passkey_id(&self) -> Result<String, IdentityError> {
        loop {
            let id = new_id("pk_");
            if !self.db.passkey_id_taken(&id)? {
                return Ok(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web(session: &str) -> Starter {
        Starter::Web(session.to_owned())
    }

    #[test]
    fn a_registration_challenge_expires() {
        let passkeys = Passkeys::default();
        let now = Instant::now();
        let challenge = passkeys.start("idn_1", web("a"), now);
        let late = now + CHALLENGE_LIFETIME;
        assert!(matches!(
            passkeys.take(&challenge, &web("a"), late),
            Err(IdentityError::PasskeyInvalid { check: "challenge", message })
                if message.contains("expired")
        ));
        assert!(
            passkeys.take(&challenge, &web("a"), now).is_err(),
            "an expired challenge is gone once tried"
        );
        let challenge = passkeys.start("idn_1", web("a"), now);
        assert!(passkeys.take(&challenge, &web("b"), now).is_err());
        assert_eq!(
            passkeys
                .take(&challenge, &web("a"), now + CHALLENGE_LIFETIME / 2)
                .unwrap(),
            (challenge, "idn_1".to_owned())
        );
    }
}
