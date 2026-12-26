//! Witness statements (R4.01 PR 2 test 1): signing, checking, one refusal
//! per check, and the committed vectors under `tests/vectors/witness/`.
//!
//! The vectors are what this file makes from fixed seeds: a valid witness,
//! its envelope and its key, and one forged vector per refusal, with
//! `refusals.json` naming each one's check. `the_vectors_verify` fails when
//! they drift, and `REEF_UPDATE_FIXTURES=1` rewrites them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests: a panic is the failure report"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use reef_evidence::witness::{
    MAX_WITNESS_ENVELOPE, Timestamp, WITNESS_PREDICATE_TYPE, WitnessKind, WitnessStatement,
    check_witness, sign_witness,
};
use reef_evidence::{Invalid, PAYLOAD_TYPE, PublicKey, SigningKey};
use serde_json::{Value, json};

/// The signer's seed.
const KEY_SEED: [u8; 32] = [0x5a; 32];
/// Someone else's seed.
const OTHER_SEED: [u8; 32] = [0x6b; 32];

const ATTESTATION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_ATTESTATION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// 2026-11-06T12:00:00Z.
const WITNESSED_ON: i64 = 1_793_966_400_000;

fn key() -> SigningKey {
    SigningKey::from_seed(&KEY_SEED).unwrap()
}

fn other_key() -> SigningKey {
    SigningKey::from_seed(&OTHER_SEED).unwrap()
}

fn spki() -> Vec<u8> {
    key().public_key().spki().to_vec()
}

fn statement(attestation: &str, witnessed_on: &str, kind: &str, key_id: &str) -> Value {
    json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{"name": "attestation", "digest": {"sha256": attestation}}],
        "predicateType": WITNESS_PREDICATE_TYPE,
        "predicate": {
            "witnessedOn": witnessed_on,
            "witness": {"kind": kind, "keyId": key_id}
        }
    })
}

fn valid_statement() -> Value {
    statement(
        ATTESTATION,
        "2026-11-06T12:00:00Z",
        "reef-daemon",
        key().public_key().id().as_str(),
    )
}

/// `value`'s payload signed by the held key.
fn signed_payload(value: &Value) -> Vec<u8> {
    let payload = serde_json::to_vec(value).unwrap();
    key().sign(PAYLOAD_TYPE, &payload).to_bytes()
}

/// The valid statement after `change`, signed by the held key.
fn signed_with(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value = valid_statement();
    change(&mut value);
    signed_payload(&value)
}

fn envelope_json(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(&envelope()).unwrap();
    change(&mut value);
    serde_json::to_vec(&value).unwrap()
}

fn envelope() -> Vec<u8> {
    sign_witness(
        &WitnessStatement {
            attestation: ATTESTATION.to_owned(),
            witnessed_on: Timestamp::from_millis(WITNESSED_ON),
            kind: WitnessKind::ReefDaemon,
        },
        &key(),
    )
    .unwrap()
    .to_bytes()
}

/// What a forged vector is refused with.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Expect {
    /// [`Invalid::check`] and [`Invalid::field`].
    Check(&'static str, Option<&'static str>),
    /// [`Invalid::Signature`].
    Signature,
}

/// One forged vector per refusal of test 1, with its expected refusal.
#[expect(clippy::too_many_lines, reason = "a table")]
fn refusals() -> Vec<(&'static str, Vec<u8>, Expect)> {
    use Expect::{Check, Signature};
    let held = key().public_key().id().to_string();
    let other = other_key().public_key().id().to_string();
    let payload = serde_json::to_vec(&valid_statement()).unwrap();
    let text = String::from_utf8(payload.clone()).unwrap();
    vec![
        // Size: a signed statement padded past 4 KiB.
        (
            "size",
            signed_with(|s| s["predicate"]["pad"] = json!("x".repeat(4096))),
            Check("size", None),
        ),
        (
            "not-json",
            b"{\"payload\": ".to_vec(),
            Check("envelope", None),
        ),
        (
            "payload-type",
            envelope_json(|e| e["payloadType"] = json!("application/json")),
            Check("payload_type", None),
        ),
        (
            "two-signatures",
            envelope_json(|e| {
                let one = e["signatures"][0].clone();
                e["signatures"].as_array_mut().unwrap().push(one);
            }),
            Check("signatures", None),
        ),
        // The envelope's keyid is another key's id.
        (
            "envelope-keyid",
            envelope_json(|e| e["signatures"][0]["keyid"] = json!(other)),
            Check("key_id", None),
        ),
        // The envelope claims the held key's id, but another key signed it.
        (
            "other-signer",
            {
                let payload = serde_json::to_vec(&valid_statement()).unwrap();
                let bytes = other_key().sign(PAYLOAD_TYPE, &payload).to_bytes();
                envelope_json_of(&bytes, |e| e["signatures"][0]["keyid"] = json!(held))
            },
            Signature,
        ),
        (
            "wrong-statement-type",
            signed_with(|s| s["_type"] = json!("https://in-toto.io/Statement/v2")),
            Check("statement", None),
        ),
        (
            "predicate-type",
            signed_with(|s| s["predicateType"] = json!("urn:reef-vcs:evidence:v1")),
            Check("statement", None),
        ),
        // The subject is another attestation, or not the required shape.
        (
            "another-attestation",
            signed_with(|s| {
                s["subject"][0]["digest"]["sha256"] = json!(OTHER_ATTESTATION);
            }),
            Check("subject", None),
        ),
        (
            "subject-name",
            signed_with(|s| s["subject"][0]["name"] = json!("tree")),
            Check("subject", None),
        ),
        (
            "subject-other-digest",
            signed_with(|s| {
                s["subject"][0]["digest"] = json!({"gitTree": ATTESTATION});
            }),
            Check("subject", None),
        ),
        (
            "two-subjects",
            signed_with(|s| {
                let one = s["subject"][0].clone();
                s["subject"].as_array_mut().unwrap().push(one);
            }),
            Check("subject", None),
        ),
        // Predicate fields out of their bounds.
        (
            "witnessed-on",
            signed_with(|s| s["predicate"]["witnessedOn"] = json!("2026-11-06T12:00:00+00:00")),
            Check("predicate", Some("witnessedOn")),
        ),
        (
            "missing-witness",
            signed_with(|s| {
                s["predicate"].as_object_mut().unwrap().remove("witness");
            }),
            Check("predicate", Some("witness")),
        ),
        (
            "unknown-kind",
            signed_with(|s| s["predicate"]["witness"]["kind"] = json!("reef-printer")),
            Check("predicate", Some("witness")),
        ),
        (
            "claimed-key-id",
            signed_with(|s| s["predicate"]["witness"]["keyId"] = json!(other)),
            Check("predicate", Some("witness")),
        ),
        (
            "malformed-key-id",
            signed_with(|s| s["predicate"]["witness"]["keyId"] = json!("abcd")),
            Check("predicate", Some("witness")),
        ),
        (
            "duplicate-predicate",
            signed(
                text.replacen(
                    "\"kind\":\"reef-daemon\"",
                    "\"kind\":\"reef-store\",\"kind\":\"reef-daemon\"",
                    1,
                )
                .as_bytes(),
            ),
            Check("predicate", Some("witness")),
        ),
    ]
}

fn signed(payload: &[u8]) -> Vec<u8> {
    key().sign(PAYLOAD_TYPE, payload).to_bytes()
}

fn vectors_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/witness")
}

/// Every vector file and its bytes.
fn files() -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    files.insert("valid.json".to_owned(), envelope());
    files.insert(
        "key.pub.pem".to_owned(),
        key().public_key().to_pem().into_bytes(),
    );
    let mut manifest = Vec::new();
    for (file, bytes, expect) in refusals() {
        let (check, field) = match &expect {
            Expect::Check(check, field) => (json!(check), json!(field)),
            Expect::Signature => (Value::Null, Value::Null),
        };
        manifest.push(json!({
            "file": format!("{file}.json"),
            "check": check,
            "field": field,
            "signature_invalid": expect == Expect::Signature,
        }));
        files.insert(format!("{file}.json"), bytes);
    }
    let manifest = json!({
        "valid": {
            "file": "valid.json",
            "key": "key.pub.pem",
            "key_id": key().public_key().id().as_str(),
            "attestation": ATTESTATION,
            "witnessed_on": WITNESSED_ON,
            "kind": "reef-daemon",
        },
        "max_envelope_bytes": MAX_WITNESS_ENVELOPE,
        "refusals": manifest,
    });
    let mut bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    bytes.push(b'\n');
    files.insert("refusals.json".to_owned(), bytes);
    files
}

#[test]
fn a_witness_does_not_verify_for_another_attestation() {
    let envelope = envelope();
    let checked = check_witness(&envelope, &spki(), ATTESTATION).unwrap();
    assert_eq!(checked.attestation(), ATTESTATION);
    assert_eq!(checked.witnessed_on(), Timestamp::from_millis(WITNESSED_ON));
    assert_eq!(checked.kind(), WitnessKind::ReefDaemon);
    assert_eq!(checked.key_id(), key().public_key().id().as_str());

    // The same bytes checked against another attestation's id are refused.
    let error = check_witness(&envelope, &spki(), OTHER_ATTESTATION).unwrap_err();
    assert_eq!(error.check(), Some("subject"), "{error}");
    // And a witness signed for another attestation does not verify here.
    let other = sign_witness(
        &WitnessStatement {
            attestation: OTHER_ATTESTATION.to_owned(),
            witnessed_on: Timestamp::from_millis(WITNESSED_ON),
            kind: WitnessKind::ReefStore,
        },
        &key(),
    )
    .unwrap()
    .to_bytes();
    let error = check_witness(&other, &spki(), ATTESTATION).unwrap_err();
    assert_eq!(error.check(), Some("subject"), "{error}");
    // A store witness of the right shape reads as its kind.
    let checked = check_witness(&other, &spki(), OTHER_ATTESTATION).unwrap();
    assert_eq!(checked.kind(), WitnessKind::ReefStore);
}

#[test]
fn an_unknown_kind_is_refused() {
    let envelope = signed_with(|s| s["predicate"]["witness"]["kind"] = json!("reef-printer"));
    let error = check_witness(&envelope, &spki(), ATTESTATION).unwrap_err();
    assert_eq!(error.check(), Some("predicate"), "{error}");
    assert_eq!(error.field(), Some("witness"), "{error}");
    assert!(error.to_string().contains("reef-printer"), "{error}");
}

#[test]
fn a_witness_naming_another_keys_key_id_is_refused() {
    let held = key().public_key().id().to_string();
    let other = other_key().public_key().id().to_string();

    // The predicate's keyId is another key's id.
    let envelope = signed_with(|s| s["predicate"]["witness"]["keyId"] = json!(other));
    let error = check_witness(&envelope, &spki(), ATTESTATION).unwrap_err();
    assert_eq!(error.check(), Some("predicate"), "{error}");
    assert_eq!(error.field(), Some("witness"), "{error}");
    assert!(error.to_string().contains(&other), "{error}");

    // The envelope's keyid is another key's id.
    let envelope = envelope_json(|e| e["signatures"][0]["keyid"] = json!(other));
    let error = check_witness(&envelope, &spki(), ATTESTATION).unwrap_err();
    assert_eq!(
        error,
        Invalid::KeyId {
            found: other.clone(),
            expected: held,
        }
    );

    // Both claims name the other key while the held key signed.
    let envelope = signed_with(|s| s["predicate"]["witness"]["keyId"] = json!(other));
    let envelope = envelope_json_of(&envelope, |e| e["signatures"][0]["keyid"] = json!(other));
    let error = check_witness(&envelope, &spki(), ATTESTATION).unwrap_err();
    assert_eq!(error.check(), Some("key_id"), "{error}");
}

fn envelope_json_of(bytes: &[u8], change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(bytes).unwrap();
    change(&mut value);
    serde_json::to_vec(&value).unwrap()
}

#[test]
fn a_witness_over_4_kib_is_refused() {
    let envelope = signed_with(|s| s["predicate"]["pad"] = json!("x".repeat(MAX_WITNESS_ENVELOPE)));
    assert!(envelope.len() > MAX_WITNESS_ENVELOPE);
    let error = check_witness(&envelope, &spki(), ATTESTATION).unwrap_err();
    assert!(matches!(error, Invalid::WitnessSize(_)), "{error}");
    assert_eq!(error.check(), Some("size"), "{error}");
    assert!(error.to_string().contains("4096"), "{error}");
}

#[test]
fn the_vectors_verify() {
    let dir = vectors_dir();
    let update = std::env::var_os("REEF_UPDATE_FIXTURES").is_some();
    if update {
        std::fs::create_dir_all(&dir).unwrap();
    }
    for (name, bytes) in files() {
        let path = dir.join(&name);
        if update {
            std::fs::write(&path, &bytes).unwrap();
            continue;
        }
        let found = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("{name}: {error}; run with REEF_UPDATE_FIXTURES=1"));
        assert!(
            found == bytes,
            "{name} is stale; run with REEF_UPDATE_FIXTURES=1"
        );
    }

    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("refusals.json")).unwrap()).unwrap();
    let valid = &manifest["valid"];
    let envelope = std::fs::read(dir.join(valid["file"].as_str().unwrap())).unwrap();
    let pem = std::fs::read_to_string(dir.join(valid["key"].as_str().unwrap())).unwrap();
    let public = PublicKey::from_pem(&pem).unwrap();
    assert_eq!(public.id().as_str(), valid["key_id"].as_str().unwrap());
    let attestation = valid["attestation"].as_str().unwrap();
    let checked = check_witness(&envelope, public.spki(), attestation).unwrap();
    assert_eq!(checked.key_id(), public.id().as_str());
    assert_eq!(checked.attestation(), attestation);
    assert_eq!(
        checked.witnessed_on(),
        Timestamp::from_millis(valid["witnessed_on"].as_i64().unwrap())
    );
    assert_eq!(checked.kind(), WitnessKind::ReefDaemon);
    assert_eq!(
        manifest["max_envelope_bytes"].as_u64().unwrap(),
        u64::try_from(MAX_WITNESS_ENVELOPE).unwrap()
    );

    let mut refused = 0;
    for refusal in manifest["refusals"].as_array().unwrap() {
        let file = refusal["file"].as_str().unwrap();
        let bytes = std::fs::read(dir.join(file)).unwrap();
        let Err(error) = check_witness(&bytes, public.spki(), attestation) else {
            panic!("{file} was accepted");
        };
        if refusal["signature_invalid"] == true {
            assert!(
                matches!(error, Invalid::Signature { .. }),
                "{file}: {error}"
            );
            assert_eq!(refusal["check"], Value::Null, "{file}");
        } else {
            assert_eq!(refusal["check"].as_str(), error.check(), "{file}: {error}");
            assert_eq!(refusal["field"].as_str(), error.field(), "{file}: {error}");
        }
        refused += 1;
    }
    assert!(refused >= 10, "only {refused} forged vectors");
}
