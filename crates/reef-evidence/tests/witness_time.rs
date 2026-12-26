//! Witness time (R4.01 PR 2 test 2): when a witness counts, and that the
//! judged time is never later than receipt.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: a panic is the failure report"
)]

use reef_evidence::SigningKey;
use reef_evidence::witness::{
    CheckedWitness, Timestamp, WitnessKey, WitnessKind, WitnessStatement, check_witness,
    sign_witness, witness_time,
};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Received at 2026-11-06T12:00:00Z.
const R: i64 = 1_793_966_400_000;
/// One hour before receipt.
const T: i64 = R - 3_600_000;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_seed(&[seed; 32]).unwrap()
}

fn checked(key: &SigningKey, attestation: &str, at: i64) -> CheckedWitness {
    let envelope = sign_witness(
        &WitnessStatement {
            attestation: attestation.to_owned(),
            witnessed_on: Timestamp::from_millis(at),
            kind: WitnessKind::ReefDaemon,
        },
        key,
    )
    .unwrap()
    .to_bytes();
    check_witness(&envelope, key.public_key().spki(), attestation).unwrap()
}

fn witness_key(key: &SigningKey, created: i64, retired: Option<i64>) -> WitnessKey {
    WitnessKey {
        key_id: key.public_key().id().to_string(),
        created_at: Timestamp::from_millis(created),
        retired_at: retired.map(Timestamp::from_millis),
    }
}

fn at(ms: i64) -> Timestamp {
    Timestamp::from_millis(ms)
}

#[test]
fn ignores_an_untrusted_earlier_witness() {
    let trusted_key = key(1);
    let untrusted_key = key(2);
    let witnesses = [
        checked(&untrusted_key, A, T),
        checked(&trusted_key, A, T + 600_000),
    ];
    let trust = |key_id: &str| {
        (key_id == trusted_key.public_key().id().as_str())
            .then(|| witness_key(&trusted_key, T - 3_600_000, None))
    };
    assert_eq!(
        witness_time(A, &witnesses, &trust, at(R)),
        at(T + 600_000),
        "the untrusted key's earlier time is ignored"
    );
    // With only an untrusted witness, the receipt time stands.
    assert_eq!(witness_time(A, &witnesses[..1], &trust, at(R)), at(R));
}

#[test]
fn ignores_a_revoked_key_whatever_time_it_claims() {
    let revoked = key(3);
    let trusted_key = key(4);
    let witnesses = [
        checked(&revoked, A, T - 1_800_000),
        checked(&trusted_key, A, T),
    ];
    // A revoked key is never returned by the lookup (ADR 0127 decision 11:
    // a key with an `invalid_from` never counts, whatever time it claims).
    let trust = |key_id: &str| {
        if key_id == trusted_key.public_key().id().as_str() {
            Some(witness_key(&trusted_key, T - 3_600_000, None))
        } else {
            None
        }
    };
    assert_eq!(witness_time(A, &witnesses, &trust, at(R)), at(T));
    assert_eq!(
        witness_time(A, &witnesses[..1], &trust, at(R)),
        at(R),
        "the revoked key's witness never sets the time"
    );
}

#[test]
fn ignores_a_witness_outside_its_keys_life() {
    let key = key(5);
    let created = T;
    // Half an hour before receipt, so a witness at or after retirement
    // would move the time if the life's end were not checked.
    let retired = T + 1_800_000;
    let life = |_: &str| Some(witness_key(&key, created, Some(retired)));

    // At created_at counts; one millisecond before it does not.
    assert_eq!(
        witness_time(A, &[checked(&key, A, created)], &life, at(R)),
        at(created)
    );
    assert_eq!(
        witness_time(A, &[checked(&key, A, created - 1)], &life, at(R)),
        at(R)
    );
    // The life ends at retired_at, which is not inside it.
    assert_eq!(
        witness_time(A, &[checked(&key, A, retired - 1)], &life, at(R)),
        at(retired - 1)
    );
    assert_eq!(
        witness_time(A, &[checked(&key, A, retired)], &life, at(R)),
        at(R)
    );
    assert_eq!(
        witness_time(A, &[checked(&key, A, retired + 1)], &life, at(R)),
        at(R)
    );
    // A current key has no end.
    let current = |_: &str| Some(witness_key(&key, created, None));
    assert_eq!(
        witness_time(A, &[checked(&key, A, R - 1)], &current, at(R)),
        at(R - 1)
    );
}

#[test]
fn is_never_after_received() {
    let key = key(6);
    let trust = |_: &str| Some(witness_key(&key, T - 3_600_000, None));
    // A witness claiming a time after receipt is clamped to receipt.
    assert_eq!(
        witness_time(A, &[checked(&key, A, R + 60_000)], &trust, at(R)),
        at(R)
    );
    assert_eq!(
        witness_time(A, &[checked(&key, A, R)], &trust, at(R)),
        at(R)
    );
    // An earlier one still moves the time back.
    assert_eq!(
        witness_time(A, &[checked(&key, A, R - 1)], &trust, at(R)),
        at(R - 1)
    );
}

#[test]
fn ignores_a_checked_witness_for_another_attestation() {
    let key = key(7);
    let trust = |_: &str| Some(witness_key(&key, T - 3_600_000, None));
    let other = checked(&key, B, T);
    let ours = checked(&key, A, T + 600_000);
    assert_eq!(
        witness_time(A, std::slice::from_ref(&other), &trust, at(R)),
        at(R)
    );
    assert_eq!(
        witness_time(A, &[other, ours], &trust, at(R)),
        at(T + 600_000)
    );
}
