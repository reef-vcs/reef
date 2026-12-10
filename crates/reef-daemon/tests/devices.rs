//! A paired phone's passkey and its verification (R3.40, pull request 2):
//! the passkey a phone adds waits for a person on the daemon's machine, and
//! a phone's decisions need a passkey touch within the last 10 minutes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: a panic is the failure report"
)]

#[path = "common/device.rs"]
mod device;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use device::{ORIGIN, PHONE_RP, Phone, assert, confirm, pair, phone_daemon, verified_phone};
use reef_api::v1;
use reef_daemon::config::Config;
use reef_daemon::testing::TestDaemon;
use reef_evidence::webauthn::Algorithm;
use reef_evidence::webauthn::testing::Authenticator;

const TRANSITION: &str = "/reef.api.v1.ChangeService/TransitionChange";

async fn phone_daemon_with(configure: impl FnOnce(&mut Config)) -> (TestDaemon, SocketAddr) {
    let daemon = TestDaemon::start_with(|config| {
        phone_daemon(config);
        configure(config);
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            break addr;
        }
        assert!(Instant::now() < deadline, "the remote listener never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    (daemon, addr)
}

fn reason(status: &tonic::Status) -> String {
    reef_api::error::detail(status)
        .map(|detail| detail.reason)
        .unwrap_or_default()
}

fn metadata(status: &tonic::Status, key: &str) -> String {
    reef_api::error::detail(status)
        .and_then(|detail| detail.metadata.get(key).cloned())
        .unwrap_or_default()
}

/// A write that needs a verification, refused or not at the gate: the
/// reason, or empty when the gate let it through to its handler.
async fn gate_reason(phone: &Phone) -> String {
    match phone
        .call::<_, v1::TransitionChangeResponse>(
            TRANSITION,
            &v1::TransitionChangeRequest::default(),
        )
        .await
    {
        Ok(_) => String::new(),
        Err(status) => {
            let reason = reason(&status);
            if reason == reef_api::error::DEVICE_VERIFICATION_REQUIRED
                || reason == reef_api::error::REMOTE_ACCESS_DENIED
            {
                reason
            } else {
                String::new()
            }
        }
    }
}

async fn passkeys(daemon: &TestDaemon) -> Vec<v1::Passkey> {
    daemon
        .client
        .list_passkeys(v1::ListPasskeysRequest::default())
        .await
        .unwrap()
        .passkeys
}

// R3.40 18 and 20: a phone's passkey is stored only once a person on the
// daemon's machine approves it; the code shows on both sides; it is never
// trusted on first use.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_passkey_waits_for_the_mac() {
    let (daemon, addr) = phone_daemon_with(|_| {}).await;
    let phone = pair(&daemon.client, addr, "iphone").await;
    let mut face_id = Authenticator::new(Algorithm::Es256);

    let request = phone.add_passkey(&mut face_id).await.unwrap();
    assert_eq!(request.state(), v1::PasskeyRequestState::Pending);
    assert_eq!(request.origin, ORIGIN);
    assert_eq!(request.rp_id, PHONE_RP);
    assert_eq!(request.device, "iphone");
    assert_eq!(request.code.len(), 6, "{}", request.code);
    assert!(request.code.bytes().all(|b| b.is_ascii_digit()));
    assert!(
        request.approve_challenge.is_empty(),
        "no local passkey: the Mac confirms with none"
    );
    assert!(passkeys(&daemon).await.is_empty(), "nothing stored yet");

    // Not trusted on first use: the phone cannot verify, or resolve its own
    // request.
    let refused = phone.verify(&mut face_id).await.unwrap_err();
    assert_eq!(
        reason(&refused),
        reef_api::error::PASSKEY_REQUIRED,
        "{refused:?}"
    );
    let resolve = phone
        .call::<_, v1::ResolvePasskeyRequestResponse>(
            "/reef.api.v1.IdentityService/ResolvePasskeyRequest",
            &v1::ResolvePasskeyRequestRequest {
                id: request.id.clone(),
                resolution: Some(v1::resolve_passkey_request_request::Resolution::Confirm(
                    true,
                )),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(reason(&resolve), reef_api::error::REMOTE_ACCESS_DENIED);

    // The Mac lists it with the same code.
    let listed = daemon
        .client
        .list_passkey_requests(v1::ListPasskeyRequestsRequest::default())
        .await
        .unwrap()
        .requests;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].code, request.code);

    let approved = confirm(&daemon.client, &request).await;
    assert_eq!(approved.state(), v1::PasskeyRequestState::Approved);
    let stored = approved.passkey.unwrap();
    assert_eq!(stored.origin, ORIGIN);
    assert_eq!(stored.rp_id, PHONE_RP);
    assert_eq!(stored.created_device, "iphone");
    assert_eq!(passkeys(&daemon).await.len(), 1);

    // The phone sees the outcome of its own request; another device sees
    // nothing of it.
    let seen: v1::GetPasskeyRequestResponse = phone
        .call(
            "/reef.api.v1.IdentityService/GetPasskeyRequest",
            &v1::GetPasskeyRequestRequest {
                id: request.id.clone(),
                wait: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        seen.request.unwrap().state(),
        v1::PasskeyRequestState::Approved
    );
    let ipad = pair(&daemon.client, addr, "ipad").await;
    let hidden = ipad
        .call::<_, v1::GetPasskeyRequestResponse>(
            "/reef.api.v1.IdentityService/GetPasskeyRequest",
            &v1::GetPasskeyRequestRequest {
                id: request.id.clone(),
                wait: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(reason(&hidden), reef_api::error::PASSKEY_REQUEST_NOT_FOUND);

    // Resolved once.
    let again = daemon
        .client
        .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
            id: request.id.clone(),
            resolution: Some(v1::resolve_passkey_request_request::Resolution::Decline(
                String::new(),
            )),
        })
        .await
        .unwrap_err();
    assert_eq!(again.reason(), reef_api::error::PASSKEY_REQUEST_RESOLVED);
}

// R3.40 18: one request per device; a declined one stores nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_has_one_request() {
    let (daemon, addr) = phone_daemon_with(|_| {}).await;
    let phone = pair(&daemon.client, addr, "iphone").await;
    let first = phone
        .add_passkey(&mut Authenticator::new(Algorithm::Es256))
        .await
        .unwrap();
    let second = phone
        .add_passkey(&mut Authenticator::new(Algorithm::EdDsa))
        .await
        .unwrap();
    let listed = daemon
        .client
        .list_passkey_requests(v1::ListPasskeyRequestsRequest::default())
        .await
        .unwrap()
        .requests;
    assert_eq!(
        listed.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        [second.id.as_str()],
        "the newer request ends the older one"
    );
    let ended = daemon
        .client
        .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
            id: first.id.clone(),
            resolution: Some(v1::resolve_passkey_request_request::Resolution::Confirm(
                true,
            )),
        })
        .await
        .unwrap_err();
    assert_eq!(ended.reason(), reef_api::error::PASSKEY_REQUEST_RESOLVED);
    let declined = daemon
        .client
        .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
            id: second.id.clone(),
            resolution: Some(v1::resolve_passkey_request_request::Resolution::Decline(
                "not mine".to_owned(),
            )),
        })
        .await
        .unwrap()
        .request
        .unwrap();
    assert_eq!(declined.state(), v1::PasskeyRequestState::Declined);
    assert_eq!(passkeys(&daemon).await, []);
}

// R3.40 26 and 27: a decision needs a verification; the verification's
// challenge is the daemon's, single use, of its own type.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one scenario, in order")]
async fn a_decision_needs_a_verification() {
    let (daemon, addr) = phone_daemon_with(|_| {}).await;
    let mut face_id = Authenticator::new(Algorithm::Es256);
    let phone = pair(&daemon.client, addr, "iphone").await;
    let request = phone.add_passkey(&mut face_id).await.unwrap();
    confirm(&daemon.client, &request).await;

    let refused = phone
        .call::<_, v1::TransitionChangeResponse>(
            TRANSITION,
            &v1::TransitionChangeRequest::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        reason(&refused),
        reef_api::error::DEVICE_VERIFICATION_REQUIRED
    );
    assert_eq!(metadata(&refused, "method"), TRANSITION);

    // A touch over another challenge, or another token's, verifies nothing.
    let started: v1::StartDeviceVerificationResponse = phone
        .call(
            "/reef.api.v1.IdentityService/StartDeviceVerification",
            &v1::StartDeviceVerificationRequest {},
        )
        .await
        .unwrap();
    assert_eq!(started.rp_id, PHONE_RP);
    assert_eq!(started.credential_ids, [face_id.credential_id().to_vec()]);
    let mut other_token = started.assertion_challenge.clone();
    other_token[0] ^= 1;
    let wrong = phone
        .call::<_, v1::VerifyDeviceResponse>(
            "/reef.api.v1.IdentityService/VerifyDevice",
            &v1::VerifyDeviceRequest {
                challenge: started.challenge.clone(),
                assertion: Some(assert(
                    &mut face_id,
                    PHONE_RP,
                    ORIGIN,
                    &other_token.try_into().unwrap(),
                )),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(metadata(&wrong, "check"), "challenge", "{wrong:?}");
    // Taken by the failed try: the same challenge is spent.
    let signed: [u8; 32] = started.assertion_challenge.clone().try_into().unwrap();
    let spent = phone
        .call::<_, v1::VerifyDeviceResponse>(
            "/reef.api.v1.IdentityService/VerifyDevice",
            &v1::VerifyDeviceRequest {
                challenge: started.challenge.clone(),
                assertion: Some(assert(&mut face_id, PHONE_RP, ORIGIN, &signed)),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(metadata(&spent, "check"), "challenge", "{spent:?}");
    // At the local web UI's origin the phone's passkey verifies nothing.
    let started: v1::StartDeviceVerificationResponse = phone
        .call(
            "/reef.api.v1.IdentityService/StartDeviceVerification",
            &v1::StartDeviceVerificationRequest {},
        )
        .await
        .unwrap();
    let signed: [u8; 32] = started.assertion_challenge.clone().try_into().unwrap();
    let elsewhere = phone
        .call::<_, v1::VerifyDeviceResponse>(
            "/reef.api.v1.IdentityService/VerifyDevice",
            &v1::VerifyDeviceRequest {
                challenge: started.challenge,
                assertion: Some(assert(
                    &mut face_id,
                    PHONE_RP,
                    "http://0123456789abcdef.reef.localhost:17333",
                    &signed,
                )),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(metadata(&elsewhere, "check"), "origin", "{elsewhere:?}");

    let verified = phone.verify(&mut face_id).await.unwrap();
    assert!(verified.verified_until.is_some());
    assert_eq!(
        gate_reason(&phone).await,
        "",
        "verified: the handler decides"
    );

    // Only a device verifies itself: a write token is refused.
    let write = Phone {
        token: daemon
            .client
            .create_remote_token("ci", v1::RemoteScope::Write, Some(Duration::from_hours(1)))
            .await
            .unwrap()
            .secret,
        ..phone.clone()
    };
    let refused = write
        .call::<_, v1::StartDeviceVerificationResponse>(
            "/reef.api.v1.IdentityService/StartDeviceVerification",
            &v1::StartDeviceVerificationRequest {},
        )
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), reef_api::error::DEVICE_REQUIRED);
}

// R3.40 26 and 53: the verification ends with its window, the token's
// revoke, and a re-pairing; the new device starts unverified.
#[tokio::test(flavor = "multi_thread")]
async fn a_verification_ends() {
    let (daemon, addr) = phone_daemon_with(|config| {
        config.remote_limits.device_verification = Duration::from_millis(800);
    })
    .await;
    let mut face_id = Authenticator::new(Algorithm::Es256);
    let phone = verified_phone(&daemon.client, addr, "iphone", &mut face_id).await;
    assert_eq!(gate_reason(&phone).await, "");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(
        gate_reason(&phone).await,
        reef_api::error::DEVICE_VERIFICATION_REQUIRED,
        "the window ended"
    );

    phone.verify(&mut face_id).await.unwrap();
    let again = pair(&daemon.client, addr, "iphone").await;
    assert_eq!(
        gate_reason(&again).await,
        reef_api::error::DEVICE_VERIFICATION_REQUIRED,
        "a new pairing starts unverified"
    );
    assert_eq!(
        reason(&phone.verify(&mut face_id).await.unwrap_err()),
        reef_api::error::REMOTE_TOKEN_INVALID,
        "the replaced token is ended"
    );

    again.verify(&mut face_id).await.unwrap();
    daemon.client.revoke_remote_token("iphone").await.unwrap();
    assert_eq!(gate_reason(&again).await, "", "nothing reaches a handler");
    assert_eq!(
        reason(&again.verify(&mut face_id).await.unwrap_err()),
        reef_api::error::REMOTE_TOKEN_INVALID
    );
}

// R3.40 decision 1 (pull request 2): a phone removes its own passkey with
// its own touch.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_removes_its_own_passkey() {
    let (daemon, addr) = phone_daemon_with(|_| {}).await;
    let mut face_id = Authenticator::new(Algorithm::Es256);
    let phone = verified_phone(&daemon.client, addr, "iphone", &mut face_id).await;
    let stored = passkeys(&daemon).await.remove(0);
    let challenge = reef_evidence::webauthn::passkey_change_challenge(
        reef_evidence::webauthn::PasskeyChange::Remove {
            passkey: &stored.id,
        },
    );
    let removed: v1::RemovePasskeyResponse = phone
        .call(
            "/reef.api.v1.IdentityService/RemovePasskey",
            &v1::RemovePasskeyRequest {
                id: stored.id.clone(),
                assertion: Some(assert(&mut face_id, PHONE_RP, ORIGIN, &challenge)),
                reason: "lost".to_owned(),
            },
        )
        .await
        .unwrap();
    let removed = removed.passkey.unwrap();
    assert!(removed.removed_at.is_some());
    assert_eq!(removed.removed_device, "iphone");
}

// Review of #521, finding 3: a revoked device's passkey request is declined,
// not approved; and finding (ListPasskeyRequests): a device lists only its
// own requests.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_phone_adds_no_passkey() {
    let (daemon, addr) = phone_daemon_with(|_| {}).await;
    let phone = pair(&daemon.client, addr, "iphone").await;
    let ipad = pair(&daemon.client, addr, "ipad").await;
    let request = phone
        .add_passkey(&mut Authenticator::new(Algorithm::Es256))
        .await
        .unwrap();
    let listed: v1::ListPasskeyRequestsResponse = ipad
        .call(
            "/reef.api.v1.IdentityService/ListPasskeyRequests",
            &v1::ListPasskeyRequestsRequest::default(),
        )
        .await
        .unwrap();
    assert_eq!(listed.requests, [], "another device sees none of it");

    daemon.client.revoke_remote_token("iphone").await.unwrap();
    let refused = daemon
        .client
        .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
            id: request.id.clone(),
            resolution: Some(v1::resolve_passkey_request_request::Resolution::Confirm(
                true,
            )),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::PASSKEY_REQUEST_RESOLVED);
    assert_eq!(refused.metadata()["state"], "declined");
    assert_eq!(passkeys(&daemon).await, []);
}
