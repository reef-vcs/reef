//! Attestation validation, witness merge and chains (ADR 0127 decision 11;
//! ADR 0129 decision 8).

use std::collections::{BTreeMap, HashSet};

use reef_api::store::v1;
use reef_evidence::keys::{KeyId, PublicKey};
use reef_evidence::session::{self, Authority, IssuerKind};
use reef_evidence::sigstore::{TrustedRoot, check_sigstore_bundle};
use reef_evidence::witness::{self, MAX_WITNESS_ENVELOPE};
use reef_evidence::{Invalid, MAX_ENVELOPE_BYTES, Verified, provenance};
use tonic::Status;

use crate::limits::{
    MAX_ATTESTATIONS, MAX_BATCH_BYTES, MAX_CHANGE_IDS, MAX_RESPONSE_WITNESSES, MAX_WITNESSES,
};
use crate::names::parse_change_id;

/// One verified witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedWitness {
    /// The key id computed from `public_key`.
    pub key_id: String,
    /// The witness envelope.
    pub envelope: Vec<u8>,
    /// The witness signer's `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
}

/// One verified attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    /// The attestation's SHA-256 id.
    pub id: String,
    /// Its canonical envelope bytes.
    pub canonical: Vec<u8>,
    /// Its signer's `SubjectPublicKeyInfo`.
    pub public_key: Vec<u8>,
    /// Its certificate, empty when uncertified: a daemon's in canonical form,
    /// a Sigstore bundle as sent.
    pub certificate: Vec<u8>,
    /// The certificate signer's `SubjectPublicKeyInfo`.
    pub issuer_public_key: Vec<u8>,
    /// Its verified witnesses, one per key id.
    pub witnesses: Vec<CheckedWitness>,
    /// Its subject digest key.
    pub subject_key: String,
    /// Its subject digest hex.
    pub subject_hex: String,
    /// Its predicate type.
    pub predicate_type: String,
}

/// The `why` metadata of an `ATTESTATION_INVALID` refusal.
fn why_of(invalid: &Invalid) -> &'static str {
    match invalid {
        Invalid::Size(_) | Invalid::WitnessSize(_) => "size",
        Invalid::Envelope(_) => "envelope",
        Invalid::PayloadType(_) => "payload_type",
        Invalid::Signatures(_) => "signatures",
        Invalid::PublicKey(_) => "public_key",
        Invalid::KeyId { .. } => "key_id",
        Invalid::Signature { .. } => "signature",
        Invalid::Statement(_) => "statement",
        Invalid::Subject(_) => "subject",
        Invalid::PredicateType(_) => "predicate_type",
        Invalid::Predicate { .. } => "predicate",
        Invalid::UnknownAuthority { .. } => "authority",
        _ => "invalid",
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "callers build the message they hand over"
)]
fn attestation_invalid(index: usize, witness: Option<usize>, why: &str, message: String) -> Status {
    let mut metadata = BTreeMap::from([
        ("index".to_owned(), index.to_string()),
        ("why".to_owned(), why.to_owned()),
    ]);
    if let Some(witness) = witness {
        metadata.insert("witness".to_owned(), witness.to_string());
    }
    // The message is often a library's own words, which may quote the
    // envelope.
    let message = reef_api::error::echo(&message);
    crate::errors::invalid_argument(reef_api::error::ATTESTATION_INVALID, message, metadata)
}

fn attestation_bytes(att: &v1::Attestation) -> usize {
    let witnesses: usize = att
        .witnesses
        .iter()
        .map(|w| w.envelope.len().saturating_add(w.public_key.len()))
        .fold(0usize, usize::saturating_add);
    att.envelope
        .len()
        .saturating_add(att.public_key.len())
        .saturating_add(att.certificate.len())
        .saturating_add(att.issuer_public_key.len())
        .saturating_add(witnesses)
}

/// Checks one attestation as ADR 0055 decision 7 defines valid.
#[allow(
    clippy::too_many_lines,
    reason = "one attestation's checks read top to bottom in ADR 0055 decision 7's order"
)]
fn check_attestation(
    att: &v1::Attestation,
    index: usize,
    trusted_root: &TrustedRoot,
) -> Result<Checked, Status> {
    if att.envelope.len() > MAX_ENVELOPE_BYTES {
        return Err(attestation_invalid(
            index,
            None,
            "size",
            format!(
                "the envelope is {} bytes; evidence is at most {MAX_ENVELOPE_BYTES} bytes",
                att.envelope.len()
            ),
        ));
    }
    let (canonical, id, subject_key, subject_hex, predicate_type) =
        match Verified::check(&att.envelope, &att.public_key) {
            Ok(verified) => {
                let (subject_key, subject_hex) = verified
                    .statement
                    .subject
                    .first()
                    .and_then(|subject| {
                        subject
                            .digest
                            .iter()
                            .next()
                            .map(|(key, hex)| (key.clone(), hex.clone()))
                    })
                    .unwrap_or_default();
                (
                    verified.canonical,
                    verified.id,
                    subject_key,
                    subject_hex,
                    verified.statement.predicate_type,
                )
            }
            Err(evidence_error) => match provenance::check(&att.envelope, &att.public_key) {
                Ok(checked) => (
                    checked.canonical,
                    checked.id,
                    checked.record.commit.key().to_owned(),
                    checked.record.commit.as_str().to_owned(),
                    provenance::PROVENANCE_PREDICATE_TYPE.to_owned(),
                ),
                Err(_) => {
                    return Err(attestation_invalid(
                        index,
                        None,
                        why_of(&evidence_error),
                        evidence_error.to_string(),
                    ));
                }
            },
        };
    if canonical.len() > MAX_ENVELOPE_BYTES {
        return Err(attestation_invalid(
            index,
            None,
            "size",
            format!(
                "the envelope is {} bytes in canonical form; at most {MAX_ENVELOPE_BYTES}",
                canonical.len()
            ),
        ));
    }
    if att.certificate.is_empty() && !att.issuer_public_key.is_empty() {
        return Err(attestation_invalid(
            index,
            None,
            "certificate",
            "issuer_public_key is set without a certificate".to_owned(),
        ));
    }
    let mut certificate = att.certificate.clone();
    if !att.certificate.is_empty() {
        let signer = PublicKey::from_spki(&att.public_key)
            .map_err(|error| attestation_invalid(index, None, "certificate", error.to_string()))?;
        let bound_key_id = if att.issuer_public_key.is_empty() {
            let certified =
                check_sigstore_bundle(&att.certificate, trusted_root).map_err(|error| {
                    attestation_invalid(index, None, "certificate", error.to_string())
                })?;
            certified.public_key.id().clone()
        } else {
            let issuer = PublicKey::from_spki(&att.issuer_public_key).map_err(|error| {
                attestation_invalid(index, None, "certificate", error.to_string())
            })?;
            let authority = Authority {
                key: issuer.clone(),
                kind: IssuerKind::ReefDaemon,
                revocation: None,
            };
            let issuer_id = issuer.id().clone();
            let lookup = |id: &KeyId| (id == &issuer_id).then(|| authority.clone());
            let certified =
                session::check_certificate(&att.certificate, &lookup).map_err(|error| {
                    attestation_invalid(index, None, "certificate", error.to_string())
                })?;
            if certified.canonical.len() > MAX_ENVELOPE_BYTES {
                return Err(attestation_invalid(
                    index,
                    None,
                    "size",
                    format!(
                        "the certificate is {} bytes in canonical form; at most {MAX_ENVELOPE_BYTES}",
                        certified.canonical.len()
                    ),
                ));
            }
            certificate = certified.canonical;
            certified.binding.public_key.id().clone()
        };
        if bound_key_id != *signer.id() {
            return Err(attestation_invalid(
                index,
                None,
                "certificate",
                "the certificate binds another key".to_owned(),
            ));
        }
    }
    let mut witnesses = Vec::new();
    let mut key_ids = HashSet::new();
    for (witness_index, entry) in att.witnesses.iter().enumerate() {
        if entry.envelope.len() > MAX_WITNESS_ENVELOPE {
            return Err(attestation_invalid(
                index,
                Some(witness_index),
                "size",
                format!(
                    "a witness envelope is {} bytes; at most {MAX_WITNESS_ENVELOPE}",
                    entry.envelope.len()
                ),
            ));
        }
        let checked =
            witness::check_witness(&entry.envelope, &entry.public_key, &id).map_err(|error| {
                attestation_invalid(
                    index,
                    Some(witness_index),
                    why_of(&error),
                    error.to_string(),
                )
            })?;
        let key_id = checked.key_id().to_owned();
        if key_ids.insert(key_id.clone()) {
            witnesses.push(CheckedWitness {
                key_id,
                envelope: entry.envelope.clone(),
                public_key: entry.public_key.clone(),
            });
        }
    }
    Ok(Checked {
        id,
        canonical,
        public_key: att.public_key.clone(),
        certificate,
        issuer_public_key: att.issuer_public_key.clone(),
        witnesses,
        subject_key,
        subject_hex,
        predicate_type,
    })
}

/// The change ids the attestation at `index` of `request` is linked to: the
/// call's or its own, of which a valid request sets one field.
pub fn change_ids_of(request: &v1::PutAttestationsRequest, index: usize) -> Vec<String> {
    let own = request.attestation_change_ids.get(index);
    request
        .change_ids
        .iter()
        .chain(own.into_iter().flat_map(|list| &list.change_ids))
        .cloned()
        .collect()
}

/// Validates a `PutAttestations` request: bounds, the change ids, then every
/// attestation.
pub fn validate_put(
    request: &v1::PutAttestationsRequest,
    root: &TrustedRoot,
) -> Result<Vec<Checked>, Status> {
    if request.attestations.is_empty() {
        return Err(crate::errors::invalid_argument(
            "",
            "PutAttestations takes at least 1 attestation",
            BTreeMap::new(),
        ));
    }
    if request.attestations.len() > MAX_ATTESTATIONS {
        return Err(crate::errors::invalid_argument(
            reef_api::error::BATCH_TOO_LARGE,
            format!(
                "PutAttestations takes at most {MAX_ATTESTATIONS} attestations, not {}",
                request.attestations.len()
            ),
            BTreeMap::new(),
        ));
    }
    let lists = request.attestation_change_ids.len();
    // A client that fills both would link every attestation to every id, and no
    // call removes a link.
    if lists != 0 && !request.change_ids.is_empty() {
        return Err(crate::errors::invalid_argument(
            "",
            "PutAttestations takes change_ids or attestation_change_ids, not both",
            BTreeMap::new(),
        ));
    }
    if lists != 0 && lists != request.attestations.len() {
        return Err(crate::errors::invalid_argument(
            "",
            format!(
                "attestation_change_ids has {lists} entries for {} attestations",
                request.attestations.len()
            ),
            BTreeMap::new(),
        ));
    }
    // A stored id stays in every listing of its attestation, and a client
    // refuses a listing that holds one that is no change id.
    if let Some(index) = request
        .change_ids
        .iter()
        .position(|id| parse_change_id(id).is_none())
    {
        return Err(crate::errors::invalid_argument(
            "",
            format!("change id {index} is not 32 lowercase hex digits"),
            BTreeMap::new(),
        ));
    }
    for (attestation, list) in request.attestation_change_ids.iter().enumerate() {
        if let Some(index) = list
            .change_ids
            .iter()
            .position(|id| parse_change_id(id).is_none())
        {
            return Err(crate::errors::invalid_argument(
                "",
                format!(
                    "change id {index} of attestation {attestation} is not 32 lowercase hex digits"
                ),
                BTreeMap::from([("index".to_owned(), attestation.to_string())]),
            ));
        }
    }
    let bytes: usize = request
        .attestations
        .iter()
        .map(attestation_bytes)
        .fold(0usize, usize::saturating_add);
    if bytes > MAX_BATCH_BYTES {
        return Err(crate::errors::invalid_argument(
            reef_api::error::BATCH_TOO_LARGE,
            format!("PutAttestations carries {bytes} bytes; at most {MAX_BATCH_BYTES}"),
            BTreeMap::new(),
        ));
    }
    let mut validated = Vec::with_capacity(request.attestations.len());
    for (index, att) in request.attestations.iter().enumerate() {
        validated.push(check_attestation(att, index, root)?);
    }
    Ok(validated)
}

/// What the store already holds for one attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Existing {
    /// Its stored witnesses' key ids, in stored order.
    pub key_ids: Vec<String>,
    /// Its stored change ids, in stored order.
    pub change_ids: Vec<String>,
    /// Its stored certificate, empty when it holds none.
    pub certificate: Vec<u8>,
    /// The stored certificate signer's `SubjectPublicKeyInfo`.
    pub issuer_public_key: Vec<u8>,
}

/// What merging one attestation does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    /// Witnesses to add, in arrival order (existing ones are not repeated).
    pub witnesses: Vec<CheckedWitness>,
    /// The attestation's change ids after the merge.
    pub change_ids: Vec<String>,
    /// Whether the attestation keeps the certificate and issuer key sent: it
    /// held none and these are one.
    pub takes_certificate: bool,
    /// Whether the attestation takes a new sequence.
    pub new_sequence: bool,
}

/// Whether `checked` brings the certificate `existing` holds. A daemon's is
/// compared by bytes, both being canonical; a Sigstore bundle, which has no
/// canonical form, as JSON.
fn same_certificate(existing: &Existing, checked: &Checked) -> bool {
    let json = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).ok();
    existing.issuer_public_key == checked.issuer_public_key
        && (existing.certificate == checked.certificate
            || (checked.issuer_public_key.is_empty()
                && json(&existing.certificate) == json(&checked.certificate)))
}

/// Merges `checked` into an existing attestation, or creates one. An
/// attestation keeps the first certificate it is sent, and another one is
/// refused. A caller that merges several of one put's rows into the same
/// attestation gives it one new sequence for all of them.
pub fn merge(
    index: usize,
    existing: Option<&Existing>,
    checked: &Checked,
    change_ids: &[String],
) -> Result<Merge, Status> {
    match existing {
        None => {
            if checked.witnesses.len() > MAX_WITNESSES {
                return Err(attestation_invalid(
                    index,
                    Some(MAX_WITNESSES),
                    "witnesses",
                    format!("an attestation keeps at most {MAX_WITNESSES} witnesses"),
                ));
            }
            Ok(Merge {
                witnesses: checked.witnesses.clone(),
                change_ids: link(index, &[], change_ids)?,
                takes_certificate: !checked.certificate.is_empty(),
                new_sequence: true,
            })
        }
        Some(existing) => {
            if !existing.certificate.is_empty()
                && !checked.certificate.is_empty()
                && !same_certificate(existing, checked)
            {
                return Err(attestation_invalid(
                    index,
                    None,
                    "certificate_held",
                    "the attestation is held with another certificate; send it again without \
                     its certificate, and check that you trust the one held"
                        .to_owned(),
                ));
            }
            let mut known: HashSet<String> = existing.key_ids.iter().cloned().collect();
            let mut added = Vec::new();
            for (witness_index, witness) in checked.witnesses.iter().enumerate() {
                if known.contains(&witness.key_id) {
                    continue;
                }
                if existing.key_ids.len() + added.len() >= MAX_WITNESSES {
                    return Err(attestation_invalid(
                        index,
                        Some(witness_index),
                        "witnesses",
                        format!("an attestation keeps at most {MAX_WITNESSES} witnesses"),
                    ));
                }
                known.insert(witness.key_id.clone());
                added.push(witness.clone());
            }
            let linked = link(index, &existing.change_ids, change_ids)?;
            let takes_certificate =
                existing.certificate.is_empty() && !checked.certificate.is_empty();
            let new_sequence =
                takes_certificate || !added.is_empty() || linked.len() > existing.change_ids.len();
            Ok(Merge {
                witnesses: added,
                change_ids: linked,
                takes_certificate,
                new_sequence,
            })
        }
    }
}

/// The change ids of attestation `index` once `asked` join `stored`, each
/// once; more than [`MAX_CHANGE_IDS`] is refused.
fn link(index: usize, stored: &[String], asked: &[String]) -> Result<Vec<String>, Status> {
    let mut linked = stored.to_vec();
    for change_id in asked {
        if linked.contains(change_id) {
            continue;
        }
        if linked.len() >= MAX_CHANGE_IDS {
            return Err(attestation_invalid(
                index,
                None,
                "change_ids",
                format!("an attestation holds at most {MAX_CHANGE_IDS} change ids"),
            ));
        }
        linked.push(change_id.clone());
    }
    Ok(linked)
}

/// The next attestation chain: `blake3` of the previous one and of what the
/// attestation holds at its new sequence, so that no sequence stands for two
/// histories (ADR 0129 decision 8's G1): its id, each witness's key id and
/// envelope in stored order, certificate, issuer key and change ids in byte
/// order, each length-prefixed and each list counted.
///
/// It covers neither `added_at` nor the order the change ids are stored and
/// listed in: two histories that differ only there have one chain.
pub fn att_chain(
    previous: &[u8; 32],
    attestation_id: &str,
    witnesses: &[CheckedWitness],
    certificate: &[u8],
    issuer_public_key: &[u8],
    change_ids: &[String],
) -> [u8; 32] {
    fn field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
        hasher.update(&(bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    let mut sorted: Vec<&String> = change_ids.iter().collect();
    sorted.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(previous);
    field(&mut hasher, attestation_id.as_bytes());
    hasher.update(&(witnesses.len() as u64).to_be_bytes());
    for witness in witnesses {
        field(&mut hasher, witness.key_id.as_bytes());
        field(&mut hasher, &witness.envelope);
    }
    field(&mut hasher, certificate);
    field(&mut hasher, issuer_public_key);
    hasher.update(&(sorted.len() as u64).to_be_bytes());
    for change_id in sorted {
        field(&mut hasher, change_id.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// The witnesses one response carries: `preferred` key ids first, then the
/// earliest stored, at most four.
pub fn response_witnesses(stored: &[CheckedWitness], preferred: &[String]) -> Vec<v1::Witness> {
    let mut chosen: Vec<&CheckedWitness> = Vec::new();
    let mut used: HashSet<&str> = HashSet::new();
    for key_id in preferred {
        if chosen.len() >= MAX_RESPONSE_WITNESSES {
            break;
        }
        if let Some(found) = stored.iter().find(|witness| &witness.key_id == key_id)
            && used.insert(found.key_id.as_str())
        {
            chosen.push(found);
        }
    }
    for found in stored {
        if chosen.len() >= MAX_RESPONSE_WITNESSES {
            break;
        }
        if used.insert(found.key_id.as_str()) {
            chosen.push(found);
        }
    }
    chosen
        .into_iter()
        .map(|entry| v1::Witness {
            envelope: entry.envelope.clone(),
            public_key: entry.public_key.clone(),
        })
        .collect()
}

/// How many bytes `stored` costs in a `ListAttestations` page: its whole
/// encoding as the page carries it.
pub fn page_weight(stored: &v1::StoredAttestation) -> usize {
    use prost::Message as _;
    stored.encoded_len()
}

/// A validated `ListAttestations` request's page limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListFilter {
    /// The page size, 0 as 100 and at most 1,000.
    pub limit: usize,
}

/// Validates a `ListAttestations` request's page size.
pub fn validate_list(request: &v1::ListAttestationsRequest) -> Result<ListFilter, Status> {
    Ok(ListFilter {
        limit: crate::tokens::page_size(request.page_size)?,
    })
}

#[cfg(test)]
mod tests {
    use reef_evidence::{CommitDigest, SigningKey};

    use super::*;
    use crate::limits::MAX_WITNESSES;

    fn witness(key: u8) -> CheckedWitness {
        CheckedWitness {
            key_id: format!("{key:064x}"),
            envelope: vec![key],
            public_key: vec![key, key],
        }
    }

    fn checked(id: &str, witnesses: Vec<CheckedWitness>) -> Checked {
        Checked {
            id: id.to_owned(),
            canonical: vec![1],
            public_key: vec![2],
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
            witnesses,
            subject_key: "gitTree".to_owned(),
            subject_hex: "ab".repeat(32),
            predicate_type: "urn:reef-vcs:evidence:v1".to_owned(),
        }
    }

    #[test]
    fn a_provenance_subject_keeps_its_records_commit_key() {
        let key = SigningKey::from_seed(&[9; 32]).expect("a seed");
        let root = TrustedRoot::embedded().expect("the embedded trusted root");
        for commit in [
            CommitDigest::git(&"ab".repeat(20)).expect("a git id"),
            CommitDigest::reef(&"ab".repeat(32)).expect("a reef id"),
        ] {
            let record = provenance::Record {
                commit: commit.clone(),
                change_id: "8f3a0c2d91e4b6751c2d0e9f4a7b3c18".to_owned(),
                tree: None,
                workspace: "0123456789abcdef".to_owned(),
                kind: "watcher".to_owned(),
                session: "ses_41c9e07ab2d35f18".to_owned(),
                sequence: 1,
                agent: None,
                recorded_on_ms: 1_793_959_923_418,
                context: provenance::Context::default(),
            };
            let request = v1::PutAttestationsRequest {
                attestations: vec![v1::Attestation {
                    envelope: provenance::sign(&key, &record).expect("signs").to_bytes(),
                    public_key: key.public_key().spki().to_vec(),
                    ..v1::Attestation::default()
                }],
                ..v1::PutAttestationsRequest::default()
            };
            let stored = validate_put(&request, &root).expect("valid");
            assert_eq!(stored[0].subject_key, commit.key());
            assert_eq!(stored[0].subject_hex, commit.as_str());
        }
    }

    #[test]
    fn att_chain_covers_all_that_takes_a_new_sequence() {
        let prev = [0u8; 32];
        let witness = |key: &str, envelope: &[u8]| CheckedWitness {
            key_id: key.repeat(32),
            envelope: envelope.to_vec(),
            public_key: Vec::new(),
        };
        let keys = vec![witness("aa", b"early"), witness("bb", b"early")];
        let reversed = vec![keys[1].clone(), keys[0].clone()];
        let restated = vec![witness("aa", b"late"), keys[1].clone()];
        let links = vec!["c1".to_owned(), "c2".to_owned()];
        let chain =
            |keys: &[CheckedWitness], certificate: &[u8], issuer: &[u8], links: &[String]| {
                att_chain(&prev, "id", keys, certificate, issuer, links)
            };
        let base = chain(&keys, b"cert", b"key", &links);
        for other in [
            chain(&reversed, b"cert", b"key", &links),
            chain(&keys[..1], b"cert", b"key", &links),
            chain(&restated, b"cert", b"key", &links),
            chain(&keys, b"", b"", &links),
            chain(&keys, b"other", b"key", &links),
            chain(&keys, b"cert", b"other", &links),
            chain(&keys, b"certk", b"ey", &links),
            chain(&keys, b"cert", b"key", &links[..1]),
            att_chain(&prev, "other", &keys, b"cert", b"key", &links),
            att_chain(&[1u8; 32], "id", &keys, b"cert", b"key", &links),
        ] {
            assert_ne!(base, other);
        }
        // The order change ids are stored in is not part of what is held.
        let swapped = vec!["c2".to_owned(), "c1".to_owned()];
        assert_eq!(base, chain(&keys, b"cert", b"key", &swapped));
    }

    #[test]
    fn an_attestation_keeps_its_first_certificate_and_refuses_another() {
        let held = |certificate: &[u8], issuer: &[u8]| Existing {
            key_ids: Vec::new(),
            change_ids: Vec::new(),
            certificate: certificate.to_vec(),
            issuer_public_key: issuer.to_vec(),
        };
        let sent = |certificate: &[u8], issuer: &[u8]| Checked {
            certificate: certificate.to_vec(),
            issuer_public_key: issuer.to_vec(),
            ..checked("a", Vec::new())
        };
        let merged = merge(0, Some(&held(b"", b"")), &sent(b"one", b"key"), &[]).expect("late");
        assert!(merged.takes_certificate && merged.new_sequence);
        // The same one again, none at all, and a Sigstore bundle spelled
        // otherwise add nothing.
        for (existing, incoming) in [
            (held(b"one", b"key"), sent(b"one", b"key")),
            (held(b"one", b"key"), sent(b"", b"")),
            (
                held(br#"{"a":1,"b":2}"#, b""),
                sent(br#"{ "b": 2, "a": 1 }"#, b""),
            ),
        ] {
            let merged = merge(0, Some(&existing), &incoming, &[]).expect("the same");
            assert!(!merged.takes_certificate && !merged.new_sequence);
        }
        for (existing, incoming) in [
            (held(b"one", b"key"), sent(b"two", b"key")),
            (held(b"one", b"key"), sent(b"one", b"other")),
            (held(br#"{"a":1}"#, b""), sent(br#"{"a":2}"#, b"")),
            (held(br#"{"a":1}"#, b""), sent(br#"{"a":1}"#, b"key")),
            // Only a bundle is read as JSON.
            (held(br#"{"a":1}"#, b"key"), sent(br#"{ "a": 1 }"#, b"key")),
        ] {
            let status = merge(2, Some(&existing), &incoming, &[]).expect_err("another");
            let detail = reef_api::error::detail(&status).expect("ErrorDetail");
            assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
            assert_eq!(
                detail.metadata.get("why").map(String::as_str),
                Some("certificate_held")
            );
            assert_eq!(detail.metadata.get("index").map(String::as_str), Some("2"));
        }
    }

    #[test]
    fn a_seventeenth_key_is_refused() {
        // A new attestation with 17 distinct witnesses.
        let seventeen: Vec<CheckedWitness> = (0..=u8::try_from(MAX_WITNESSES).expect("16 fits u8"))
            .map(witness)
            .collect();
        let status = merge(0, None, &checked("a", seventeen), &[]).expect_err("17 witnesses");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(
            detail.metadata.get("why").map(String::as_str),
            Some("witnesses")
        );
        assert_eq!(detail.metadata.get("index").map(String::as_str), Some("0"));

        // An existing attestation at 16 keys refusing a 17th key.
        let existing = Existing {
            key_ids: (0..u8::try_from(MAX_WITNESSES).expect("16 fits u8"))
                .map(|key| format!("{key:064x}"))
                .collect(),
            change_ids: Vec::new(),
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
        };
        let added = checked("a", vec![witness(40)]);
        let status = merge(3, Some(&existing), &added, &[]).expect_err("17th key");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(
            detail.metadata.get("why").map(String::as_str),
            Some("witnesses")
        );
        assert_eq!(detail.metadata.get("index").map(String::as_str), Some("3"));
        assert_eq!(
            detail.metadata.get("witness").map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn a_known_witness_is_not_gained_twice() {
        let existing = Existing {
            key_ids: vec![witness(1).key_id],
            change_ids: vec!["c1".to_owned()],
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
        };
        let incoming = checked("a", vec![witness(1), witness(2)]);
        let merged = merge(
            0,
            Some(&existing),
            &incoming,
            &["c2".to_owned(), "c1".to_owned()],
        )
        .expect("merges");
        assert_eq!(merged.witnesses, vec![witness(2)]);
        assert!(merged.new_sequence);
        assert_eq!(merged.change_ids, vec!["c1".to_owned(), "c2".to_owned()]);

        // Sending the same set again gains nothing and keeps the sequence.
        let existing = Existing {
            key_ids: vec![witness(1).key_id, witness(2).key_id],
            change_ids: vec!["c1".to_owned(), "c2".to_owned()],
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
        };
        let merged = merge(0, Some(&existing), &incoming, &["c2".to_owned()]).expect("merges");
        assert_eq!(merged.witnesses.len(), 0);
        assert!(!merged.new_sequence);
        assert_eq!(merged.change_ids, vec!["c1".to_owned(), "c2".to_owned()]);

        // A new attestation keeps every witness and takes a new sequence.
        let fresh = merge(0, None, &incoming, &["c1".to_owned(), "c1".to_owned()]).expect("new");
        assert_eq!(fresh.witnesses, vec![witness(1), witness(2)]);
        assert!(fresh.new_sequence);
        assert_eq!(fresh.change_ids, vec!["c1".to_owned()]);

        // An existing row keeps its stored order, then new links in request
        // order.
        let existing = Existing {
            key_ids: vec![witness(1).key_id],
            change_ids: vec!["c2".to_owned(), "c1".to_owned()],
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
        };
        let merged = merge(
            0,
            Some(&existing),
            &incoming,
            &["c0".to_owned(), "c1".to_owned(), "c0".to_owned()],
        )
        .expect("merges");
        assert_eq!(
            merged.change_ids,
            vec!["c2".to_owned(), "c1".to_owned(), "c0".to_owned()]
        );
    }

    #[test]
    fn response_prefers_named_keys_then_earliest() {
        let stored: Vec<CheckedWitness> = (1..=5u8).map(witness).collect();
        let preferred = vec![
            witness(4).key_id,
            "ff".repeat(32),
            witness(2).key_id,
            witness(4).key_id,
            witness(1).key_id,
        ];
        let returned = response_witnesses(&stored, &preferred);
        let keys: Vec<Vec<u8>> = returned.iter().map(|w| w.public_key.clone()).collect();
        // 4, 2, 1 from the preference, then 3 as the earliest stored left.
        assert_eq!(
            keys,
            vec![
                witness(4).public_key,
                witness(2).public_key,
                witness(1).public_key,
                witness(3).public_key
            ]
        );
        assert_eq!(returned.len(), 4);
    }
}
