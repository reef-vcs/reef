//! Witness statements (R4.01, ADR 0127 decision 11): a daemon's or a
//! store's signed statement of when it first saw an attestation.
//!
//! A witness is a fifth predicate type in [ADR 0055]'s envelope format: an
//! in-toto Statement v1 whose one subject is the attested envelope's
//! SHA-256 id, predicate type [`WITNESS_PREDICATE_TYPE`], and predicate:
//!
//! ```json
//! {"_type":"https://in-toto.io/Statement/v1",
//!  "subject":[{"name":"attestation","digest":{"sha256":"<attestation id>"}}],
//!  "predicateType":"urn:reef-vcs:witness:v1",
//!  "predicate":{"witnessedOn":"2026-11-06T12:00:00Z",
//!               "witness":{"kind":"reef-daemon","keyId":"<SHA-256 of the signer's SPKI>"}}}
//! ```
//!
//! in a DSSE envelope with one ed25519 signature, at most
//! [`MAX_WITNESS_ENVELOPE`] bytes. Everything here is pure: no clock, no
//! database, no I/O. The key id is not a claim to believe: both the
//! predicate's `keyId` and the envelope's `keyid` must equal the SHA-256
//! of the `SubjectPublicKeyInfo` that verified the signature, and trust is
//! decided on that computed id. [`witness_time`] computes the time a row
//! is judged at from the witnesses that count at the moment of judgement.

use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::envelope::Envelope;
use crate::keys::{PublicKey, SigningKey};
use crate::statement::{ResourceDescriptor, format_time, parse_time};
use crate::verify::{Opened, predicate_error, statement_value};
use crate::{Invalid, PAYLOAD_TYPE, STATEMENT_TYPE};

/// The witness predicate type (ADR 0127 decision 11).
pub const WITNESS_PREDICATE_TYPE: &str = "urn:reef-vcs:witness:v1";

/// The largest witness envelope accepted, as received: 4 KiB.
pub const MAX_WITNESS_ENVELOPE: usize = 4096;

/// The subject's `name`, which must be exactly this.
pub const SUBJECT_NAME: &str = "attestation";

/// The subject's digest algorithm: the attested envelope's SHA-256 id.
pub const SHA256: &str = "sha256";

/// A string enumeration of the witness predicate, with its JSON value.
macro_rules! vocabulary {
    ($(#[$doc:meta])* $name:ident { $($(#[$vdoc:meta])* $variant:ident = $text:literal,)* }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($(#[$vdoc])* $variant,)*
        }

        impl $name {
            /// Every value this reader knows.
            pub const ALL: &'static [$name] = &[$($name::$variant,)*];

            /// The value as the predicate writes it.
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text,)*
                }
            }

            /// The value `text` names; `None` for one this reader does not
            /// know.
            pub fn parse(text: &str) -> Option<$name> {
                $name::ALL.iter().copied().find(|value| value.as_str() == text)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

vocabulary! {
    /// Who issued a witness statement.
    WitnessKind {
        /// A Reef daemon's authority key.
        ReefDaemon = "reef-daemon",
        /// A Reef store's signing key.
        ReefStore = "reef-store",
    }
}

/// A time as a witness statement and witness judgement hold it: unix
/// milliseconds after the epoch, truncated to the millisecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// `millis` after the Unix epoch.
    pub const fn from_millis(millis: i64) -> Timestamp {
        Timestamp(millis)
    }

    /// The milliseconds after the Unix epoch.
    pub const fn millis(self) -> i64 {
        self.0
    }
}

/// What a signer states. Input to [`sign_witness`] only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitnessStatement {
    /// The attested envelope's SHA-256 id, 64 lowercase hex digits.
    pub attestation: String,
    /// When the signer first saw it.
    pub witnessed_on: Timestamp,
    /// Who is signing.
    pub kind: WitnessKind,
}

/// The witness Statement as JSON reads and writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "evidence.WitnessStatement")]
pub struct WitnessStatementDocument {
    /// `https://in-toto.io/Statement/v1`.
    #[serde(rename = "_type")]
    #[schemars(extend("const" = "https://in-toto.io/Statement/v1"))]
    pub type_: String,
    /// Exactly one: `{"name": "attestation", "digest": {"sha256": <the
    /// attestation's id>}}`.
    #[schemars(length(min = 1, max = 1))]
    pub subject: Vec<ResourceDescriptor>,
    /// `urn:reef-vcs:witness:v1`.
    #[serde(rename = "predicateType")]
    #[schemars(extend("const" = "urn:reef-vcs:witness:v1"))]
    pub predicate_type: String,
    /// When and by whom the attestation was witnessed.
    pub predicate: WitnessPredicateDocument,
}

/// The witness predicate, as JSON reads and writes it. Fields are only ever
/// added (ADR 0055's rules); unknown ones are kept and ignored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "evidence.WitnessPredicate")]
pub struct WitnessPredicateDocument {
    /// When the signer first saw the attestation: RFC 3339 in UTC with `Z`.
    pub witnessed_on: String,
    /// Who signed the witness.
    pub witness: WitnessSignerDocument,
    /// Fields a later Reef added that this one does not know.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

/// The signer named in a witness predicate. Declared, and checked against
/// the key that verified the signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "evidence.WitnessSigner")]
pub struct WitnessSignerDocument {
    /// `reef-daemon` or `reef-store`.
    #[schemars(extend("enum" = ["reef-daemon", "reef-store"]))]
    pub kind: String,
    /// SHA-256 of the signer's DER `SubjectPublicKeyInfo`, lowercase hex.
    #[schemars(regex(pattern = r"^[0-9a-f]{64}$"))]
    pub key_id: String,
}

/// Signs a witness statement with `key`: the key id is the signing key's,
/// computed, so the caller cannot name another. Refuses a statement that
/// [`check_witness`] would refuse, or one over [`MAX_WITNESS_ENVELOPE`].
pub fn sign_witness(statement: &WitnessStatement, key: &SigningKey) -> Result<Envelope, Invalid> {
    if !crate::is_lower_hex(&statement.attestation, 64) {
        return Err(Invalid::Subject(format!(
            "the attestation id {:?} is not 64 lowercase hex digits",
            statement.attestation
        )));
    }
    let millis = u64::try_from(statement.witnessed_on.millis())
        .map_err(|_| predicate_error("witnessedOn", "before 1970"))?;
    let witnessed_on = format_time("witnessedOn", UNIX_EPOCH + Duration::from_millis(millis))?;
    let document = WitnessStatementDocument {
        type_: STATEMENT_TYPE.to_owned(),
        subject: vec![ResourceDescriptor {
            name: Some(SUBJECT_NAME.to_owned()),
            uri: None,
            digest: BTreeMap::from([(SHA256.to_owned(), statement.attestation.clone())]),
            media_type: None,
            annotations: None,
        }],
        predicate_type: WITNESS_PREDICATE_TYPE.to_owned(),
        predicate: WitnessPredicateDocument {
            witnessed_on,
            witness: WitnessSignerDocument {
                kind: statement.kind.as_str().to_owned(),
                key_id: key.public_key().id().to_string(),
            },
            unknown: BTreeMap::new(),
        },
    };
    let payload = serde_json::to_vec(&document).unwrap_or_default();
    parse_witness(&payload, key.public_key(), &statement.attestation)?;
    let envelope = key.sign(PAYLOAD_TYPE, &payload);
    let size = envelope.to_bytes().len();
    if size > MAX_WITNESS_ENVELOPE {
        return Err(Invalid::WitnessSize(size));
    }
    Ok(envelope)
}

/// A witness statement that verified under the key sent.
///
/// Only [`check_witness`] constructs one: its fields are private and read
/// through getters, so a value that did not verify cannot be passed to
/// [`witness_time`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedWitness {
    attestation: String,
    witnessed_on: Timestamp,
    kind: WitnessKind,
    key_id: String,
}

impl CheckedWitness {
    /// The attested envelope's SHA-256 id.
    pub fn attestation(&self) -> &str {
        &self.attestation
    }

    /// When the signer first saw it.
    pub fn witnessed_on(&self) -> Timestamp {
        self.witnessed_on
    }

    /// Who signed it.
    pub fn kind(&self) -> WitnessKind {
        self.kind
    }

    /// SHA-256 of the `SubjectPublicKeyInfo` that verified the signature,
    /// computed here, never the predicate's claim.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}

/// Checks a witness envelope in ADR 0055's order: the size and the
/// envelope; the key; the signature, whose `keyid` must equal the key's
/// SHA-256 id; and only then the statement, whose subject must be
/// `attestation_id` and whose predicate's `keyId` must equal that same
/// computed id.
pub fn check_witness(
    envelope: &[u8],
    spki: &[u8],
    attestation_id: &str,
) -> Result<CheckedWitness, Invalid> {
    if envelope.len() > MAX_WITNESS_ENVELOPE {
        return Err(Invalid::WitnessSize(envelope.len()));
    }
    let opened = Opened::parse(envelope)?;
    let key = PublicKey::from_spki(spki)?;
    opened.verify(&key)?;
    parse_witness(&opened.payload, &key, attestation_id)
}

/// The witness statement in `payload`, checked field by field against the
/// key that verified the envelope and the attestation's id.
fn parse_witness(
    payload: &[u8],
    key: &PublicKey,
    attestation_id: &str,
) -> Result<CheckedWitness, Invalid> {
    let value = statement_value(payload)?;
    let Value::Object(root) = &value else {
        return Err(Invalid::Statement("it is not a JSON object".into()));
    };
    match root.get("predicateType") {
        Some(Value::String(t)) if t == WITNESS_PREDICATE_TYPE => {}
        Some(Value::String(t)) => {
            return Err(Invalid::Statement(format!(
                "predicateType is {t:?}, not {WITNESS_PREDICATE_TYPE:?}"
            )));
        }
        _ => {
            return Err(Invalid::Statement(
                "predicateType is missing or not a string".into(),
            ));
        }
    }
    let attestation = witness_subject(root.get("subject"))?;
    if attestation != attestation_id {
        return Err(Invalid::Subject(format!(
            "the subject's sha256 {attestation} is not the attestation's id {attestation_id}"
        )));
    }
    let Some(Value::Object(predicate)) = root.get("predicate") else {
        return Err(Invalid::Predicate {
            field: String::new(),
            message: "the predicate is missing or not a JSON object".into(),
        });
    };
    let witnessed_on = match predicate.get("witnessedOn") {
        Some(Value::String(text)) => parse_time(text).ok_or_else(|| {
            predicate_error(
                "witnessedOn",
                "an RFC 3339 time in UTC ending in Z, such as 2026-11-06T12:00:00Z",
            )
        })?,
        Some(_) => return Err(predicate_error("witnessedOn", "not a string")),
        None => return Err(predicate_error("witnessedOn", "required")),
    };
    let Some(Value::Object(witness)) = predicate.get("witness") else {
        return Err(predicate_error("witness", "missing or not a JSON object"));
    };
    let kind = match witness.get("kind") {
        Some(Value::String(text)) => WitnessKind::parse(text).ok_or_else(|| {
            predicate_error(
                "witness",
                format!(
                    "kind {text:?} is not one this reader knows: {}",
                    WitnessKind::ALL
                        .iter()
                        .map(|kind| kind.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
        })?,
        Some(_) => return Err(predicate_error("witness", "kind is not a string")),
        None => return Err(predicate_error("witness", "kind is required")),
    };
    let claimed = match witness.get("keyId") {
        Some(Value::String(text)) => crate::KeyId::parse(text)
            .ok_or_else(|| predicate_error("witness", "keyId is not 64 lowercase hex digits"))?,
        Some(_) => return Err(predicate_error("witness", "keyId is not a string")),
        None => return Err(predicate_error("witness", "keyId is required")),
    };
    if &claimed != key.id() {
        return Err(predicate_error(
            "witness",
            format!("keyId {claimed} is not the signing key's {}", key.id()),
        ));
    }
    Ok(CheckedWitness {
        attestation: attestation.to_owned(),
        witnessed_on: Timestamp::from_millis(witnessed_on),
        kind,
        key_id: key.id().to_string(),
    })
}

/// The subject's `sha256`: exactly one subject, named `attestation`, whose
/// digest is only a `sha256` of 64 lowercase hex digits.
fn witness_subject(subject: Option<&Value>) -> Result<&str, Invalid> {
    let bad = |message: String| Err(Invalid::Subject(message));
    let Some(Value::Array(subjects)) = subject else {
        return bad("subject is missing or not an array".into());
    };
    let [Value::Object(only)] = subjects.as_slice() else {
        return bad(format!(
            "{} subjects; a witness is about exactly one attestation",
            subjects.len()
        ));
    };
    match only.get("name") {
        Some(Value::String(name)) if name == SUBJECT_NAME => {}
        _ => return bad(format!("the subject's name must be {SUBJECT_NAME:?}")),
    }
    for field in ["uri", "mediaType"] {
        if only.get(field).is_some_and(|value| !value.is_string()) {
            return bad(format!("the subject's {field} is not a string"));
        }
    }
    if only
        .get("annotations")
        .is_some_and(|value| !value.is_object())
    {
        return bad("the subject's annotations is not an object".into());
    }
    let Some(Value::Object(digest)) = only.get("digest") else {
        return bad("the subject has no digest object".into());
    };
    if let Some(other) = digest.keys().find(|key| *key != SHA256) {
        return bad(format!(
            "the subject's digest has {other:?}; it has only {SHA256}"
        ));
    }
    match digest.get(SHA256) {
        Some(Value::String(sha256)) if crate::is_lower_hex(sha256, 64) => Ok(sha256),
        Some(_) => bad("the subject's sha256 is not 64 lowercase hex digits".into()),
        None => bad("the subject's digest has no sha256".into()),
    }
}

/// A key's status at the moment of judgement: trusted for witnessing, with
/// its life `[created_at, retired_at)`; retired keys keep their life; a
/// revoked key is never returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitnessKey {
    /// The key's id, SHA-256 of its `SubjectPublicKeyInfo`.
    pub key_id: String,
    /// When the key was created.
    pub created_at: Timestamp,
    /// When it was retired; `None` while it is current.
    pub retired_at: Option<Timestamp>,
}

/// The time `attestation_id`'s row is judged at (ADR 0057 decision 6 as
/// amended by ADR 0127 decision 11), called at every judgement, never once
/// at import: the earlier of `received` and the earliest `witnessed_on`
/// among `witnesses` for `attestation_id` whose key `trusted` returns now,
/// inside that key's life `[created_at, retired_at)`. A witness for another
/// attestation, under an untrusted key, or outside its key's life, is
/// ignored; the result is never later than `received`.
pub fn witness_time(
    attestation_id: &str,
    witnesses: &[CheckedWitness],
    trusted: &dyn Fn(&str) -> Option<WitnessKey>,
    received: Timestamp,
) -> Timestamp {
    let mut earliest = received;
    for witness in witnesses {
        if witness.attestation() != attestation_id {
            continue;
        }
        let Some(key) = trusted(witness.key_id()) else {
            continue;
        };
        if key.key_id != witness.key_id() {
            continue;
        }
        let at = witness.witnessed_on();
        if at < key.created_at {
            continue;
        }
        if key.retired_at.is_some_and(|retired| at >= retired) {
            continue;
        }
        if at < earliest {
            earliest = at;
        }
    }
    earliest
}
